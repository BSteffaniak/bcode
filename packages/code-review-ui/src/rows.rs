//! Row presentation of review document items.
//!
//! Every item becomes [`ItemRows`]: the styled lines it paints, its height, and the interactive
//! segments of a gap row. Lines are produced once per item, width, and presentation revision
//! and kept in a bounded [`RowCache`]; measurement, painting, and hit registration read the same
//! cached rows, so their geometry always agrees.
//!
//! * Diff lines and side-by-side pairs are laid out by BMUX `layout_diff_row` with one gutter
//!   per document, intra-line emphasis, syntax ranges, and an explicit overflow policy. A guide
//!   citation's badge is a trailing adornment BMUX measures and places (reserving its cells),
//!   and its click target is the cells the layout reports it painted.
//! * Header, hunk, notice, gap, and annotation rows are composed from styled spans and clipped
//!   by BMUX text primitives (`Line::truncate`, `place_trailing`); nothing measures text by
//!   bytes or characters.

use super::syntax::SyntaxStore;
use super::theme::ReviewTheme;
use bcode_code_review::document::{
    FileNoticeItem, FileNoticeKind, GapItem, GapState, HunkHeaderItem, ItemKey, LayoutMode,
    LineContent, LineItem, LineKind, LinePairItem, PairSide, PlaceholderItem, ReviewDocument,
    ReviewItem, SourceHeaderItem, StackLayerLabel,
};
use bcode_code_review_models::ReviewLineSide;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::selection::SelectionTextRun;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span, TrailingAlign, TrailingPlacement};
use bmux_tui::text_width::display_width;
use bmux_tui_components::diff_viewer::{
    ChangedRange, DiffGutterMode, DiffLineKind, DiffRowCell, DiffRowGutter, DiffRowItem,
    DiffRowLayout, DiffRowOptions, DiffRowOverflow, DiffRowText, DiffRowTrailing, DiffSourceSide,
    DiffSyntaxRange, DiffTrailingFit, diff_row_height, intraline_changed_ranges, layout_diff_row,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// Items at most scanned to pair a unified removed line with its added line.
const MAX_PAIRING_SCAN: usize = 4_096;
/// Cached item rows per cache generation.
const ROW_CACHE_CAPACITY: usize = 4_096;

/// Virtual-list key of one document item: its stable [`ItemKey`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowKey(pub ItemKey);

impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SEP: char = '\u{1f}';
        let file = |f: &mut fmt::Formatter<'_>, file: &bcode_code_review::document::FileKey| {
            write!(
                f,
                "{}{SEP}{}{SEP}{}",
                file.source_id,
                file.part.map_or(-1, i64::from),
                file.path
            )
        };
        match &self.0 {
            ItemKey::SourceHeader { source_id, part } => {
                write!(f, "src{SEP}{source_id}{SEP}{}", part.map_or(-1, i64::from))
            }
            ItemKey::FileHeader(key) => {
                f.write_str("fh")?;
                f.write_char(SEP)?;
                file(f, key)
            }
            ItemKey::Placeholder(key) => {
                f.write_str("ph")?;
                f.write_char(SEP)?;
                file(f, key)
            }
            ItemKey::SourceIntro { source_id } => write!(f, "si{SEP}{source_id}"),
            ItemKey::CompareNote { source_id, part } => {
                write!(f, "cn{SEP}{source_id}{SEP}{}", part.map_or(-1, i64::from))
            }
            ItemKey::RemovedSince { file: key, before } => {
                write!(f, "rs{SEP}{before}{SEP}")?;
                file(f, key)
            }
            ItemKey::FileDetails(key) => {
                f.write_str("fd")?;
                f.write_char(SEP)?;
                file(f, key)
            }
            ItemKey::FileEnd(key) => {
                f.write_str("fe")?;
                f.write_char(SEP)?;
                file(f, key)
            }
            ItemKey::FileNotice { file: key, kind } => {
                write!(f, "fn{SEP}{kind:?}{SEP}")?;
                file(f, key)
            }
            ItemKey::HunkHeader {
                file: key,
                old_start,
                new_start,
            } => {
                write!(f, "hh{SEP}{old_start}{SEP}{new_start}{SEP}")?;
                file(f, key)
            }
            ItemKey::Line {
                file: key,
                side,
                line,
            } => {
                write!(f, "ln{SEP}{side:?}{SEP}{line}{SEP}")?;
                file(f, key)
            }
            ItemKey::LinePair {
                file: key,
                old,
                new,
            } => {
                write!(
                    f,
                    "lp{SEP}{}{SEP}{}{SEP}",
                    old.map_or(-1, i64::from),
                    new.map_or(-1, i64::from)
                )?;
                file(f, key)
            }
            ItemKey::Gap { file: key, start } => {
                write!(f, "gap{SEP}{start}{SEP}")?;
                file(f, key)
            }
            ItemKey::Thread { thread_id } => write!(f, "th{SEP}{thread_id}"),
            ItemKey::AgentThread { id } => write!(f, "ag{SEP}{id}"),
            ItemKey::Composer => f.write_str("composer"),
        }
    }
}

use std::fmt::Write as _;

mod agent;
pub mod card;
pub mod compare;
pub mod file;
mod follow;
pub use follow::UNKNOWN_PLACE;
pub mod lift;
pub mod thread_card;

pub use agent::{dock_key, dock_rows, exchange_turn, guide_id_of, is_newest, item_id, open_key};

/// Presentation inputs shared by every row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewParams {
    /// Review theme.
    pub theme: ReviewTheme,
    /// Overflow policy of diff content.
    pub overflow: DiffRowOverflow,
    /// Gutter shared by every diff row of the document.
    pub gutter: DiffRowGutter,
    /// Tab stop interval of diff text.
    pub tab_width: u16,
    /// Lines a gap segment reveals.
    pub expand_step: u32,
    /// Changes whenever row geometry can change (wrap, gutter, layout mode).
    pub layout_revision: u64,
    /// Changes whenever row styling changes (theme, palette).
    pub paint_revision: u64,
    /// Changes whenever annotation content (threads, AI answers) changes.
    pub annotation_revision: u64,
    /// How much of each file's chrome shows.
    pub density: file::Density,
    /// How files are separated.
    pub separation: file::Separation,
    /// How thread cards are laid out.
    pub threads: thread_card::Params,
    /// What a comparison's rows say the changes are since.
    pub since: compare::Since,
    /// How what is new since a comparison's baseline is marked.
    pub marks: super::config::compare::MarkOptions,
}

/// What a gap segment does when clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapAction {
    /// Reveal lines directly above the content below the gap.
    Up,
    /// Reveal lines directly below the content above the gap.
    Down,
    /// Reveal every line of the gap.
    All,
}

/// An action on a thread item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadAction {
    /// Reply.
    Reply,
    /// Edit the latest comment.
    Edit,
    /// Delete the latest comment.
    Delete,
    /// Resolve or reopen.
    Resolve,
    /// Ask Bcode about the thread's anchor.
    Ask,
    /// Collapse or expand the thread.
    Fold,
    /// Accept the latest pending suggestion as a draft.
    Accept,
    /// Ask Bcode to refine the latest pending suggestion.
    Refine,
    /// Reject the latest pending suggestion.
    Reject,
    /// Open the thread's web page.
    Open,
    /// Mark the thread viewed or unviewed.
    Viewed,
    /// Show the thread's long comments in full, or cut them again.
    ShowAll,
}

/// An action on an AI answer item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAction {
    /// Open the linked session.
    Open,
    /// Delete the exchange.
    Delete,
    /// Observe the session again after its stream stopped.
    Retry,
    /// Ask a follow-up question in the linked session.
    FollowUp,
    /// Copy the answer to the clipboard.
    Copy,
    /// Turn the answer into a suggested comment.
    Suggest,
    /// Turn the answer into a draft comment.
    Draft,
    /// Accept the latest pending suggestion as a draft.
    Accept,
    /// Ask Bcode to refine the latest pending suggestion.
    Refine,
    /// Reject the latest pending suggestion.
    Reject,
    /// Allow the session's pending permission request once.
    Allow,
    /// Allow it and remember the rule (or the policy's exact-URL remember choice).
    Always,
    /// Allow it with the policy's remember choice for the request's hosts.
    AlwaysHosts,
    /// Decline it once.
    Decline,
    /// Decline it and remember the rule.
    Never,
    /// Stop the session's running turn.
    Stop,
    /// Step the session into permission bypass, or out of it.
    Bypass,
    /// Choose the model of the session.
    Model,
    /// Open or close the feed item at this index of the card's turn (reasoning, tool output).
    Toggle(u16),
    /// Show the guide section at this index (in reading order) of a guide card.
    GuideSection(u16),
    /// Show the guide of a guide card.
    GuideOpen,
}

/// How threads and AI answers are folded (presentation only; persisted with the workspace).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Folds {
    /// Threads shown folded: by hand, or by themselves (viewed, resolved). Computed from the
    /// rest (see `ReviewSurface::refresh_threads`).
    pub collapsed: std::collections::BTreeSet<String>,
    /// Threads folded or opened by hand.
    pub hand: std::collections::BTreeMap<String, bcode_code_review_models::ThreadFoldMark>,
    /// Each thread's viewed state and the comments new since it was viewed.
    pub threads: std::collections::BTreeMap<String, ThreadLook>,
    /// Opened feed items of AI cards (reasoning text, all tool output), keyed by
    /// [`open_key`]; not saved with the workspace.
    pub feed_open: std::collections::BTreeSet<String>,
    /// Threads whose long comments show in full; not saved with the workspace.
    pub expanded: std::collections::BTreeSet<String>,
    /// Cards shown under their line while threads sit behind the comment gutter (keys as in
    /// `collapsed`); saved with the workspace.
    pub shown: std::collections::BTreeSet<String>,
    /// Comments from others each card had at the last refresh, for every card seen so far:
    /// a new card or a new comment from someone else shows its card. `None` before the first
    /// refresh, which shows nothing by itself.
    pub known: Option<std::collections::BTreeMap<String, usize>>,
    /// Folded cards whose line no longer rolls them up into one row (keys as in `collapsed`);
    /// not saved with the workspace.
    pub unrolled: std::collections::BTreeSet<String>,
    /// The body width at which the diff had no room for the comment gutter: cards show inline
    /// until the body is wider again.
    pub gutter_blocked_at: Option<u16>,
    /// Changes whenever the folds change.
    pub revision: u64,
}

/// How a thread shows, beyond its comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLook {
    /// Viewed, never, or with comments new since.
    pub viewed: bcode_code_review::threads::ThreadViewed,
    /// The comments new since it was viewed.
    pub new: std::collections::BTreeSet<String>,
}

/// What a clickable item cell does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemAction {
    /// A gap segment.
    Gap(GapAction),
    /// A thread action.
    Thread(ThreadAction),
    /// An AI answer action.
    Agent(AgentAction),
    /// A composer button.
    Composer(super::composer::ComposerButton),
    /// The gutter's comment affordance on a hovered line.
    Comment,
    /// A button of a file's chrome.
    File(file::FileAction),
    /// A part of a pull request's card.
    Card(card::CardAction),
    /// A part of a comparison's rows.
    Compare(compare::CompareAction),
    /// A guide citation's badge, by its number.
    Guide(u16),
    /// A line's comment gutter marker, or the row folded cards are rolled up into: shows or
    /// hides the line's cards.
    Gutter,
}

/// Clickable cells on one row of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionCells<A> {
    /// Row within the item.
    pub row: u16,
    /// Cells covered on the row.
    pub cells: Range<u16>,
    /// Action.
    pub action: A,
}

/// A click on an item action, collected during event routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemClick {
    /// Item key.
    pub key: ItemKey,
    /// Requested action.
    pub action: ItemAction,
}

/// What the pointer did over an item, collected during event routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    /// Button pressed.
    Down,
    /// Moved with the button held.
    Drag,
    /// Button released.
    Up,
    /// Moved without a button.
    Moved,
}

/// A pointer event over an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerHit {
    /// Item under the pointer.
    pub key: ItemKey,
    /// Event kind.
    pub kind: PointerKind,
    /// Whether the item is a diff line or row.
    pub diff: bool,
}

/// Interaction collected while routing one event through the list.
#[derive(Debug, Default)]
pub struct Interaction {
    /// Action clicks.
    pub clicks: RefCell<Vec<ItemClick>>,
    /// Pointer events over items.
    pub pointer: RefCell<Vec<PointerHit>>,
}

/// Per-item presentation flags the surface decides (paint only; layout never depends on them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ItemFlags {
    /// The cursor item.
    pub cursor: bool,
    /// Inside the selected line range.
    pub selected: bool,
    /// Under the pointer (shows the gutter comment affordance on diff rows).
    pub hovered: bool,
    /// The deepest pinned section header: an edge under it sets the pinned headers apart from
    /// the content scrolling under them.
    pub pinned_edge: bool,
}

impl ItemFlags {
    /// Bits for paint revisions.
    #[must_use]
    pub const fn bits(self) -> u64 {
        (self.cursor as u64)
            | ((self.selected as u64) << 1)
            | ((self.hovered as u64) << 2)
            | ((self.pinned_edge as u64) << 3)
    }
}

/// Search matches to highlight, by line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchHighlights {
    /// Byte ranges per `(file, side, line)`.
    pub lines:
        BTreeMap<(bcode_code_review::document::FileRef, ReviewLineSide, u32), Vec<(usize, usize)>>,
    /// The current match's line.
    pub current: Option<(bcode_code_review::document::FileRef, ReviewLineSide, u32)>,
    /// Changes whenever the highlights change.
    pub revision: u64,
}

/// Rows of one item at one width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRows {
    /// Painted lines, one per row (fewer than `height` for placeholders).
    pub lines: Vec<Line>,
    /// Item height in rows.
    pub height: u64,
    /// Clickable cells.
    pub actions: Vec<ActionCells<ItemAction>>,
    /// Row layout and source mapping of diff lines and rows.
    pub diff: Option<DiffRowLayout>,
    /// Selection runs of the painted diff text (one per painted row segment) with their row,
    /// in item coordinates.
    pub selection: Vec<(u16, SelectionTextRun)>,
    /// Where the active citation's raised card sits in these rows, when it lifts this item.
    pub lift: Option<lift::ItemLift>,
}

impl ItemRows {
    fn single(line: Line) -> Self {
        Self {
            lines: vec![line],
            height: 1,
            actions: Vec::new(),
            diff: None,
            selection: Vec::new(),
            lift: None,
        }
    }

    fn lines(lines: Vec<Line>, actions: Vec<ActionCells<ItemAction>>) -> Self {
        Self {
            height: lines.len().max(1) as u64,
            lines,
            actions,
            diff: None,
            selection: Vec::new(),
            lift: None,
        }
    }

    /// The row the item's content starts at: below the raised card's top edge, when it has one.
    #[must_use]
    pub fn content_top(&self) -> u16 {
        self.lift.as_ref().map_or(0, |lift| lift.top)
    }

    /// Cell of the gutter comment affordance: the first gutter cell of the item's first content
    /// row ([`Self::content_top`]), when the gutter shows there.
    #[must_use]
    pub fn comment_cell(&self) -> Option<u16> {
        let segment = self
            .diff
            .as_ref()?
            .segments()
            .iter()
            .find(|segment| segment.row == 0 && segment.content.start > segment.cells.start)?;
        u16::try_from(segment.cells.start).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    key: ItemKey,
    width: u16,
    layout_revision: u64,
    paint_revision: u64,
    /// Highlights available for the row's blobs (see [`SyntaxStore::stamp`]).
    syntax: u64,
    annotation_revision: u64,
    content: ContentStamp,
    /// The guide's marks on a diff row (see [`RowContext::guide_stamp`]).
    guide: u64,
    /// The comment gutter of a diff row (see [`RowContext::gutter_stamp`]).
    gutter: u64,
}

/// Load state of one line's text, for [`ContentStamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TextState {
    Text,
    Loading,
    Unavailable,
}

impl TextState {
    const fn of(content: &LineContent) -> Self {
        match content {
            LineContent::Text(_) => Self::Text,
            LineContent::Loading => Self::Loading,
            LineContent::Unavailable(_) => Self::Unavailable,
        }
    }
}

/// The parts of an item that change while its key stays the same: revealed context arriving
/// from its blob (loading, then text or unavailable), stack layers attributed later, and a gap
/// shrinking from its far end. Rows are cached by key, so these must be part of the cache key.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
enum ContentStamp {
    /// Nothing beyond the key and the revisions.
    #[default]
    Fixed,
    /// One unified line, or the two sides of a side-by-side row: text state, layer, whether
    /// the side is new since a comparison's baseline and the line it replaced there; and
    /// whether the row's hunk has nothing new.
    Lines([Option<SideStamp>; 2], bool),
    /// A hunk's header: its lines new since the baseline, and whether it is folded.
    Hunk(Option<u32>, bool),
    /// A removed-since marker: whether its text shows.
    Removal(bool),
    /// A comparison's summary.
    Note(
        Option<bcode_code_review_models::DeltaKind>,
        bool,
        [usize; 3],
        [u64; 2],
        bool,
    ),
    /// A gap: its last hidden line, whether it is open-ended, and its hidden threads.
    Gap(Option<u32>, bool, usize),
    /// A file's header or details: what changes them without a new key.
    File {
        /// Viewed, collapsed.
        flags: u8,
        /// Threads in the file.
        threads: usize,
        /// Lines and hunks, when known.
        counts: (Option<u32>, Option<u32>),
        /// Layers that change the file.
        layers: usize,
        /// How the file changed since a comparison's baseline.
        since: Option<bcode_code_review_models::FileSince>,
        /// The file's versions: steps that changed it, steps, the version shown, the step
        /// shown, and whether it can step back and forward.
        versions: Option<(usize, usize, usize, Option<usize>, bool, bool)>,
        /// Lines added and removed since `HEAD` (the uncommitted badge).
        uncommitted: Option<(u32, u32, bool, bool)>,
    },
    /// A file's break: whether the file (and the next) is folded, and the next file's place.
    End {
        /// The file is folded.
        folded: bool,
        /// The file and the next are folded.
        tight: bool,
        /// The next file's position and the group's file count.
        next: (Option<u32>, u32),
    },
}

/// What changes one side of a diff row without a new key.
type SideStamp = (TextState, Option<u64>, bool, Option<Arc<str>>);

impl ContentStamp {
    fn of(item: &ReviewItem) -> Self {
        let side = |side: &PairSide| {
            (
                TextState::of(&side.content),
                side.layer,
                side.since,
                side.was.clone(),
            )
        };
        match item {
            ReviewItem::Line(line) => Self::Lines(
                [
                    Some((
                        TextState::of(&line.content),
                        line.layer,
                        line.since,
                        line.was.clone(),
                    )),
                    None,
                ],
                line.seen,
            ),
            ReviewItem::HunkHeader(hunk) => Self::Hunk(hunk.since_lines, hunk.folded),
            ReviewItem::RemovedSince(removal) => Self::Removal(removal.expanded),
            ReviewItem::CompareNote(note) => Self::Note(
                note.kind,
                note.view == bcode_code_review::document::CompareView::Changes,
                [note.changed_files, note.unchanged_files, note.dropped.len()],
                [note.added, note.removed],
                note.files_shown,
            ),
            ReviewItem::LinePair(pair) => Self::Lines(
                [pair.old.as_ref().map(side), pair.new.as_ref().map(side)],
                pair.seen,
            ),
            ReviewItem::Gap(gap) => Self::Gap(
                gap.end,
                gap.state == GapState::OpenEnded,
                gap.hidden_threads,
            ),
            ReviewItem::FileHeader(header) => Self::File {
                flags: u8::from(header.viewed) | u8::from(header.collapsed) << 1,
                threads: header.thread_count,
                counts: (None, None),
                layers: header.layers.len(),
                since: header.since.clone(),
                versions: header.versions.map(|versions| {
                    (
                        versions.changed_in,
                        versions.steps,
                        versions.version,
                        versions.shown,
                        versions.previous,
                        versions.next,
                    )
                }),
                uncommitted: header.uncommitted.map(|counts| {
                    (
                        counts.additions,
                        counts.deletions,
                        counts.binary,
                        counts.renamed,
                    )
                }),
            },
            ReviewItem::FileDetails(details) => Self::File {
                flags: u8::from(details.viewed) | u8::from(details.collapsed) << 1,
                threads: details.thread_count,
                counts: (details.line_count, details.hunks),
                layers: details.layers.len(),
                since: None,
                versions: None,
                uncommitted: None,
            },
            ReviewItem::FileEnd(end) => Self::End {
                folded: end.folded,
                tight: end.tight,
                next: (end.next_position, end.count),
            },
            _ => Self::Fixed,
        }
    }
}

/// Bounded two-generation cache of item rows. Lookups promote entries from the previous
/// generation; when the current generation fills up it becomes the previous one.
#[derive(Debug, Default)]
pub struct RowCache {
    current: BTreeMap<CacheKey, Arc<ItemRows>>,
    previous: BTreeMap<CacheKey, Arc<ItemRows>>,
    built: usize,
    /// A diff row was laid out in gutter mode without room for the comment gutter.
    lane_missing: bool,
}

impl RowCache {
    /// Whether a diff row was laid out in gutter mode without room for the comment gutter
    /// since the last call (its cards would have no marker).
    pub const fn take_lane_missing(&mut self) -> bool {
        std::mem::replace(&mut self.lane_missing, false)
    }

    /// Rows built (cache misses) so far.
    #[must_use]
    pub const fn built(&self) -> usize {
        self.built
    }

    /// Entries held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.current.is_empty() && self.previous.is_empty()
    }

    fn get_or_build(&mut self, key: CacheKey, build: impl FnOnce() -> ItemRows) -> Arc<ItemRows> {
        if let Some(rows) = self.current.get(&key) {
            return Arc::clone(rows);
        }
        let rows = self.previous.remove(&key).unwrap_or_else(|| {
            self.built += 1;
            Arc::new(build())
        });
        if self.current.len() >= ROW_CACHE_CAPACITY {
            self.previous = std::mem::take(&mut self.current);
        }
        self.current.insert(key, Arc::clone(&rows));
        rows
    }
}

/// Everything rows are built from.
pub struct RowContext<'a> {
    /// The document.
    pub doc: &'a ReviewDocument,
    /// Presentation inputs.
    pub params: &'a ViewParams,
    /// Ready highlights.
    pub syntax: &'a SyntaxStore,
    /// Row cache.
    pub cache: &'a RefCell<RowCache>,
    /// Annotation bodies and AI exchanges.
    pub notes: &'a super::notes::ReviewNotes,
    /// Live AI answer states.
    pub agents: &'a super::agent::AgentStreams,
    /// Folded threads.
    pub folds: &'a Folds,
    /// The open composer.
    pub composer: Option<&'a super::composer::Composer>,
    /// Search matches to highlight.
    pub search: Option<&'a SearchHighlights>,
    /// What pull request cards are drawn from.
    pub cards: Option<card::CardContext<'a>>,
    /// The guide's citation markers.
    pub guide: Option<&'a crate::guide::GuideMarks>,
    /// The active citation's raised card, while one shows.
    pub lift: Option<lift::RowLift<'a>>,
}

impl RowContext<'_> {
    /// Rows of the item at `index`, at `width` cells.
    #[must_use]
    pub fn rows(&self, index: usize, width: u16) -> Arc<ItemRows> {
        let Some(item) = self.doc.item(index) else {
            return Arc::new(ItemRows::single(Line::default()));
        };
        let key = CacheKey {
            key: item.key(),
            width,
            layout_revision: self.params.layout_revision,
            paint_revision: self.params.paint_revision,
            syntax: if is_diff_row(item) {
                self.syntax_stamp(item)
            } else {
                0
            },
            annotation_revision: self.annotation_stamp(item),
            content: ContentStamp::of(item),
            guide: self.guide_stamp(index, item),
            gutter: self.gutter_stamp(index, item),
        };
        let rows = self.cache.borrow_mut().get_or_build(key, || {
            let mut rows = self.build(index, item, width);
            rows.selection = selection_runs(item, &rows, self.params.layout_revision);
            rows
        });
        // A diff side without its lane in gutter mode had no room for it: its cards would have
        // no marker.
        if self.doc.gutter_mode()
            && rows.diff.as_ref().is_some_and(|layout| {
                layout
                    .columns()
                    .iter()
                    .any(|column| column.present && column.lane.is_none())
            })
        {
            self.cache.borrow_mut().lane_missing = true;
        }
        rows
    }

    /// Revision of an annotation item's content: the annotations, plus the live state of an AI
    /// card's session, so a session update lays out only that session's cards again. The cards'
    /// revision for a pull request's card, and zero for other items.
    #[must_use]
    pub fn annotation_stamp(&self, item: &ReviewItem) -> u64 {
        match item {
            ReviewItem::Thread(_) => self.params.annotation_revision,
            ReviewItem::SourceIntro(_) => self.cards.map_or(0, |cards| cards.revision),
            ReviewItem::AgentThread(agent) => {
                let session = agent
                    .exchange_id
                    .as_deref()
                    .and_then(|id| self.notes.exchange(id))
                    .and_then(|exchange| exchange.session_id.as_deref());
                self.params.annotation_revision
                    ^ session
                        .map_or(0, |session| self.agents.session_revision(session))
                        .rotate_left(23)
            }
            _ => 0,
        }
    }

    /// The guide's marks of the diff item at `index` on its old and new sides: a citation badge
    /// where a cited range starts showing, and whether the current section cites the line.
    #[must_use]
    pub fn guide_marks(&self, index: usize, item: &ReviewItem) -> [crate::guide::RowMarks; 2] {
        use crate::guide::RowMarks;
        let Some(marks) = self.guide.filter(|marks| !marks.is_empty()) else {
            return [RowMarks::default(); 2];
        };
        // The line the item before shows on `side`, when it is a diff row of the same file.
        let previous = |file: &bcode_code_review::document::FileKey, side: ReviewLineSide| {
            let item = self.doc.item(index.checked_sub(1)?)?;
            match (item, side) {
                (ReviewItem::Line(line), ReviewLineSide::Old) if *line.file == *file => {
                    line.old_line
                }
                (ReviewItem::Line(line), ReviewLineSide::New) if *line.file == *file => {
                    line.new_line
                }
                (ReviewItem::LinePair(pair), ReviewLineSide::Old) if *pair.file == *file => {
                    pair.old.as_ref().map(|side| side.line)
                }
                (ReviewItem::LinePair(pair), ReviewLineSide::New) if *pair.file == *file => {
                    pair.new.as_ref().map(|side| side.line)
                }
                _ => None,
            }
        };
        let at = |file: &bcode_code_review::document::FileKey, side, line: Option<u32>| {
            line.map_or_else(RowMarks::default, |line| {
                marks.at(file, side, line, previous(file, side))
            })
        };
        match item {
            ReviewItem::Line(line) => [
                at(&line.file, ReviewLineSide::Old, line.old_line),
                at(&line.file, ReviewLineSide::New, line.new_line),
            ],
            ReviewItem::LinePair(pair) => [
                at(
                    &pair.file,
                    ReviewLineSide::Old,
                    pair.old.as_ref().map(|side| side.line),
                ),
                at(
                    &pair.file,
                    ReviewLineSide::New,
                    pair.new.as_ref().map(|side| side.line),
                ),
            ],
            _ => [RowMarks::default(); 2],
        }
    }

    /// Stamp of the guide's marks on the diff item at `index` (zero for other items and rows
    /// without marks), so its rows are built again when they change.
    #[must_use]
    pub fn guide_stamp(&self, index: usize, item: &ReviewItem) -> u64 {
        if !is_diff_row(item) {
            return 0;
        }
        let [old, new] = self.guide_marks(index, item);
        old.stamp().rotate_left(32) ^ new.stamp() ^ self.lift_stamp(index).rotate_left(16)
    }

    /// Stamp of a diff row's (or file header's) comment gutter: whether the document is in
    /// gutter mode (rows reserve the lane then), and the line's cards with their states.
    #[must_use]
    pub fn gutter_stamp(&self, index: usize, item: &ReviewItem) -> u64 {
        if matches!(item, ReviewItem::Thread(_) | ReviewItem::AgentThread(_)) {
            // A card shown first on its line sums up the folded cards rolled up behind it.
            return self.doc.gutter_revision();
        }
        // A file's header carries the marker of the cards with no line to sit on.
        if !(is_diff_row(item) || matches!(item, ReviewItem::FileHeader(_)))
            || !self.doc.gutter_mode()
        {
            return 0;
        }
        if self.doc.gutter_entries(index).is_empty() {
            return 1;
        }
        // A line's cards change with the document's gutter, their states with the annotations
        // and folds.
        (self.doc.gutter_revision().rotate_left(29) ^ self.params.annotation_revision) | 2
    }

    /// What a line side's lane shows in gutter mode: the comment marker of the cards anchored
    /// there (`side`, or every side of a unified line), else `citation` (a guide badge).
    fn lane(
        &self,
        index: usize,
        side: Option<ReviewLineSide>,
        citation: Option<Vec<Span>>,
    ) -> Option<Lane> {
        if !self.doc.gutter_mode() {
            return None;
        }
        let entries: Vec<&bcode_code_review::document::GutterEntry> = self
            .doc
            .gutter_entries(index)
            .iter()
            .filter(|entry| side.is_none_or(|side| entry.side == side))
            .collect();
        if entries.is_empty() {
            return citation.map(Lane::Citation);
        }
        let theme = &self.params.theme;
        let urgency = entries
            .iter()
            .map(|entry| self.urgency(entry))
            .max()
            .unwrap_or(Urgency::Viewed);
        let mut style = match urgency {
            Urgency::Resolved => theme.badge_resolved,
            Urgency::Viewed => theme.muted,
            Urgency::Unviewed => theme.accent,
            Urgency::New => theme.accent.add_modifier(Modifier::BOLD),
            Urgency::Waiting => theme.notice.add_modifier(Modifier::BOLD),
        };
        if entries.iter().any(|entry| entry.shown) {
            style = style.add_modifier(Modifier::UNDERLINE);
        }
        let count = if entries.len() > 9 {
            "9+".to_owned()
        } else {
            entries.len().to_string()
        };
        Some(Lane::Comments(vec![Span::styled(
            format!("{}{count}", theme.icons.thread),
            style,
        )]))
    }

    /// How much a gutter entry asks for the reader.
    fn urgency(&self, entry: &bcode_code_review::document::GutterEntry) -> Urgency {
        use bcode_code_review::document::GutterEntryKind;
        let (id, resolved) = match (&entry.key, entry.kind) {
            (ItemKey::Thread { thread_id }, GutterEntryKind::Thread { resolved }) => {
                (thread_id.clone(), resolved)
            }
            (ItemKey::AgentThread { id }, _) => (thread_card::ai_key(id), false),
            _ => return Urgency::Viewed,
        };
        if self.notes.remote(&id).is_some_and(|remote| remote.waiting) {
            return Urgency::Waiting;
        }
        match self.folds.threads.get(&id).map(|look| look.viewed) {
            Some(bcode_code_review::threads::ThreadViewed::Stale { .. }) => Urgency::New,
            Some(bcode_code_review::threads::ThreadViewed::Viewed) if resolved => Urgency::Resolved,
            Some(bcode_code_review::threads::ThreadViewed::Viewed) => Urgency::Viewed,
            _ => Urgency::Unviewed,
        }
    }

    /// Badge spans of `marks`, when it has a badge.
    fn badge(&self, marks: crate::guide::RowMarks) -> Option<Vec<Span>> {
        marks.badge.map(|badge| {
            crate::guide::panel::badge_spans(badge.number, badge.glyph, &self.params.theme)
        })
    }

    /// The badge a unified line shows: its new side's, else its old side's.
    const fn unified_badge(marks: [crate::guide::RowMarks; 2]) -> crate::guide::RowMarks {
        let [old, new] = marks;
        if new.badge.is_some() { new } else { old }
    }

    /// Stamp of the highlights both blob sides of a diff row's file have, so its cached rows
    /// are rebuilt only when a highlight for that file lands.
    fn syntax_stamp(&self, item: &ReviewItem) -> u64 {
        let Some(entry) = item.file().and_then(|file| self.doc.entry(file)) else {
            return 0;
        };
        let old = self.syntax.stamp(
            &entry.old_blob,
            entry.old_path.as_deref().unwrap_or(&entry.path),
        );
        let new = self.syntax.stamp(&entry.new_blob, &entry.path);
        old.rotate_left(32) ^ new
    }

    /// Height of the item at `index` at `width` without building its rows: exactly the
    /// height [`Self::rows`] produces (diff rows are measured by BMUX `diff_row_height`, the
    /// same geometry `layout_diff_row` uses).
    #[must_use]
    pub fn height(&self, index: usize, width: u16) -> Option<u64> {
        let styles = &self.params.theme;
        let item = self.doc.item(index)?;
        let height = match item {
            ReviewItem::Line(line) => {
                let badge = self
                    .trailing_badge(self.badge(Self::unified_badge(self.guide_marks(index, item))));
                let role = self.lift_role(index);
                let options = self.lift_options(self.options(), role);
                let (above, below) = self.lift_extra_rows(role, options, width);
                above
                    + below
                    + diff_row_height(
                        DiffRowItem::Unified {
                            kind: diff_kind(line.kind),
                            old_line: line.old_line,
                            new_line: line.new_line,
                            text: with_badge(
                                DiffRowText::plain(content_text(&line.content, styles).0),
                                badge.as_deref(),
                            ),
                        },
                        width,
                        options,
                    ) as u64
            }
            ReviewItem::LinePair(pair) => {
                let [old_marks, new_marks] = self.guide_marks(index, item);
                let (old_badge, new_badge) = (
                    self.trailing_badge(self.badge(old_marks)),
                    self.trailing_badge(self.badge(new_marks)),
                );
                let role = self.lift_role(index);
                let options = self.lift_options(self.options(), role);
                let (above, below) = self.lift_extra_rows(role, options, width);
                above
                    + below
                    + diff_row_height(
                        DiffRowItem::SideBySide {
                            old: pair
                                .old
                                .as_ref()
                                .map(|side| plain_cell(side, styles, old_badge.as_deref())),
                            new: pair
                                .new
                                .as_ref()
                                .map(|side| plain_cell(side, styles, new_badge.as_deref())),
                        },
                        width,
                        options,
                    ) as u64
            }
            ReviewItem::Placeholder(placeholder) => u64::from(placeholder.estimated_rows.max(1)),
            ReviewItem::Thread(_)
            | ReviewItem::AgentThread(_)
            | ReviewItem::FileDetails(_)
            | ReviewItem::SourceIntro(_)
            | ReviewItem::RemovedSince(_) => self.rows(index, width).height,
            ReviewItem::Composer(_) => self.composer_layout(width)?.height,
            ReviewItem::SourceHeader(header)
                if header
                    .layer
                    .as_ref()
                    .is_some_and(|layer| !layer.whole_stack) =>
            {
                LAYER_BANNER_ROWS
            }
            ReviewItem::FileHeader(_) => self.params.density.header_rows(),
            ReviewItem::FileEnd(end) => self
                .params
                .separation
                .height(self.params.density, end.tight),
            _ => 1,
        };
        Some(height)
    }

    /// Layout of the open composer at `width`.
    #[must_use]
    pub fn composer_layout(&self, width: u16) -> Option<super::composer::ComposerLayout> {
        let composer = self.composer?;
        Some(composer.layout(width, self.gutter_indent(width), &self.params.theme))
    }

    /// What a removed-since marker's lines were removed since: `HEAD` for uncommitted
    /// changes, else the comparison's baseline.
    const fn removal_since(
        &self,
        item: &bcode_code_review::document::RemovedSinceItem,
    ) -> compare::Since {
        if item.uncommitted {
            compare::Since::Head
        } else {
            self.params.since
        }
    }

    fn build(&self, index: usize, item: &ReviewItem, width: u16) -> ItemRows {
        let styles = &self.params.theme;
        let cells = usize::from(width);
        if let Some(rows) = self.rolled_up(item, cells) {
            return rows;
        }
        match item {
            ReviewItem::SourceHeader(item) => match &item.layer {
                Some(layer) if !layer.whole_stack => {
                    ItemRows::lines(layer_banner(item, layer, styles, cells), Vec::new())
                }
                _ => ItemRows::single(source_header(item, styles, cells)),
            },
            ReviewItem::SourceIntro(item) => self.cards.as_ref().map_or_else(
                || {
                    file::end_rows(
                        file::Break { end: None },
                        self.params.separation,
                        self.params.density,
                        styles,
                        cells,
                    )
                },
                |cards| {
                    card::card_rows(
                        item,
                        cards,
                        self.params.density,
                        self.params.separation,
                        styles,
                        cells,
                    )
                },
            ),
            ReviewItem::CompareNote(item) => compare::note_rows(
                item,
                self.params.since,
                styles,
                cells,
                self.gutter_indent(width),
            ),
            ReviewItem::RemovedSince(item) => compare::removed_rows(
                item,
                self.removal_since(item),
                self.params.marks,
                self.options(),
                styles,
                width,
                self.gutter_indent(width),
            ),
            ReviewItem::FileHeader(item) => self.header_rows(index, item, cells),
            ReviewItem::FileDetails(item) => {
                file::details_rows(item, self.params.density, styles, cells)
            }
            ReviewItem::FileEnd(end) => file::end_rows(
                file::Break { end: Some(end) },
                self.params.separation,
                self.params.density,
                styles,
                cells,
            ),
            ReviewItem::Placeholder(item) => placeholder(item, styles, cells),
            ReviewItem::FileNotice(item) => ItemRows::single(file_notice(item, styles, cells)),
            ReviewItem::HunkHeader(item) => hunk_header(
                item,
                (self.params.since, self.params.marks),
                styles,
                cells,
                self.gutter_indent(width),
            ),
            ReviewItem::Line(line) => self.unified_rows(index, line, width),
            ReviewItem::LinePair(pair) => self.pair_rows(index, pair, width),
            ReviewItem::Gap(gap) => gap_rows(gap, self.params, cells, self.gutter_indent(width)),
            ReviewItem::Thread(thread) => thread_rows(
                thread,
                self.notes,
                self.folds,
                self.params.threads,
                styles,
                cells,
                self.gutter_indent(width),
            ),
            ReviewItem::AgentThread(agent) => agent::agent_rows(
                agent,
                self.notes,
                self.agents,
                self.folds,
                self.params.threads.layout(
                    // An answer on the review as a whole starts at the left edge.
                    if agent.placement == bcode_code_review::document::AnchorPlacement::Review {
                        0
                    } else {
                        self.gutter_indent(width)
                    },
                    cells,
                ),
                styles,
            ),
            // The composer is laid out live (see `composer_layout`), never cached.
            ReviewItem::Composer(_) => ItemRows::single(Line::default()),
        }
    }

    /// The one row of a folded card with the folded cards after it on its line rolled up behind
    /// it (outside gutter mode): how many there are and what they are. A click rolls them out.
    fn rolled_up(&self, item: &ReviewItem, cells: usize) -> Option<ItemRows> {
        if self.doc.gutter_mode() || !self.doc.hides_cards() {
            return None;
        }
        let key = match item {
            ReviewItem::Thread(_) | ReviewItem::AgentThread(_) => item.key(),
            _ => return None,
        };
        let (line, _) = self.doc.gutter_line_of(&key)?;
        let entries = self.doc.gutter_entries(line);
        let at = entries.iter().position(|entry| entry.key == key)?;
        let rolled = entries[at + 1..]
            .iter()
            .take_while(|entry| !entry.shown)
            .count();
        if rolled == 0 {
            return None;
        }
        let run = &entries[at..=at + rolled];
        let count = |wanted: fn(bcode_code_review::document::GutterEntryKind) -> bool| {
            run.iter().filter(|entry| wanted(entry.kind)).count()
        };
        let resolved = count(|kind| {
            kind == bcode_code_review::document::GutterEntryKind::Thread { resolved: true }
        });
        let answers = count(|kind| kind == bcode_code_review::document::GutterEntryKind::Agent);
        let open = run.len() - resolved - answers;
        let mut parts = Vec::new();
        for (count, one, many) in [
            (open, "thread", "threads"),
            (resolved, "resolved", "resolved"),
            (answers, "AI answer", "AI answers"),
        ] {
            match count {
                0 => {}
                1 => parts.push(format!("1 {one}")),
                count => parts.push(format!("{count} {many}")),
            }
        }
        let theme = &self.params.theme;
        let indent = self.gutter_indent(u16::try_from(cells).unwrap_or(u16::MAX));
        let label = format!(
            "{} {} {} folded: {}",
            theme.icons.collapsed,
            theme.icons.thread,
            run.len(),
            parts.join(" · ")
        );
        let line = Line::from_spans(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(label, theme.muted),
        ])
        .truncate(cells);
        let end = u16::try_from(line.width().min(cells)).unwrap_or(u16::MAX);
        let start = u16::try_from(indent.min(cells)).unwrap_or(u16::MAX);
        Some(ItemRows::lines(
            vec![line],
            vec![ActionCells {
                row: 0,
                cells: start..end.max(start),
                action: ItemAction::Gutter,
            }],
        ))
    }

    /// Cells before diff content, so annotation and gap rows align with it (bounded to a third
    /// of the row on narrow widths).
    fn gutter_indent(&self, width: u16) -> usize {
        let gutter = match self.doc.layout() {
            LayoutMode::Unified => self.params.gutter.unified_width(),
            LayoutMode::SideBySide => self.params.gutter.side_width(),
        };
        gutter.min(usize::from(width) / 3)
    }

    const fn options(&self) -> DiffRowOptions {
        DiffRowOptions::new(self.params.gutter)
            .with_overflow(self.params.overflow)
            .with_tab_width(self.params.tab_width)
            .with_lane(if self.doc.gutter_mode() {
                GUTTER_LANE
            } else {
                0
            })
    }

    /// A guide badge where it shows as a trailing badge: not in gutter mode, where it shows in
    /// the lane.
    fn trailing_badge(&self, badge: Option<Vec<Span>>) -> Option<Vec<Span>> {
        badge.filter(|_| !self.doc.gutter_mode())
    }

    /// Rows of the file header at `index`, with the comment marker of the cards standing behind
    /// it in gutter mode.
    fn header_rows(
        &self,
        index: usize,
        item: &bcode_code_review::document::FileHeaderItem,
        cells: usize,
    ) -> ItemRows {
        file::header_rows(
            item,
            self.lane(index, None, None).as_ref().map(Lane::spans),
            GUTTER_LANE,
            self.params.since,
            self.params.density,
            &self.params.theme,
            cells,
        )
    }

    /// Make each lane the layout painted clickable (a comment marker shows or hides the line's
    /// cards, a citation goes to its guide section).
    fn paint_lanes(
        rows: &mut ItemRows,
        lanes: impl Fn(DiffSourceSide) -> Option<(bool, Option<u16>)>,
    ) {
        let Some(layout) = rows.diff.as_ref() else {
            return;
        };
        for painted in layout.lanes() {
            let (Some((comments, citation)), Ok(row), Ok(start), Ok(end)) = (
                lanes(painted.side),
                u16::try_from(painted.row),
                u16::try_from(painted.cells.start),
                u16::try_from(painted.cells.end),
            ) else {
                continue;
            };
            let action = if comments {
                ItemAction::Gutter
            } else if let Some(number) = citation {
                ItemAction::Guide(number)
            } else {
                continue;
            };
            rows.actions.push(ActionCells {
                row,
                cells: start..end,
                action,
            });
        }
    }

    fn unified_rows(&self, index: usize, line: &LineItem, width: u16) -> ItemRows {
        let styles = &self.params.theme;
        let (text, mut syntax) = content_text(&line.content, styles);
        let kind = diff_kind(line.kind);
        if syntax.is_empty() {
            let side = if line.kind == LineKind::Removed {
                ReviewLineSide::Old
            } else if line.new_line.is_some() {
                ReviewLineSide::New
            } else {
                ReviewLineSide::Old
            };
            let number = match side {
                ReviewLineSide::Old => line.old_line,
                ReviewLineSide::New => line.new_line,
            };
            syntax = number.map_or_else(Vec::new, |number| {
                self.syntax_ranges(&line.file, side, number, text)
            });
        }
        let changed = self.unified_emphasis(index, line);
        let marks = self.params.marks;
        if line.since
            && marks.words
            && let Some(was) = &line.was
        {
            let words = compare::word_ranges(was, text);
            syntax = compare::with_word_marks(&syntax, &words, styles.since.word);
        }
        let guide = self.doc.item(index).map_or_else(
            || [crate::guide::RowMarks::default(); 2],
            |item| self.guide_marks(index, item),
        );
        let shown = Self::unified_badge(guide);
        let marker = self.lane(index, None, self.badge(shown));
        let badge = self.trailing_badge(self.badge(shown));
        let role = self.lift_role(index);
        let layout = layout_diff_row(
            DiffRowItem::Unified {
                kind,
                old_line: line.old_line,
                new_line: line.new_line,
                text: with_lane(
                    with_badge(
                        DiffRowText::plain(text)
                            .with_changed_ranges(&changed)
                            .with_syntax(&syntax),
                        badge.as_deref(),
                    ),
                    marker.as_ref(),
                ),
            },
            width,
            self.lift_options(self.options(), role),
            compare::mark_styles(marks, line.since, styles),
        );
        let mut rows = diff_item_rows(layout);
        if line.since
            && let Some(layout) = &rows.diff
        {
            compare::paint_marks(&mut rows.lines, layout, |_| true, marks, styles);
        }
        if line.seen {
            self.dim_seen(&mut rows.lines);
        }
        let focus = guide[0].focus || guide[1].focus;
        let number = shown.badge.map(|badge| badge.number);
        self.paint_guide(&mut rows, |_| focus, |_| number);
        let comments = matches!(marker, Some(Lane::Comments(_)));
        Self::paint_lanes(&mut rows, |_| marker.as_ref().map(|_| (comments, number)));
        self.lift_rows(&mut rows, role, width);
        rows
    }

    /// Tint the gutter of `rows`' sides the current guide section cites, and make each badge the
    /// layout painted clickable.
    fn paint_guide(
        &self,
        rows: &mut ItemRows,
        focus: impl Fn(DiffSourceSide) -> bool,
        badge: impl Fn(DiffSourceSide) -> Option<u16>,
    ) {
        let Some(layout) = rows.diff.as_ref() else {
            return;
        };
        for column in layout.columns() {
            if !column.present || !focus(column.side) || column.gutter == DiffGutterMode::Empty {
                continue;
            }
            let gutter = column.cells.start..column.content.start;
            if gutter.is_empty() {
                continue;
            }
            for line in &mut rows.lines {
                *line = patch_cells(line, gutter.clone(), self.params.theme.guide.focus);
            }
        }
        for trailing in layout.trailing() {
            let (Some(number), Ok(row), Ok(start), Ok(end)) = (
                badge(trailing.side),
                u16::try_from(trailing.row),
                u16::try_from(trailing.cells.start),
                u16::try_from(trailing.cells.end),
            ) else {
                continue;
            };
            rows.actions.push(ActionCells {
                row,
                cells: start..end,
                action: ItemAction::Guide(number),
            });
        }
    }

    /// Dim `lines` of a hunk with nothing new since the baseline, when such hunks dim.
    fn dim_seen(&self, lines: &mut [Line]) {
        if self.params.marks.seen == super::config::compare::SeenHunks::Dim {
            for line in lines {
                *line = line.patch_style(self.params.theme.since.seen);
            }
        }
    }

    fn pair_rows(&self, index: usize, pair: &LinePairItem, width: u16) -> ItemRows {
        let styles = &self.params.theme;
        let guide = self.doc.item(index).map_or_else(
            || [crate::guide::RowMarks::default(); 2],
            |item| self.guide_marks(index, item),
        );
        let old_lane = self.lane(index, Some(ReviewLineSide::Old), self.badge(guide[0]));
        let new_lane = self.lane(index, Some(ReviewLineSide::New), self.badge(guide[1]));
        let (old_badge, new_badge) = (
            self.trailing_badge(self.badge(guide[0])),
            self.trailing_badge(self.badge(guide[1])),
        );
        let emphasis = if pair.emphasize {
            match (
                pair.old.as_ref().and_then(|side| side.content.text()),
                pair.new.as_ref().and_then(|side| side.content.text()),
            ) {
                (Some(old), Some(new)) => intraline_changed_ranges(old, new).unwrap_or_default(),
                _ => bmux_tui_components::diff_viewer::IntralineChanges::default(),
            }
        } else {
            bmux_tui_components::diff_viewer::IntralineChanges::default()
        };
        let marks = self.params.marks;
        let old = pair
            .old
            .as_ref()
            .map(|side| self.pair_side(&pair.file, ReviewLineSide::Old, side));
        let new = pair.new.as_ref().map(|side| {
            let mut cell = self.pair_side(&pair.file, ReviewLineSide::New, side);
            if side.since
                && marks.words
                && let Some(was) = &side.was
            {
                let words = compare::word_ranges(was, cell.2);
                cell.3 = compare::with_word_marks(&cell.3, &words, styles.since.word);
            }
            cell
        });
        let marked = |side: Option<&PairSide>| side.is_some_and(|side| side.since);
        let (old_since, new_since) = (marked(pair.old.as_ref()), marked(pair.new.as_ref()));
        let role = self.lift_role(index);
        let layout = layout_diff_row(
            DiffRowItem::SideBySide {
                old: old.as_ref().map(|side| {
                    pair_cell(side, &emphasis.old, old_badge.as_deref(), old_lane.as_ref())
                }),
                new: new.as_ref().map(|side| {
                    pair_cell(side, &emphasis.new, new_badge.as_deref(), new_lane.as_ref())
                }),
            },
            width,
            self.lift_options(self.options(), role),
            compare::mark_styles(marks, old_since || new_since, styles),
        );
        let mut rows = diff_item_rows(layout);
        if (old_since || new_since)
            && let Some(layout) = &rows.diff
        {
            compare::paint_marks(
                &mut rows.lines,
                layout,
                |side| match side {
                    DiffSourceSide::Old => old_since,
                    DiffSourceSide::New => new_since,
                },
                marks,
                styles,
            );
        }
        if pair.seen {
            self.dim_seen(&mut rows.lines);
        }
        let side = |side: DiffSourceSide| match side {
            DiffSourceSide::Old => guide[0],
            DiffSourceSide::New => guide[1],
        };
        self.paint_guide(
            &mut rows,
            |at| side(at).focus,
            |at| side(at).badge.map(|badge| badge.number),
        );
        Self::paint_lanes(&mut rows, |at| {
            let lane = match at {
                DiffSourceSide::Old => old_lane.as_ref(),
                DiffSourceSide::New => new_lane.as_ref(),
            }?;
            Some((
                matches!(lane, Lane::Comments(_)),
                side(at).badge.map(|badge| badge.number),
            ))
        });
        self.lift_rows(&mut rows, role, width);
        rows
    }

    fn pair_side<'s>(
        &self,
        file: &bcode_code_review::document::FileRef,
        side: ReviewLineSide,
        pair: &'s PairSide,
    ) -> PairCell<'s> {
        let (text, syntax) = content_text(&pair.content, &self.params.theme);
        let syntax = if syntax.is_empty() {
            self.syntax_ranges(file, side, pair.line, text)
        } else {
            syntax
        };
        (pair.kind, pair.line, text, syntax)
    }

    fn syntax_ranges(
        &self,
        file: &bcode_code_review::document::FileKey,
        side: ReviewLineSide,
        line: u32,
        text: &str,
    ) -> Vec<DiffSyntaxRange> {
        let Some(entry) = self.doc.entry(file) else {
            return Vec::new();
        };
        let (blob, path) = match side {
            ReviewLineSide::Old => (
                &entry.old_blob,
                entry.old_path.as_deref().unwrap_or(&entry.path),
            ),
            ReviewLineSide::New => (&entry.new_blob, entry.path.as_str()),
        };
        let Some(key) = self.syntax.key(blob, path) else {
            return Vec::new();
        };
        self.syntax
            .get(&key)
            .and_then(|highlight| highlight.line_matching(line, text))
            .map_or_default(|tokens| {
                tokens
                    .iter()
                    .map(|token| {
                        DiffSyntaxRange::new(token.start, token.end, self.syntax.paint(token.style))
                    })
                    .collect()
            })
    }

    /// Changed ranges of a unified removed or added line, paired positionally with the line at
    /// the same position in the adjacent run of the other kind (as side-by-side pairs them).
    fn unified_emphasis(&self, index: usize, line: &LineItem) -> Vec<ChangedRange> {
        let Some(partner) = self.unified_partner(index, line) else {
            return Vec::new();
        };
        let Some(ReviewItem::Line(other)) = self.doc.item(partner) else {
            return Vec::new();
        };
        let (Some(text), Some(other_text)) = (line.content.text(), other.content.text()) else {
            return Vec::new();
        };
        let (old, new) = if line.kind == LineKind::Removed {
            (text, other_text)
        } else {
            (other_text, text)
        };
        intraline_changed_ranges(old, new).map_or_else(Vec::new, |changes| {
            if line.kind == LineKind::Removed {
                changes.old
            } else {
                changes.new
            }
        })
    }

    fn unified_partner(&self, index: usize, line: &LineItem) -> Option<usize> {
        let is = |at: usize, wanted: LineKind| {
            matches!(self.doc.item(at), Some(ReviewItem::Line(other))
                if other.kind == wanted && other.file == line.file)
        };
        let run_start = |mut at: usize, wanted: LineKind| {
            let mut steps = 0;
            while at > 0 && steps < MAX_PAIRING_SCAN && is(at - 1, wanted) {
                at -= 1;
                steps += 1;
            }
            at
        };
        match line.kind {
            LineKind::Removed => {
                let position = index - run_start(index, LineKind::Removed);
                let mut end = index;
                let mut steps = 0;
                while steps < MAX_PAIRING_SCAN && is(end + 1, LineKind::Removed) {
                    end += 1;
                    steps += 1;
                }
                let partner = end + 1 + position;
                (position < MAX_PAIRING_SCAN
                    && (end + 1..=partner).all(|at| is(at, LineKind::Added)))
                .then_some(partner)
            }
            LineKind::Added => {
                let start = run_start(index, LineKind::Added);
                if start == 0 || !is(start - 1, LineKind::Removed) {
                    return None;
                }
                let partner = run_start(start - 1, LineKind::Removed) + (index - start);
                (partner < start).then_some(partner)
            }
            LineKind::Context | LineKind::Expanded => None,
        }
    }
}

/// One side of a pair without emphasis or syntax (geometry only).
fn plain_cell<'a>(
    side: &'a PairSide,
    styles: &ReviewTheme,
    badge: Option<&'a [Span]>,
) -> DiffRowCell<'a> {
    DiffRowCell::new(
        diff_kind(side.kind),
        Some(side.line),
        with_badge(
            DiffRowText::plain(content_text(&side.content, styles).0),
            badge,
        ),
    )
}

/// `text` with a guide citation badge as its trailing adornment, reserving its cells so it is
/// never painted over content.
const fn with_badge<'a>(text: DiffRowText<'a>, badge: Option<&'a [Span]>) -> DiffRowText<'a> {
    match badge {
        Some(spans) => text.with_trailing(DiffRowTrailing::new(spans, DiffTrailingFit::Reserve)),
        None => text,
    }
}

/// `line` with `style` patched over its cells `cells`.
fn patch_cells(line: &Line, cells: Range<usize>, style: Style) -> Line {
    let width = line.width();
    let start = cells.start.min(width);
    let end = cells.end.min(width);
    if start >= end {
        return line.clone();
    }
    let mut spans = line.viewport(0, start).spans;
    spans.extend(line.viewport(start, end - start).patch_style(style).spans);
    spans.extend(line.viewport(end, width - end).spans);
    Line::from_spans(spans)
}

/// One laid-out side of a side-by-side pair.
type PairCell<'s> = (LineKind, u32, &'s str, Vec<DiffSyntaxRange>);

fn pair_cell<'a>(
    side: &'a PairCell<'_>,
    changed: &'a [ChangedRange],
    badge: Option<&'a [Span]>,
    lane: Option<&'a Lane>,
) -> DiffRowCell<'a> {
    DiffRowCell::new(
        diff_kind(side.0),
        Some(side.1),
        with_lane(
            with_badge(
                DiffRowText::plain(side.2)
                    .with_changed_ranges(changed)
                    .with_syntax(&side.3),
                badge,
            ),
            lane,
        ),
    )
}

/// Cells of the comment gutter's lane at the end of each diff side, in gutter mode.
pub const GUTTER_LANE: usize = 4;

/// What a diff side's lane shows.
enum Lane {
    /// The comment marker of the cards anchored there.
    Comments(Vec<Span>),
    /// A guide citation's badge.
    Citation(Vec<Span>),
}

impl Lane {
    fn spans(&self) -> &[Span] {
        match self {
            Self::Comments(spans) | Self::Citation(spans) => spans,
        }
    }
}

/// How much a gutter marker's cards ask for the reader, least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Urgency {
    Resolved,
    Viewed,
    Unviewed,
    New,
    Waiting,
}

/// `text` with `lane` as its lane content.
fn with_lane<'a>(text: DiffRowText<'a>, lane: Option<&'a Lane>) -> DiffRowText<'a> {
    lane.map_or(text, |lane| text.with_lane(lane.spans()))
}

const fn is_diff_row(item: &ReviewItem) -> bool {
    matches!(item, ReviewItem::Line(_) | ReviewItem::LinePair(_))
}

const fn diff_kind(kind: LineKind) -> DiffLineKind {
    match kind {
        LineKind::Added => DiffLineKind::Added,
        LineKind::Removed => DiffLineKind::Removed,
        LineKind::Context | LineKind::Expanded => DiffLineKind::Context,
    }
}

/// Text of a line and, for loading or unavailable content, a style range covering it.
fn content_text<'a>(
    content: &'a LineContent,
    theme: &ReviewTheme,
) -> (&'a str, Vec<DiffSyntaxRange>) {
    match content {
        LineContent::Text(text) => (text, Vec::new()),
        LineContent::Loading => {
            let loading = theme.icons.ellipsis;
            (
                loading,
                vec![DiffSyntaxRange::new(0, loading.len(), theme.muted)],
            )
        }
        LineContent::Unavailable(reason) => (
            reason,
            vec![DiffSyntaxRange::new(0, reason.len(), theme.error)],
        ),
    }
}

fn diff_item_rows(layout: DiffRowLayout) -> ItemRows {
    let lines = layout.rows().to_vec();
    ItemRows {
        height: lines.len().max(1) as u64,
        lines,
        actions: Vec::new(),
        diff: Some(layout),
        selection: Vec::new(),
        lift: None,
    }
}

/// A row of `width` cells: `content` with `trailing` against the right edge (content shortened
/// first), painted over `fill`.
fn header_line(content: &Line, trailing: &Line, width: usize, fill: Style) -> Line {
    let placed = content.with_trailing(
        trailing,
        width,
        TrailingPlacement::new(TrailingAlign::Right).keep_visible(true),
    );
    let placed = placed.truncate(width);
    let pad = width.saturating_sub(placed.width());
    let mut spans = placed.spans;
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    Line::from_spans(spans).with_fallback_style(fill)
}

/// `+added −removed` as styled spans (zero counts muted).
#[must_use]
pub fn count_spans(additions: u64, deletions: u64, theme: &ReviewTheme) -> Vec<Span> {
    let style = |count: u64, style: Style| if count == 0 { theme.muted } else { style };
    vec![
        Span::styled(format!("+{additions}"), style(additions, theme.additions)),
        Span::raw(" "),
        Span::styled(
            format!("{}{deletions}", theme.icons.minus),
            style(deletions, theme.deletions),
        ),
    ]
}

/// Cells of a change bar.
pub const CHANGE_BAR_CELLS: usize = 5;

/// A five-cell change bar: as many cells as the change is large (one cell up to 4 changed
/// lines, five from 200), split between added and removed lines in proportion.
#[must_use]
pub fn change_bar(additions: u64, deletions: u64, theme: &ReviewTheme) -> Vec<Span> {
    let total = additions.saturating_add(deletions);
    let filled: usize = match total {
        0 => 0,
        1..=4 => 1,
        5..=19 => 2,
        20..=49 => 3,
        50..=199 => 4,
        _ => CHANGE_BAR_CELLS,
    };
    // Round to the nearest cell, keeping at least one cell for a side that changed.
    let added = (additions.saturating_mul(filled as u64) + total / 2)
        .checked_div(total)
        .map_or(0, |share| {
            let share = usize::try_from(share).unwrap_or(filled).min(filled);
            if additions > 0 && share == 0 {
                1
            } else if deletions > 0 && share == filled && filled > 1 {
                filled - 1
            } else {
                share
            }
        });
    let icons = &theme.icons;
    let mut spans = Vec::with_capacity(3);
    if added > 0 {
        spans.push(Span::styled(
            icons.bar_filled.repeat(added),
            theme.bar_added,
        ));
    }
    if filled > added {
        spans.push(Span::styled(
            icons.bar_filled.repeat(filled - added),
            theme.bar_removed,
        ));
    }
    if filled < CHANGE_BAR_CELLS {
        spans.push(Span::styled(
            icons.bar_empty.repeat(CHANGE_BAR_CELLS - filled),
            theme.bar_empty,
        ));
    }
    spans
}

fn source_header(item: &SourceHeaderItem, theme: &ReviewTheme, width: usize) -> Line {
    let separator = theme.icons.separator;
    let mut content = vec![Span::styled(item.label.clone(), theme.source_header)];
    if let Some(layer) = &item.layer {
        content.push(Span::styled(separator, theme.muted));
        content.push(Span::styled(format!("#{}", layer.number), theme.badge_open));
        content.push(Span::raw(" "));
        content.push(Span::styled(layer.title.clone(), theme.text));
        content.push(Span::styled(
            format!(" ({}/{})", layer.position, layer.count),
            theme.muted,
        ));
    }
    header_line(
        &Line::from_spans(content),
        &Line::from_spans(vec![
            Span::styled(
                format!(
                    "{} file{}",
                    item.file_count,
                    if item.file_count == 1 { "" } else { "s" }
                ),
                theme.muted,
            ),
            Span::styled(separator, theme.muted),
            Span::styled(
                format!("{} {} viewed", theme.icons.viewed, item.viewed_count),
                theme.viewed,
            ),
        ]),
        width,
        Style::new(),
    )
}

/// Rows of [`layer_banner`].
const LAYER_BANNER_ROWS: u64 = 3;

/// The banner that starts a stack layer's pull request: a rule naming its position, its number
/// and title, and its branches, files, and viewed count ([`LAYER_BANNER_ROWS`] rows).
fn layer_banner(
    item: &SourceHeaderItem,
    layer: &StackLayerLabel,
    theme: &ReviewTheme,
    width: usize,
) -> Vec<Line> {
    let rule = theme.icons.banner_rule;
    let separator = theme.icons.separator;
    let lead = Line::from_spans(vec![
        Span::styled(format!("{rule}{rule} "), theme.accent),
        Span::styled(
            format!("PR {} of {}", layer.position, layer.count),
            theme.badge_open,
        ),
        Span::raw(" "),
    ]);
    let mut spans = lead.spans.clone();
    spans.push(Span::styled(
        rule.repeat(width.saturating_sub(lead.width())),
        theme.accent,
    ));
    let none = Line::from_spans(Vec::new());
    let title = header_line(
        &Line::from_spans(vec![
            Span::styled(format!("#{} ", layer.number), theme.badge_open),
            Span::styled(layer.title.clone(), theme.source_header),
        ]),
        &none,
        width,
        Style::new(),
    );
    let mut meta = Vec::new();
    if !layer.head_branch.is_empty() {
        meta.push(Span::styled(
            format!("{} ← {}", layer.base_branch, layer.head_branch),
            theme.muted,
        ));
        meta.push(Span::styled(separator, theme.muted));
    }
    if item.loading {
        meta.push(Span::styled(
            format!("{} loading files", theme.icons.ellipsis),
            theme.notice,
        ));
    } else {
        meta.push(Span::styled(
            format!(
                "{} file{}",
                item.file_count,
                if item.file_count == 1 { "" } else { "s" }
            ),
            theme.muted,
        ));
        meta.push(Span::styled(separator, theme.muted));
        meta.push(Span::styled(
            format!("{} {} viewed", theme.icons.viewed, item.viewed_count),
            theme.viewed,
        ));
    }
    vec![
        Line::from_spans(spans).truncate(width),
        title,
        header_line(&Line::from_spans(meta), &none, width, Style::new()),
    ]
}

fn placeholder(item: &PlaceholderItem, theme: &ReviewTheme, width: usize) -> ItemRows {
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(theme.icons.ellipsis, theme.muted),
    ];
    if item.loading {
        spans.push(Span::styled(" loading", theme.muted));
    }
    ItemRows {
        lines: vec![Line::from_spans(spans).truncate(width)],
        height: u64::from(item.estimated_rows.max(1)),
        actions: Vec::new(),
        diff: None,
        selection: Vec::new(),
        lift: None,
    }
}

fn file_notice(item: &FileNoticeItem, theme: &ReviewTheme, width: usize) -> Line {
    let (text, style) = match item.kind {
        FileNoticeKind::Binary => ("  binary file not shown".to_owned(), theme.notice),
        FileNoticeKind::NoTextChanges => ("  no textual changes".to_owned(), theme.muted),
        FileNoticeKind::TooLarge => (
            item.truncation.as_ref().map_or_else(
                || "  diff too large; truncated".to_owned(),
                |truncation| {
                    format!(
                        "  diff too large; showing {} of {} lines",
                        truncation.shown_lines, truncation.total_lines
                    )
                },
            ),
            theme.notice,
        ),
        FileNoticeKind::Unavailable => (
            format!(
                "  unavailable: {}",
                item.reason.as_deref().unwrap_or("unknown error")
            ),
            theme.error,
        ),
    };
    Line::from_spans(vec![Span::styled(text, style)]).truncate(width)
}

/// A hunk's header row: its range and heading, then against the right edge the label of what
/// in it is new since a comparison's baseline (or the button showing a hunk folded as seen
/// before) and the layers that wrote it. The button's cells are found in the painted row.
fn hunk_header(
    item: &HunkHeaderItem,
    (since, marks): (compare::Since, super::config::compare::MarkOptions),
    theme: &ReviewTheme,
    width: usize,
    indent: usize,
) -> ItemRows {
    let range = format!(
        "@@ -{},{} +{},{} @@",
        item.old_start, item.old_count, item.new_start, item.new_count
    );
    let layers: Vec<String> = item
        .layers
        .iter()
        .map(|layer| format!("#{layer}"))
        .collect();
    let layers = layers.join(" ");
    let label = compare::hunk_label(item, since, marks, theme).map(|(variants, action)| {
        // The widest label leaving the range and the layers in view.
        let room =
            width.saturating_sub(indent + display_width(&range) + display_width(&layers) + 3);
        let text = variants
            .iter()
            .find(|variant| display_width(variant) <= room)
            .or_else(|| variants.last())
            .cloned()
            .unwrap_or_default();
        (text, action)
    });
    let (mut line, trailing) =
        hunk_header_line(item, &range, &layers, label.as_ref(), theme, width, indent);
    if item.seen() && marks.seen == super::config::compare::SeenHunks::Dim {
        line = line.patch_style(theme.since.seen);
    }
    let mut actions = Vec::new();
    if let Some((text, Some(action))) = &label {
        // The label leads the trailing part, which stands against the right edge whole when
        // it fits; the button is registered only where the painted row shows it.
        let cells = display_width(text);
        if let Some(start) = width.checked_sub(trailing)
            && line.viewport(start, cells).plain_text() == *text
        {
            actions.push(ActionCells {
                row: 0,
                cells: u16::try_from(start).unwrap_or(u16::MAX)
                    ..u16::try_from(start + cells).unwrap_or(u16::MAX),
                action: ItemAction::Compare(*action),
            });
        }
    }
    ItemRows::lines(vec![line], actions)
}

fn hunk_header_line(
    item: &HunkHeaderItem,
    range: &str,
    layers: &str,
    label: Option<&(String, Option<compare::CompareAction>)>,
    theme: &ReviewTheme,
    width: usize,
    indent: usize,
) -> (Line, usize) {
    let mut content = vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(range.to_owned(), theme.hunk),
    ];
    if let Some(heading) = &item.heading {
        content.push(Span::raw(" "));
        content.push(Span::styled(heading.to_string(), theme.text));
    }
    let mut trailing = Vec::new();
    if let Some((text, action)) = label {
        trailing.push(Span::styled(
            text.clone(),
            if action.is_some() {
                theme.gap_action
            } else {
                theme.since.label
            },
        ));
        trailing.push(Span::raw(" "));
    }
    if !layers.is_empty() {
        trailing.push(Span::styled(layers.to_owned(), theme.badge_open));
        trailing.push(Span::raw(" "));
    }
    let trailing = Line::from_spans(trailing);
    let line = header_line(
        &Line::from_spans(content),
        &trailing,
        width,
        theme.hunk_fill,
    );
    (line, trailing.width())
}

/// One labelled part of a gap row.
struct Part {
    text: String,
    action: Option<GapAction>,
}

/// The gap row variants from widest to narrowest; the first that fits is shown. The narrowest
/// has no interactive segments (activating the row reveals below).
fn gap_variants(gap: &GapItem, step: u32, theme: &ReviewTheme) -> Vec<Vec<Part>> {
    let icons = &theme.icons;
    let separator = icons.separator;
    let text = |text: String| Part { text, action: None };
    let act = |text: String, action| Part {
        text,
        action: Some(action),
    };
    let hidden = gap.hidden_lines();
    let threads = if gap.hidden_threads > 0 {
        format!("{separator}{}{}", icons.thread, gap.hidden_threads)
    } else {
        String::new()
    };
    let count_long = hidden.map_or_else(
        || "more lines".to_owned(),
        |hidden| format!("{hidden} hidden line{}", if hidden == 1 { "" } else { "s" }),
    );
    let count_short = hidden.map_or_else(|| icons.ellipsis.to_owned(), |hidden| hidden.to_string());
    let small = hidden.is_some_and(|hidden| hidden <= step);
    let open = gap.state == GapState::OpenEnded;
    let mut full = vec![text(format!("{} ", icons.gap_rule))];
    let mut compact = Vec::new();
    if small {
        full.push(act(format!("show {count_long}"), GapAction::All));
        compact.push(act(
            format!("{}{count_short}", icons.reveal_all),
            GapAction::All,
        ));
    } else {
        if !open {
            full.push(act(format!("{} {step}", icons.reveal_up), GapAction::Up));
            full.push(text(separator.to_owned()));
            compact.push(act(format!("{}{step}", icons.reveal_up), GapAction::Up));
            compact.push(text(" ".to_owned()));
        }
        full.push(text(count_long));
        full.push(text(separator.to_owned()));
        full.push(act(
            format!("{} {step}", icons.reveal_down),
            GapAction::Down,
        ));
        full.push(text(separator.to_owned()));
        full.push(act("all".to_owned(), GapAction::All));
        compact.push(text(count_short.clone()));
        compact.push(text(" ".to_owned()));
        compact.push(act(format!("{}{step}", icons.reveal_down), GapAction::Down));
        compact.push(text(" ".to_owned()));
        compact.push(act("all".to_owned(), GapAction::All));
    }
    full.push(text(format!("{threads} {}", icons.gap_rule)));
    vec![
        full,
        compact,
        vec![text(format!("{} {count_short}", icons.ellipsis))],
    ]
}

fn gap_rows(gap: &GapItem, params: &ViewParams, width: usize, indent: usize) -> ItemRows {
    let theme = &params.theme;
    let variants = gap_variants(gap, params.expand_step, theme);
    let fits = |parts: &[Part], indent: usize| {
        indent
            + parts
                .iter()
                .map(|part| display_width(&part.text))
                .sum::<usize>()
            <= width
    };
    // Prefer the aligned indent; drop it before degrading the label.
    let (parts, indent) = variants
        .iter()
        .find_map(|parts| {
            if fits(parts, indent) {
                Some((parts, indent))
            } else {
                fits(parts, 0).then_some((parts, 0))
            }
        })
        .unwrap_or_else(|| (variants.last().expect("gap variants"), 0));
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let mut actions = Vec::new();
    let mut x = indent;
    for part in parts {
        let cells = display_width(&part.text);
        let style = if part.action.is_some() {
            theme.gap_action
        } else {
            theme.gap
        };
        spans.push(Span::styled(part.text.clone(), style));
        if let Some(action) = part.action
            && x + cells <= width
        {
            actions.push(ActionCells {
                row: 0,
                cells: u16::try_from(x).unwrap_or(u16::MAX)
                    ..u16::try_from(x + cells).unwrap_or(u16::MAX),
                action: ItemAction::Gap(action),
            });
        }
        x += cells;
    }
    ItemRows {
        lines: vec![Line::from_spans(spans).truncate(width)],
        height: 1,
        actions,
        diff: None,
        selection: Vec::new(),
        lift: None,
    }
}

/// Selection runs of a diff item's painted text, in item coordinates: one run per painted row
/// segment, with the units of the row layout's own grapheme placement (so tabs, wide graphemes,
/// and zero-width characters map exactly as painted). The order is the side; the item's
/// position is added when painting (indices move).
fn selection_runs(
    item: &ReviewItem,
    rows: &ItemRows,
    revision: u64,
) -> Vec<(u16, SelectionTextRun)> {
    let Some(layout) = rows.diff.as_ref() else {
        return Vec::new();
    };
    let key = RowKey(item.key()).to_string();
    let content = [format!("{key}.0"), format!("{key}.1")];
    let top = rows.content_top();
    let mut runs = Vec::new();
    for segment in layout.segments() {
        let Ok(row) = u16::try_from(segment.row) else {
            continue;
        };
        let row = row.saturating_add(top);
        let cells = layout.selection_cells(segment);
        if cells.is_empty() {
            continue;
        }
        let side = match segment.side {
            DiffSourceSide::Old => 0,
            DiffSourceSide::New => 1,
        };
        runs.push((
            row,
            SelectionTextRun::new(
                SELECTION_SCOPE,
                content[usize::from(side == 1)].as_str(),
                bmux_tui::geometry::Point::new(0, row),
                side,
                cells.into(),
            )
            .revision(revision),
        ));
    }
    runs
}

/// Selection scope of the document's diff text.
pub const SELECTION_SCOPE: &str = "review.document";

/// Comment lines shown per comment before eliding the rest.
const MAX_COMMENT_ROWS: usize = 12;

/// `lines` with `prefix` cells of padding before each, clipped to `width`.
fn indented(lines: Vec<Line>, prefix: &str, width: usize) -> Vec<Line> {
    lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::raw(prefix.to_owned())];
            spans.extend(line.spans);
            Line::from_spans(spans).truncate(width)
        })
        .collect()
}

/// `text` rendered as markdown in `width` cells, at most `max` rows (the last an ellipsis row
/// when rows were elided).
#[must_use]
pub fn markdown_lines(text: &str, width: usize, max: usize, theme: &ReviewTheme) -> Vec<Line> {
    markdown(text, width, max, theme)
}

/// `text` rendered as markdown in `width` cells: at most `max` rows, the last an ellipsis row
/// when rows were elided.
fn markdown(text: &str, width: usize, max: usize, theme: &ReviewTheme) -> Vec<Line> {
    markdown_cut(text, width, max, theme).0
}

/// How raw HTML in markdown is shown (`[tui.markdown] html`): the
/// [`bcode_markdown_render::MarkdownHtmlMode`] index, set once configuration loads.
static MARKDOWN_HTML: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

const MARKDOWN_HTML_MODES: [bcode_markdown_render::MarkdownHtmlMode; 3] = [
    bcode_markdown_render::MarkdownHtmlMode::Render,
    bcode_markdown_render::MarkdownHtmlMode::Strip,
    bcode_markdown_render::MarkdownHtmlMode::Raw,
];

/// Show raw HTML in every markdown text of the review as `mode`.
pub fn set_markdown_html(mode: bcode_markdown_render::MarkdownHtmlMode) {
    let index = MARKDOWN_HTML_MODES
        .iter()
        .position(|candidate| *candidate == mode)
        .unwrap_or(0);
    MARKDOWN_HTML.store(
        u8::try_from(index).unwrap_or(0),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The configured raw HTML presentation.
fn markdown_html() -> bcode_markdown_render::MarkdownHtmlMode {
    MARKDOWN_HTML_MODES
        .get(usize::from(
            MARKDOWN_HTML.load(std::sync::atomic::Ordering::Relaxed),
        ))
        .copied()
        .unwrap_or_default()
}

/// Which `<picture>` sources markdown shows: 0 unknown, 1 light, 2 dark; follows the theme.
static MARKDOWN_COLOR_SCHEME: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Choose `<picture>` sources in every markdown text of the review for `scheme` (the theme's
/// light/dark appearance); `None` leaves the choice to the renderer.
pub fn set_markdown_color_scheme(scheme: Option<bcode_markdown_render::MarkdownColorScheme>) {
    let index = match scheme {
        None => 0,
        Some(bcode_markdown_render::MarkdownColorScheme::Light) => 1,
        Some(bcode_markdown_render::MarkdownColorScheme::Dark) => 2,
    };
    MARKDOWN_COLOR_SCHEME.store(index, std::sync::atomic::Ordering::Relaxed);
}

fn markdown_color_scheme() -> Option<bcode_markdown_render::MarkdownColorScheme> {
    match MARKDOWN_COLOR_SCHEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(bcode_markdown_render::MarkdownColorScheme::Light),
        2 => Some(bcode_markdown_render::MarkdownColorScheme::Dark),
        _ => None,
    }
}

/// Markdown render options for `width` cells under the review's configuration and theme.
pub(crate) fn markdown_options(width: u16) -> bcode_markdown_render::MarkdownRenderOptions {
    let options =
        bcode_markdown_render::MarkdownRenderOptions::new(width).with_html(markdown_html());
    match markdown_color_scheme() {
        Some(scheme) => options.with_color_scheme(scheme),
        None => options,
    }
}

/// [`markdown`], and whether rows were elided.
fn markdown_cut(text: &str, width: usize, max: usize, theme: &ReviewTheme) -> (Vec<Line>, bool) {
    let width = u16::try_from(width.max(1)).unwrap_or(u16::MAX);
    let options = markdown_options(width);
    let mut lines = bcode_markdown_render::render_markdown(text, &options).lines;
    let cut = lines.len() > max;
    if cut {
        lines.truncate(max.saturating_sub(1));
        lines.push(Line::from_spans(vec![Span::styled(
            theme.icons.ellipsis,
            theme.muted,
        )]));
    }
    if lines.is_empty() {
        lines.push(Line::default());
    }
    (lines, cut)
}

/// Rendered markdown kept for reuse, newest last.
const RENDERED_MARKDOWN_ENTRIES: usize = 32;

/// One rendered markdown text: its inputs and its rows.
struct RenderedMarkdown {
    text: String,
    width: u16,
    streaming: bool,
    html: bcode_markdown_render::MarkdownHtmlMode,
    lines: std::rc::Rc<[Line]>,
}

thread_local! {
    /// Recently rendered whole texts. Rows of AI conversations are rebuilt whenever their
    /// session changes (every spinner frame while it works), and their answers are shown in
    /// full, so each text is rendered once per width rather than on every rebuild.
    static RENDERED_MARKDOWN: RefCell<std::collections::VecDeque<RenderedMarkdown>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}

/// Every row of `text` rendered as markdown in `width` cells (as an incomplete document while
/// `streaming`), reusing a recent rendering of the same text at the same width. For AI answers,
/// which are shown in full and rebuilt often.
pub(crate) fn markdown_all_rows(text: &str, width: usize, streaming: bool) -> Vec<Line> {
    let width = u16::try_from(width.max(1)).unwrap_or(u16::MAX);
    let html = markdown_html();
    let cached = RENDERED_MARKDOWN.with_borrow(|entries| {
        entries
            .iter()
            .find(|entry| {
                entry.width == width
                    && entry.streaming == streaming
                    && entry.html == html
                    && entry.text == text
            })
            .map(|entry| entry.lines.clone())
    });
    let lines = cached.unwrap_or_else(|| {
        let mut options = markdown_options(width);
        options.streaming = streaming;
        let lines: std::rc::Rc<[Line]> = bcode_markdown_render::render_markdown(text, &options)
            .lines
            .into();
        RENDERED_MARKDOWN.with_borrow_mut(|entries| {
            if entries.len() >= RENDERED_MARKDOWN_ENTRIES {
                entries.pop_front();
            }
            entries.push_back(RenderedMarkdown {
                text: text.to_owned(),
                width,
                streaming,
                html,
                lines: lines.clone(),
            });
        });
        lines
    });
    if lines.is_empty() {
        vec![Line::default()]
    } else {
        lines.to_vec()
    }
}

/// Action rows: labelled buttons placed left to right after `indent`, wrapping onto further
/// rows (starting at item row `row`) when the next one does not fit. Each button is kept whole;
/// one wider than a whole row is dropped (with every later one).
fn action_row(
    buttons: &[(&str, ItemAction)],
    row: u16,
    indent: usize,
    width: usize,
    theme: &ReviewTheme,
) -> (Vec<Line>, Vec<ActionCells<ItemAction>>) {
    let indent = indent.min(width);
    let separator = display_width(theme.icons.separator);
    let mut lines = Vec::new();
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let mut actions = Vec::new();
    let mut x = indent;
    let mut first = true;
    for (label, action) in buttons {
        let cells = display_width(label);
        if indent + cells > width {
            break;
        }
        let gap = if first { 0 } else { separator };
        if x + gap + cells > width {
            lines.push(Line::from_spans(std::mem::take(&mut spans)).truncate(width));
            spans.push(Span::raw(" ".repeat(indent)));
            x = indent;
        } else if gap > 0 {
            spans.push(Span::styled(theme.icons.separator, theme.muted));
            x += gap;
        }
        first = false;
        spans.push(Span::styled((*label).to_owned(), theme.gap_action));
        actions.push(ActionCells {
            row: row.saturating_add(u16::try_from(lines.len()).unwrap_or(u16::MAX)),
            cells: u16::try_from(x).unwrap_or(u16::MAX)
                ..u16::try_from(x + cells).unwrap_or(u16::MAX),
            action: *action,
        });
        x += cells;
    }
    lines.push(Line::from_spans(spans).truncate(width));
    (lines, actions)
}

const fn outdated_label(reason: bcode_code_review::document::OutdatedReason) -> &'static str {
    use bcode_code_review::document::OutdatedReason;
    match reason {
        OutdatedReason::FileMissing => "outdated: file not in review",
        OutdatedReason::LineMissing => "outdated: line removed",
        OutdatedReason::LineChanged => "outdated: lines changed",
        OutdatedReason::PlaceUnclear => "outdated: place not clear",
        OutdatedReason::RevisionChanged => "outdated: older revision",
        OutdatedReason::ContentChanged => "outdated: file changed",
    }
}

/// Rows of a thread: a card (see [`thread_card`]) with its comments, suggestions and buttons;
/// one row when folded.
fn thread_rows(
    thread: &bcode_code_review::document::ThreadItem,
    notes: &super::notes::ReviewNotes,
    folds: &Folds,
    card: thread_card::Params,
    theme: &ReviewTheme,
    width: usize,
    indent: usize,
) -> ItemRows {
    // A thread on the review or a layer as a whole starts at the left edge.
    let indent = if thread.placement == bcode_code_review::document::AnchorPlacement::Review {
        0
    } else {
        indent
    };
    let look = Look::of(&thread.thread_id, folds, theme);
    let layout = card.layout(indent, width);
    let inner = layout.inner();
    let mut card = match (
        notes.external(&thread.thread_id),
        notes.remote(&thread.thread_id),
    ) {
        (Some(external), _) => external_card(thread, external, notes, &look, theme, inner),
        (None, Some(remote)) => remote_card(thread, remote, notes, &look, theme, inner),
        (None, None) => local_card(thread, notes, &look, theme, inner),
    };
    let was = follow::old_text(thread.placement, thread.original.as_deref(), theme, inner);
    if !was.is_empty() {
        card.sections.insert(
            0,
            thread_card::Section {
                lines: was,
                actions: Vec::new(),
            },
        );
    }
    card.rows(layout, theme)
}

/// What a thread card shows besides its comments: folded, viewed, new.
struct Look {
    folded: bool,
    /// Long comments show in full.
    expanded: bool,
    viewed: bcode_code_review::threads::ThreadViewed,
    new: std::collections::BTreeSet<String>,
    checkbox: Span,
}

impl Look {
    /// How the card with `key` (a thread id, or an AI answer's [`thread_card::ai_key`]) looks.
    fn of(key: &str, folds: &Folds, theme: &ReviewTheme) -> Self {
        let look = folds.threads.get(key);
        let viewed = look.map_or(bcode_code_review::threads::ThreadViewed::Unviewed, |look| {
            look.viewed
        });
        let checkbox = if viewed.is_viewed() {
            Span::styled(format!("{} Viewed", theme.icons.viewed), theme.viewed)
        } else {
            Span::styled(format!("{} Viewed", theme.icons.unviewed), theme.muted)
        };
        Self {
            folded: folds.collapsed.contains(key),
            expanded: folds.expanded.contains(key),
            viewed,
            new: look.map_or_default(|look| look.new.clone()),
            checkbox,
        }
    }

    /// Rows of one comment shown: all when expanded, else at most [`MAX_COMMENT_ROWS`].
    const fn comment_rows(&self) -> usize {
        if self.expanded {
            usize::MAX
        } else {
            MAX_COMMENT_ROWS
        }
    }

    /// The *Show all* or *Show less* button, first of `buttons`, when a comment was cut
    /// (`cut`) or the card shows them in full.
    fn show_all_button(&self, cut: bool, buttons: &mut Vec<(&str, ItemAction)>) {
        if cut || self.expanded {
            buttons.insert(
                0,
                (
                    if self.expanded {
                        "Show less"
                    } else {
                        "Show all"
                    },
                    ItemAction::Thread(ThreadAction::ShowAll),
                ),
            );
        }
    }

    /// The fold chevron.
    fn chevron(&self, theme: &ReviewTheme) -> Span {
        Span::styled(
            if self.folded {
                theme.icons.collapsed
            } else {
                theme.icons.menu
            },
            theme.muted,
        )
    }

    /// `• N new`, when comments came since it was viewed.
    fn new_chip(&self, theme: &ReviewTheme) -> Option<Vec<Span>> {
        let new = self.viewed.new_count();
        (new > 0).then(|| {
            vec![Span::styled(
                format!("{} {new} new", theme.icons.new),
                theme.badge_draft,
            )]
        })
    }

    /// The frame: resolved, waiting on you, viewed, or unviewed.
    const fn border(&self, resolved: bool, waiting: bool, theme: &ReviewTheme) -> Style {
        if resolved {
            theme.threads.resolved
        } else if waiting {
            theme.threads.waiting
        } else if self.viewed.is_viewed() {
            theme.threads.viewed
        } else {
            theme.threads.unviewed
        }
    }
}

/// `L12` or `L12-18`, for line anchors.
fn line_reference(
    lines: Option<(bcode_code_review_models::ReviewLineSide, u32, u32)>,
    theme: &ReviewTheme,
) -> Vec<Span> {
    lines.map_or_else(Vec::new, |(_, start, end)| {
        vec![Span::styled(
            if start == end {
                format!("L{end}")
            } else {
                format!("L{start}-{end}")
            },
            theme.muted,
        )]
    })
}

/// A comment's byline (author, age, `• new`) and its markdown, at `inner` cells and at most
/// `max` rows; and whether rows were cut.
fn comment_section(
    author: &str,
    at: Option<u64>,
    new: bool,
    body: &str,
    theme: &ReviewTheme,
    inner: usize,
    max: usize,
) -> (thread_card::Section, bool) {
    let mut byline = vec![Span::styled(author.to_owned(), theme.title)];
    let age = crate::conversation::ago(at);
    if !age.is_empty() {
        byline.push(Span::styled(
            format!(" {} {age}", theme.icons.separator.trim()),
            theme.muted,
        ));
    }
    if new {
        byline.push(Span::raw("  "));
        byline.push(Span::styled(
            format!("{} new", theme.icons.new),
            theme.badge_draft,
        ));
    }
    let mut lines = vec![Line::from_spans(byline).truncate(inner)];
    let (body, cut) = markdown_cut(body, inner, max, theme);
    lines.extend(body);
    (
        thread_card::Section {
            lines,
            actions: Vec::new(),
        },
        cut,
    )
}

/// The header chips of your own thread: its comments, kind and severity, and state.
fn local_title(
    thread: &bcode_code_review::document::ThreadItem,
    notes: &super::notes::ReviewNotes,
    comments: &[&bcode_code_review_models::DraftComment],
    look: &Look,
    theme: &ReviewTheme,
) -> Vec<Vec<Span>> {
    let icons = &theme.icons;
    let mut title = vec![
        vec![
            look.chevron(theme),
            Span::raw(" "),
            Span::styled(icons.thread, theme.thread),
            Span::raw(" "),
            Span::styled(
                format!(
                    "{} comment{}",
                    comments.len(),
                    if comments.len() == 1 { "" } else { "s" }
                ),
                theme.thread,
            ),
        ],
        vec![Span::styled(
            format!(
                "{}{}{}",
                super::notes::kind_label(thread.kind),
                icons.separator,
                super::notes::severity_label(thread.severity)
            ),
            theme.muted,
        )],
        vec![if thread.resolved {
            Span::styled("resolved", theme.badge_resolved)
        } else {
            Span::styled("open", theme.badge_open)
        }],
    ];
    title.extend(follow::chip(
        thread.placement,
        thread.original.as_deref(),
        theme,
    ));
    if comments
        .iter()
        .any(|comment| super::notes::is_local(&comment.comment_id))
    {
        title.push(vec![Span::styled("saving…", theme.badge_draft)]);
    }
    if notes.is_published(&thread.thread_id) {
        title.push(vec![Span::styled("published", theme.badge_resolved)]);
    }
    title
}

/// The card of your own thread.
fn local_card<'a>(
    thread: &bcode_code_review::document::ThreadItem,
    notes: &super::notes::ReviewNotes,
    look: &Look,
    theme: &ReviewTheme,
    inner: usize,
) -> thread_card::Card<'a> {
    let comments = notes.thread(&thread.thread_id);
    let title = local_title(thread, notes, &comments, look, theme);
    let mut cut = false;
    let mut sections: Vec<thread_card::Section> = comments
        .iter()
        .map(|comment| {
            let (section, cut_here) = comment_section(
                "you",
                Some(comment.created_at_ms),
                false,
                &comment.body,
                theme,
                inner,
                look.comment_rows(),
            );
            cut |= cut_here;
            section
        })
        .collect();
    let (lines, actions) = suggestion_rows(
        &thread.suggestion_ids,
        notes,
        theme,
        0,
        inner,
        0,
        |action| {
            ItemAction::Thread(match action {
                SuggestionAction::Accept => ThreadAction::Accept,
                SuggestionAction::Refine => ThreadAction::Refine,
                SuggestionAction::Reject => ThreadAction::Reject,
            })
        },
    );
    if !lines.is_empty() {
        sections.push(thread_card::Section { lines, actions });
    }
    let mut buttons: Vec<(&str, ItemAction)> = if thread.resolved {
        vec![
            ("Reopen", ItemAction::Thread(ThreadAction::Resolve)),
            ("Reply", ItemAction::Thread(ThreadAction::Reply)),
        ]
    } else {
        vec![
            ("Reply", ItemAction::Thread(ThreadAction::Reply)),
            ("Edit", ItemAction::Thread(ThreadAction::Edit)),
            ("Delete", ItemAction::Thread(ThreadAction::Delete)),
            ("Resolve", ItemAction::Thread(ThreadAction::Resolve)),
            ("Ask Bcode", ItemAction::Thread(ThreadAction::Ask)),
        ]
    };
    look.show_all_button(cut, &mut buttons);
    thread_card::Card {
        title,
        viewed: Some(look.checkbox.clone()),
        sections,
        buttons,
        footer: line_reference(thread.lines, theme),
        border: look.border(thread.resolved, false, theme),
        folded: look.folded,
    }
}

/// An action on the latest pending suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuggestionAction {
    Accept,
    Refine,
    Reject,
}

/// Rows of suggestions: one per suggestion (status and first line), then Accept, Refine, and
/// Reject buttons for the latest pending one. Rows start at `first_row` of the item.
fn suggestion_rows(
    ids: &[String],
    notes: &super::notes::ReviewNotes,
    theme: &ReviewTheme,
    indent: usize,
    width: usize,
    first_row: u16,
    action: impl Fn(SuggestionAction) -> ItemAction,
) -> (Vec<Line>, Vec<ActionCells<ItemAction>>) {
    use bcode_code_review_models::ReviewSuggestionStatus;
    let pad = " ".repeat(indent.min(width));
    let mut lines = Vec::new();
    let suggestions: Vec<_> = ids.iter().filter_map(|id| notes.suggestion(id)).collect();
    for suggestion in &suggestions {
        let (label, style) = match suggestion.status {
            ReviewSuggestionStatus::Suggested => ("suggested ", theme.badge_ai),
            ReviewSuggestionStatus::Refining => ("refining… ", theme.badge_draft),
            ReviewSuggestionStatus::Accepted => ("accepted ", theme.badge_resolved),
            ReviewSuggestionStatus::Rejected => ("rejected ", theme.badge_outdated),
        };
        lines.push(
            Line::from_spans(vec![
                Span::raw(pad.clone()),
                Span::styled(label, style),
                Span::styled(
                    suggestion
                        .body
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    theme.text,
                ),
            ])
            .truncate(width),
        );
    }
    let pending = suggestions
        .iter()
        .any(|suggestion| suggestion.status == ReviewSuggestionStatus::Suggested);
    let actions = if pending {
        let row = first_row.saturating_add(u16::try_from(lines.len()).unwrap_or(u16::MAX));
        let buttons = [
            ("Accept", action(SuggestionAction::Accept)),
            ("Refine", action(SuggestionAction::Refine)),
            ("Reject", action(SuggestionAction::Reject)),
        ];
        let (rows, placed) = action_row(&buttons, row, indent.min(width), width, theme);
        lines.extend(rows);
        placed
    } else {
        Vec::new()
    };
    (lines, actions)
}

/// The card of an imported (read-only) thread: its provider, remote state and mapping, then
/// each comment with its author. Imported threads have no buttons that change them.
fn external_card<'a>(
    thread: &bcode_code_review::document::ThreadItem,
    external: &super::notes::ExternalThread,
    notes: &super::notes::ReviewNotes,
    look: &Look,
    theme: &ReviewTheme,
    inner: usize,
) -> thread_card::Card<'a> {
    use bcode_code_review_models::{ExternalAnchorMappingStatus, ExternalReviewThreadState};
    let icons = &theme.icons;
    let comments = notes.thread(&thread.thread_id);
    let mut title = vec![
        vec![
            look.chevron(theme),
            Span::raw(" "),
            Span::styled(icons.thread, theme.thread),
            Span::raw(" "),
            Span::styled("imported", theme.badge_ai),
        ],
        vec![Span::styled(
            format!(
                "{}{}{} comment{}",
                external.provider_id,
                icons.separator,
                comments.len(),
                if comments.len() == 1 { "" } else { "s" }
            ),
            theme.muted,
        )],
        vec![match external.state {
            ExternalReviewThreadState::Open => Span::styled("open", theme.badge_open),
            ExternalReviewThreadState::Resolved => Span::styled("resolved", theme.badge_resolved),
            ExternalReviewThreadState::Outdated => Span::styled("outdated", theme.badge_outdated),
        }],
    ];
    if let Some(chip) = look.new_chip(theme) {
        title.insert(1, chip);
    }
    match external.mapping {
        ExternalAnchorMappingStatus::Exact => {}
        ExternalAnchorMappingStatus::Approximate => {
            title.push(vec![Span::styled("approximate", theme.badge_outdated)]);
        }
        ExternalAnchorMappingStatus::Unmappable => {
            title.push(vec![Span::styled(
                "not in this review",
                theme.badge_outdated,
            )]);
        }
    }
    title.extend(follow::chip(
        thread.placement,
        thread.original.as_deref(),
        theme,
    ));
    let mut sections = Vec::new();
    if let Some(message) = &external.message {
        sections.push(thread_card::Section {
            lines: vec![
                Line::from_spans(vec![Span::styled(message.clone(), theme.muted)]).truncate(inner),
            ],
            actions: Vec::new(),
        });
    }
    let mut cut = false;
    for comment in &comments {
        let author = external
            .authors
            .get(&comment.comment_id)
            .map_or("unknown", String::as_str);
        let (section, cut_here) = comment_section(
            author,
            Some(comment.created_at_ms),
            look.new.contains(&comment.comment_id),
            &comment.body,
            theme,
            inner,
            look.comment_rows(),
        );
        cut |= cut_here;
        sections.push(section);
    }
    let resolved = external.state == ExternalReviewThreadState::Resolved;
    let mut buttons = Vec::new();
    look.show_all_button(cut, &mut buttons);
    thread_card::Card {
        title,
        viewed: Some(look.checkbox.clone()),
        sections,
        buttons,
        footer: line_reference(thread.lines, theme),
        border: look.border(resolved, false, theme),
        folded: look.folded,
    }
}

/// The card of a pull request thread read from its provider: who said what and when, how it
/// sits on this review, and Reply, Resolve or Reopen, Open and Ask buttons for what the
/// provider and the viewer's permissions allow. Replies held for the next review show in it.
fn remote_card<'a>(
    thread: &bcode_code_review::document::ThreadItem,
    remote: &super::notes::RemoteThreadInfo,
    notes: &super::notes::ReviewNotes,
    look: &Look,
    theme: &ReviewTheme,
    inner: usize,
) -> thread_card::Card<'a> {
    let comments = notes.thread(&thread.thread_id);
    let held = comments
        .iter()
        .filter(|comment| !comment.comment_id.starts_with(super::notes::REMOTE_PREFIX))
        .count();
    let title = remote_title(remote, &comments, held, look, theme);
    let mut cut = false;
    let sections = comments
        .iter()
        .map(|comment| {
            let (author, at) = remote.authors.get(&comment.comment_id).map_or_else(
                || ("you · held for your review".to_owned(), None),
                |(author, at)| (author.clone(), *at),
            );
            let (section, cut_here) = comment_section(
                &author,
                at,
                look.new.contains(&comment.comment_id),
                &comment.body,
                theme,
                inner,
                look.comment_rows(),
            );
            cut |= cut_here;
            section
        })
        .collect();
    let mut buttons: Vec<(&str, ItemAction)> = Vec::new();
    if remote.can_reply && !remote.resolved {
        buttons.push(("Reply", ItemAction::Thread(ThreadAction::Reply)));
    }
    if remote.can_resolve {
        buttons.push((
            if remote.resolved { "Reopen" } else { "Resolve" },
            ItemAction::Thread(ThreadAction::Resolve),
        ));
    }
    if remote.url.is_some() {
        buttons.push(("Open ↗", ItemAction::Thread(ThreadAction::Open)));
    }
    if !remote.resolved {
        buttons.push(("Ask Bcode", ItemAction::Thread(ThreadAction::Ask)));
    }
    look.show_all_button(cut, &mut buttons);
    thread_card::Card {
        title,
        viewed: Some(look.checkbox.clone()),
        sections,
        buttons,
        footer: line_reference(thread.lines, theme),
        border: look.border(remote.resolved, remote.waiting, theme),
        folded: look.folded,
    }
}

/// The header chips of a pull request thread: who started it, where, what is new, its state,
/// and how it sits on the review.
fn remote_title(
    remote: &super::notes::RemoteThreadInfo,
    comments: &[&bcode_code_review_models::DraftComment],
    held: usize,
    look: &Look,
    theme: &ReviewTheme,
) -> Vec<Vec<Span>> {
    use bcode_code_review::conversation::Placement;
    let icons = &theme.icons;
    let first = comments
        .first()
        .and_then(|comment| remote.authors.get(&comment.comment_id));
    let mut lead = vec![
        look.chevron(theme),
        Span::raw(" "),
        Span::styled(icons.thread, theme.thread),
        Span::raw(" "),
    ];
    if let Some((author, _)) = first {
        lead.push(Span::styled(author.clone(), theme.title));
    }
    let remote_count = comments.len() - held;
    let mut title = vec![
        lead,
        vec![Span::styled(
            format!(
                "on {}{}{remote_count} comment{}",
                remote.provider_label,
                icons.separator,
                if remote_count == 1 { "" } else { "s" }
            ),
            theme.muted,
        )],
    ];
    match look.new_chip(theme) {
        Some(chip) => title.push(chip),
        None if remote.new && !look.viewed.is_viewed() => {
            title.push(vec![Span::styled(
                format!("{} new", icons.new),
                theme.badge_draft,
            )]);
        }
        None => {}
    }
    if remote.waiting {
        title.push(vec![Span::styled("waiting on you", theme.pill_warning)]);
    }
    if remote.resolved {
        title.push(vec![Span::styled("resolved", theme.badge_resolved)]);
    } else if remote.outdated {
        title.push(vec![Span::styled("outdated", theme.badge_outdated)]);
    }
    let placement = match remote.placement {
        Placement::Exact => None,
        Placement::Moved => Some("moved with its code"),
        Placement::Near => Some("near its code, which changed since"),
        Placement::OnFile => Some("on an older version"),
        Placement::OnLayer => Some("on a file this layer no longer changes"),
    };
    if let Some(placement) = placement {
        title.push(vec![Span::styled(placement, theme.badge_outdated)]);
    }
    if held > 0 {
        title.push(vec![Span::styled(
            format!(
                "{} {held} {} held for your review",
                icons.draft,
                if held == 1 { "reply" } else { "replies" }
            ),
            theme.badge_draft,
        )]);
    }
    title
}

/// Component of one document item.
pub struct ItemView<'a> {
    id: LayoutId,
    key: ItemKey,
    index: usize,
    context: &'a RowContext<'a>,
    interaction: &'a Interaction,
    flags: ItemFlags,
}

impl<'a> ItemView<'a> {
    /// Component of the item at `index`.
    #[must_use]
    pub const fn new(
        id: LayoutId,
        key: ItemKey,
        index: usize,
        context: &'a RowContext<'a>,
        interaction: &'a Interaction,
        flags: ItemFlags,
    ) -> Self {
        Self {
            id,
            key,
            index,
            context,
            interaction,
            flags,
        }
    }

    fn rows(&self, width: u64) -> Arc<ItemRows> {
        self.context
            .rows(self.index, u16::try_from(width).unwrap_or(u16::MAX))
    }

    const fn is_composer(&self) -> bool {
        matches!(self.key, ItemKey::Composer)
    }

    /// The composer is a card: its rows sit on `surface_alt` with an accent bar in the gutter
    /// beside the editor, two cells left of where the editor starts.
    fn paint_composer(&self, width: u16, height: u16, cx: &mut PaintCx<'_, '_>) {
        let (Some(composer), Some(layout)) =
            (self.context.composer, self.context.composer_layout(width))
        else {
            return;
        };
        let theme = &self.context.params.theme;
        cx.with_style(theme.tiers.surface_alt, |cx| {
            cx.fill(LocalRect::new(0, 0, width, height), " ", Style::new());
            self.paint_composer_content(composer, &layout, width, height, cx);
        });
        if layout.indent >= 2 {
            let bar = Style::new()
                .fg(theme.tiers.accent.fg.unwrap_or_default())
                .bg(theme.tiers.surface_alt.bg.unwrap_or_default());
            cx.fill(
                LocalRect::new(i32::from(layout.indent - 2), 0, 1, height),
                theme.icons.accent_bar,
                theme.tiers.surface_alt.patch(bar),
            );
        }
        let last = height.saturating_sub(1);
        for (number, button) in layout.buttons.iter().enumerate() {
            let cells = button
                .cells
                .end
                .min(width)
                .saturating_sub(button.cells.start);
            if cells > 0 && last > 0 {
                cx.push_hit(HitRegion::new(
                    format!("{}.composer.{number}", self.id.as_str()),
                    Rect::new(button.cells.start, last, cells, 1),
                ));
            }
        }
        cx.push_damage(LocalRect::new(0, 0, width, height));
    }

    fn paint_composer_content(
        &self,
        composer: &super::composer::Composer,
        layout: &super::composer::ComposerLayout,
        width: u16,
        height: u16,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let theme = &self.context.params.theme;
        cx.write_line(LocalRect::new(0, 0, width, 1), &layout.title);
        let inner = width.saturating_sub(layout.indent);
        if composer.preview {
            for (row, line) in (1_u16..).zip(&layout.preview) {
                if row >= height {
                    break;
                }
                cx.write_line(LocalRect::new(0, i64::from(row), width, 1), line);
            }
        } else if inner > 0 && layout.editor_rows > 0 {
            let editor = composer.editor(theme);
            let size = bmux_tui::geometry::Size::new(inner, layout.editor_rows);
            let node = editor.layout(Constraints::tight(size), &mut LayoutCx::new());
            let area = LocalRect::new(0, 0, inner, layout.editor_rows);
            cx.with_child(i32::from(layout.indent), 1, area, |cx| {
                editor.paint(&node, cx);
            });
            if let Some(completion) = composer.completion.as_ref()
                && layout.suggestions > 0
            {
                let header = 1 + layout.editor_rows;
                cx.write_line(
                    LocalRect::new(i32::from(layout.indent), i64::from(header), inner, 1),
                    &completion.header(theme),
                );
                let rows = layout.suggestions - 1;
                if rows > 0 {
                    let list = completion.list(theme);
                    let size = bmux_tui::geometry::Size::new(inner, rows);
                    let node = list.layout(Constraints::tight(size), &mut LayoutCx::new());
                    let area = LocalRect::new(0, 0, inner, rows);
                    cx.with_child(
                        i32::from(layout.indent),
                        i64::from(header + 1),
                        area,
                        |cx| {
                            list.paint(&node, cx);
                        },
                    );
                }
            }
        }
        let last = height.saturating_sub(1);
        cx.write_line(
            LocalRect::new(0, i64::from(last), width, 1),
            &layout.actions,
        );
    }

    /// Register the painted diff text in the document's selection scope as one BMUX text run
    /// per painted row segment, so a selection controller copies exactly the source text under
    /// the selected cells. Runs materialize their per-grapheme fragments only when the scene is
    /// queried, so registering costs one value per visible row.
    fn register_selection(&self, rows: &ItemRows, height: u16, cx: &mut PaintCx<'_, '_>) {
        let base = (self.index as u64).saturating_mul(2);
        for (_, run) in rows.selection.iter().filter(|(row, _)| *row < height) {
            let mut run = run.clone();
            run.order += base;
            cx.push_selection_text_run(run);
        }
    }

    /// Restyle search matches on the item's diff rows.
    fn paint_matches(&self, rows: &ItemRows, width: u16, cx: &mut PaintCx<'_, '_>) {
        let (Some(search), Some(layout), Some(item)) = (
            self.context.search,
            rows.diff.as_ref(),
            self.context.doc.item(self.index),
        ) else {
            return;
        };
        let Some(file) = item.file() else {
            return;
        };
        let theme = &self.context.params.theme;
        let mut sides: Vec<(ReviewLineSide, u32, DiffSourceSide)> = Vec::new();
        match item {
            ReviewItem::Line(line) => {
                let (side, number) = line.key_side();
                let Some(source) = layout.columns().first().map(|column| column.side) else {
                    return;
                };
                sides.push((side, number, source));
            }
            ReviewItem::LinePair(pair) => {
                if let Some(old) = &pair.old {
                    sides.push((ReviewLineSide::Old, old.line, DiffSourceSide::Old));
                }
                if let Some(new) = &pair.new {
                    sides.push((ReviewLineSide::New, new.line, DiffSourceSide::New));
                }
            }
            _ => return,
        }
        for (side, number, source) in sides {
            let key = (file.clone(), side, number);
            let Some(ranges) = search.lines.get(&key) else {
                continue;
            };
            let style = if search.current.as_ref() == Some(&key) {
                theme.search_current
            } else {
                theme.search_match
            };
            for (start, end) in ranges {
                for covered in layout.source_cells(source, *start..*end) {
                    let x = u16::try_from(covered.cells.start).unwrap_or(u16::MAX);
                    let cells = u16::try_from(covered.cells.len()).unwrap_or(0);
                    if x < width && cells > 0 {
                        cx.restyle(
                            LocalRect::new(
                                i32::from(x),
                                i64::try_from(covered.row).unwrap_or(0)
                                    + i64::from(rows.content_top()),
                                cells.min(width - x),
                                1,
                            ),
                            style,
                        );
                    }
                }
            }
        }
    }
}

impl Component for ItemView<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let width = constraints.max_width().min(u64::from(u16::MAX));
        let height = if self.is_composer() {
            self.context
                .composer_layout(u16::try_from(width).unwrap_or(u16::MAX))
                .map_or(1, |layout| layout.height)
        } else {
            self.rows(width).height
        };
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(width, height)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        if width == 0 || layout.size.height == 0 {
            return;
        }
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        if self.is_composer() {
            self.paint_composer(width, height, cx);
            return;
        }
        let theme = &self.context.params.theme;
        let rows = self.rows(layout.size.width);
        for (row, line) in (0_u16..height).zip(rows.lines.iter()) {
            cx.write_line(LocalRect::new(0, i64::from(row), width, 1), line);
        }
        // A raised card's edge rows are not the line: only its content shows the cursor.
        let content = rows.lift.as_ref().map_or_else(
            || LocalRect::new(0, 0, width, height),
            |lift| LocalRect::new(0, i64::from(lift.top), width, lift.content),
        );
        if self.flags.selected {
            cx.restyle(content, theme.selection);
        }
        if self.flags.cursor {
            cx.restyle(content, theme.cursor);
        }
        if self.flags.pinned_edge {
            // The bottom row of the pinned stack is underlined: content scrolls under the line.
            cx.restyle(
                LocalRect::new(0, i64::from(height - 1), width, 1),
                theme.files.pinned_edge,
            );
        }
        self.paint_matches(&rows, width, cx);
        self.context.paint_lift(&rows, width, height, cx);
        self.register_selection(&rows, height, cx);
        let comment = self
            .flags
            .hovered
            .then(|| rows.comment_cell())
            .flatten()
            .filter(|x| *x < width);
        if let Some(x) = comment {
            let y = rows.content_top();
            cx.write_line(
                LocalRect::new(i32::from(x), i64::from(y), 1, 1),
                &Line::from_spans(vec![Span::styled("+", theme.accent.patch(theme.selection))]),
            );
            cx.push_hit(HitRegion::new(
                format!("{}.{}.comment", self.id.as_str(), RowKey(self.key.clone())),
                Rect::new(x, y, 1, 1),
            ));
        }
        for (number, action) in rows.actions.iter().enumerate() {
            let cells = action
                .cells
                .end
                .min(width)
                .saturating_sub(action.cells.start);
            if cells > 0 && action.row < height {
                cx.push_hit(HitRegion::new(
                    format!(
                        "{}.{}.action.{number}",
                        self.id.as_str(),
                        RowKey(self.key.clone())
                    ),
                    Rect::new(action.cells.start, action.row, cells, 1),
                ));
            }
        }
        cx.push_damage(LocalRect::new(0, 0, width, height));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Event::Mouse(mouse) = event else {
            return EventOutcome::Ignored;
        };
        let kind = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => PointerKind::Down,
            MouseEventKind::Up(MouseButton::Left) => PointerKind::Up,
            MouseEventKind::Drag(MouseButton::Left) => PointerKind::Drag,
            MouseEventKind::Move => PointerKind::Moved,
            _ => return EventOutcome::Ignored,
        };
        let (x, y) = cx.local_point(mouse.position);
        let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
            return EventOutcome::Ignored;
        };
        let press = matches!(kind, PointerKind::Down | PointerKind::Up);
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        if self.is_composer() {
            let Some(composer) = self.context.composer_layout(width) else {
                return EventOutcome::Ignored;
            };
            let last = u16::try_from(composer.height.saturating_sub(1)).unwrap_or(0);
            // Suggestion rows follow the editor and the suggestions' header row.
            let first_suggestion = 2 + composer.editor_rows;
            let suggestion = (composer.suggestions > 1
                && x >= composer.indent
                && (first_suggestion..first_suggestion + composer.suggestions - 1).contains(&y))
            .then(|| super::composer::ComposerButton::Suggestion(y - first_suggestion));
            if let Some(action) = suggestion.or_else(|| {
                composer
                    .buttons
                    .iter()
                    .find(|button| y == last && button.cells.contains(&x))
                    .map(|button| button.action)
            }) && kind == PointerKind::Down
            {
                self.interaction.clicks.borrow_mut().push(ItemClick {
                    key: self.key.clone(),
                    action: ItemAction::Composer(action),
                });
            }
            // The composer owns its rows: no list activation or drag passes through it.
            return if press {
                EventOutcome::Handled
            } else {
                EventOutcome::Ignored
            };
        }
        let rows = self.rows(layout.size.width);
        let comment =
            (self.flags.hovered && y == rows.content_top() && rows.comment_cell() == Some(x))
                .then_some(ItemAction::Comment);
        let action = comment.or_else(|| {
            rows.actions
                .iter()
                .find(|action| action.row == y && action.cells.contains(&x))
                .map(|action| action.action)
        });
        if let Some(action) = action
            && press
        {
            if kind == PointerKind::Down {
                self.interaction.clicks.borrow_mut().push(ItemClick {
                    key: self.key.clone(),
                    action,
                });
            }
            return EventOutcome::Handled;
        }
        self.interaction.pointer.borrow_mut().push(PointerHit {
            key: self.key.clone(),
            kind,
            diff: rows.diff.is_some(),
        });
        EventOutcome::Ignored
    }

    fn revision(&self) -> ComponentRevision {
        let content = if self.is_composer() {
            self.context
                .composer
                .map_or(0, super::composer::Composer::revision)
        } else {
            self.context.doc.item(self.index).map_or(
                self.context.params.annotation_revision,
                |item| match item {
                    ReviewItem::Thread(_) | ReviewItem::AgentThread(_) => {
                        self.context.annotation_stamp(item)
                    }
                    _ => self.context.params.annotation_revision,
                },
            )
        };
        ComponentRevision::new(
            self.context.params.layout_revision ^ content.wrapping_mul(0x9e37_79b9),
            self.context.params.paint_revision.wrapping_mul(8)
                ^ self.flags.bits()
                ^ self.context.lift_paint_stamp().rotate_left(5),
        )
    }
}
