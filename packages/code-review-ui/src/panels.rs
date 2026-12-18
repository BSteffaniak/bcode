//! Panel layout of the review body and its narrow-width degradation.
//!
//! The body is a BMUX [`PanelLayout`]: the file panel, the review document, and the optional
//! threads, guide and assistant panels, each a bordered pane whose border shows focus, drawn and
//! driven by BMUX's `PanelLayoutComponent` (dividers on the panes' shared borders, the title-row
//! window controls, double clicks on a title row). Sizes and visibility are kept in
//! [`ReviewPanelState`] (the workspace's presentation state).
//!
//! **Degradation.** Decided per frame from the body size, in this order:
//!
//! 1. Below [`MIN_BORDERED_WIDTH`] columns or [`MIN_BORDERED_HEIGHT`] rows the review document
//!    takes the whole body without pane chrome, and no side panel is shown.
//! 2. The file panel shows when the user opened it (at least [`FILES_MIN_BODY`] columns), or
//!    when nobody chose and the body is at least [`FILES_AUTO_BODY`] columns. Its width is the
//!    user's width (default a quarter of the body, [`FILES_MIN_WIDTH`]..=[`FILES_DEFAULT_MAX`]
//!    columns); side panels give way so the document keeps [`REVIEW_MIN_WIDTH`] columns.
//! 3. The threads panel shows when the user opened it: to the right when the body is at least
//!    [`THREADS_RIGHT_BODY`] columns, under the document when the body has at least
//!    [`THREADS_BOTTOM_BODY_HEIGHT`] rows, otherwise not at all.
//! 4. The guide panel shows when the user opened it: to the right when the body is at least
//!    [`GUIDE_RIGHT_BODY`] columns (at least [`GUIDE_MIN_WIDTH`] wide; the file panel is left
//!    out when both would leave the document too little), under the document when the body has
//!    at least [`GUIDE_BOTTOM_BODY_HEIGHT`] rows (at least [`GUIDE_MIN_HEIGHT`] tall),
//!    otherwise not at all. When the threads panel is to the right too, the two share the right
//!    column, the guide on top.
//!
//! **Places.** Each place a panel can take is a panel of the layout ([`Slot`]): the threads
//! panel beside the document, under the guide, or under the document are three panels, of which
//! the plan makes one present. So every place keeps its own size, and the layout's snapshot holds
//! them all (with the minimized panels) for saving: the presentation state's `layout`. State
//! saved before (`schema_version` 1: shares per place, minimized flags) is read into the same
//! layout.
//!
//! **Window controls.** Every panel has the controls of [`crate::panel_controls`]: a minimized
//! panel collapses along its group's axis (to its title row when stacked, to a strip when side
//! by side); the review document fills each group it is in and is the panel each group keeps
//! expanded, so it minimizes only while an expanded panel shares its group. A maximized panel
//! is the only one the body lays out; the sizes stay as they were. Minimized panels are kept
//! with the presentation state; the maximized panel is not. Closing a panel is the review's
//! choice ([`Panels::close`]): the layout only asks.
//!
//! **The assistant.** While the app's review assistant is open on a review, it is a member of
//! the body too ([`Panels::set_assistant`]): its own column at the far right while the body is
//! at least [`ASSISTANT_RIGHT_BODY`] columns, else under the document while the body is at least
//! [`ASSISTANT_BOTTOM_BODY_HEIGHT`] rows, else not in the body (the app zooms it while it has the
//! keyboard). Beside it, the other panels are planned for the columns it leaves at its narrowest.
//! The body only reserves its place (a bare panel): the app paints the assistant there, and the
//! assistant keeps its own window state (minimized, maximized, focus), which the body mirrors.
//! Its size is the app's (handed back after a resize, [`Panels::take_assistant_size`]) unless it
//! is kept per review ([`AssistantMember::per_review`]), saved with the review's panels.

use crate::assistant::profile::DockLength;
use crate::panel_controls::{Command, Shape};
use bcode_code_review_models::{PANEL_SHARE_SCALE, ReviewPanelState};
use bmux_tui::geometry::Rect;
use bmux_tui_components::panel_group::PanelGroupAxis;
use bmux_tui_components::panel_layout::{
    Arrangement, CloseBehavior, Member, Node, PanelEvent, PanelLayout, PanelLayoutOptions,
    PanelRefusal, PanelSnapshot, PanelSpec, Size, column, panel, row,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// Narrowest body that gets pane chrome and side panels.
pub const MIN_BORDERED_WIDTH: u16 = 24;
/// Shortest body that gets pane chrome and side panels.
pub const MIN_BORDERED_HEIGHT: u16 = 5;
/// Body width from which the file panel shows unless the user hid it.
pub const FILES_AUTO_BODY: u16 = 100;
/// Narrowest body that shows the file panel at all.
pub const FILES_MIN_BODY: u16 = 60;
/// Narrowest file panel.
pub const FILES_MIN_WIDTH: u16 = 18;
/// Widest default file panel.
pub const FILES_DEFAULT_MAX: u16 = 44;
/// Columns the document keeps beside side panels.
pub const REVIEW_MIN_WIDTH: u16 = 40;
/// Body width from which the threads panel sits to the right.
pub const THREADS_RIGHT_BODY: u16 = 150;
/// Body height from which the threads panel can sit under the document.
pub const THREADS_BOTTOM_BODY_HEIGHT: u16 = 20;
/// Default threads panel width (right) or height (bottom).
const THREADS_DEFAULT_WIDTH: u16 = 44;
const THREADS_DEFAULT_HEIGHT: u16 = 10;
/// Smallest threads panel height under the document.
const THREADS_MIN_HEIGHT: u16 = 4;
/// Smallest bordered panel height.
const MIN_PANE_ROWS: u16 = 3;
/// Body width from which the guide panel sits to the right.
pub const GUIDE_RIGHT_BODY: u16 = 100;
/// Body height from which the guide panel can sit under the document.
pub const GUIDE_BOTTOM_BODY_HEIGHT: u16 = 16;
/// Narrowest guide panel beside the document.
pub const GUIDE_MIN_WIDTH: u16 = 36;
/// Shortest guide panel under the document.
pub const GUIDE_MIN_HEIGHT: u16 = 8;
/// Default guide panel width (right) or height (bottom).
const GUIDE_DEFAULT_WIDTH: u16 = 48;
const GUIDE_DEFAULT_HEIGHT: u16 = 10;
/// Share of the right column the guide takes over the threads panel, in percent.
const GUIDE_SIDE_PERCENT: u16 = 60;
/// Body width from which the assistant has its own column at the right.
pub const ASSISTANT_RIGHT_BODY: u16 = crate::assistant::panel::RIGHT_DOCK_WIDTH;
/// Body height from which the assistant can sit under the document.
pub const ASSISTANT_BOTTOM_BODY_HEIGHT: u16 = crate::assistant::panel::BOTTOM_DOCK_HEIGHT;
/// Narrowest assistant column.
pub const ASSISTANT_MIN_WIDTH: u16 = crate::assistant::panel::MIN_WIDTH;
/// Shortest assistant under the document.
pub const ASSISTANT_MIN_HEIGHT: u16 = crate::assistant::panel::MIN_HEIGHT;

/// A panel of the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PanelId {
    /// File tree.
    Files,
    /// Review document.
    Review,
    /// Threads list.
    Threads,
    /// The guide.
    Guide,
    /// The right column holding the guide over the threads panel.
    Side,
    /// The app's review assistant (its place only; the app paints it).
    Assistant,
}

/// Where a side panel (threads) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidePlacement {
    /// Not shown.
    Hidden,
    /// To the right of the document.
    Right,
    /// Under the document.
    Bottom,
}

/// Panels shown for one body size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelPlan {
    /// Whether panes have borders (and side panels can show).
    pub bordered: bool,
    /// Whether the file panel shows.
    pub files: bool,
    /// Where the threads panel shows.
    pub threads: SidePlacement,
    /// Where the guide panel shows.
    pub guide: SidePlacement,
    /// Where the assistant shows.
    pub assistant: SidePlacement,
}

/// The app's review assistant as the body lays it out: open on the review, with its window
/// state and the size it should take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantMember {
    /// Minimized: a strip at the right, or its title row under the document.
    pub minimized: bool,
    /// Maximized: the only panel the body lays out.
    pub maximized: bool,
    /// The app's width share for it beside the document, of the body width, when dragged.
    pub right_share: Option<u16>,
    /// The app's height share for it under the document, of the body height, when dragged.
    pub bottom_share: Option<u16>,
    /// Its configured width and height until dragged.
    pub width: DockLength,
    /// Its configured height until dragged.
    pub height: DockLength,
    /// Whether its size is kept with this review (else it is the app's).
    pub per_review: bool,
}

/// A size the assistant took in the body by resizing, for the app to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantSize {
    /// Its width beside the document, of the body width.
    Right(u16),
    /// Its height under the document, of the body height.
    Bottom(u16),
    /// Its size was reset to the configured default.
    Reset,
}

/// Layout id of the body's panel layout. Its panes are `review.panels.<slot>`, for example
/// `review.panels.Files`.
pub const LAYOUT_ID: &str = "review.panels";

/// A place a panel takes in the body's layout. The plan makes at most one place of each panel
/// present; each keeps its own size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Slot {
    /// The file panel, at the left.
    Files,
    /// The review document.
    Review,
    /// The guide beside the document (on top of the right column).
    GuideRight,
    /// The threads panel under the guide in the right column.
    ThreadsUnderGuide,
    /// The threads panel beside the document.
    ThreadsRight,
    /// The assistant's column at the far right.
    AssistantRight,
    /// The guide under the document.
    GuideBottom,
    /// The threads panel under the document.
    ThreadsBottom,
    /// The assistant under the document.
    AssistantBottom,
}

impl Slot {
    /// Every place.
    pub const ALL: [Self; 9] = [
        Self::Files,
        Self::Review,
        Self::GuideRight,
        Self::ThreadsUnderGuide,
        Self::ThreadsRight,
        Self::AssistantRight,
        Self::GuideBottom,
        Self::ThreadsBottom,
        Self::AssistantBottom,
    ];

    /// The panel in this place.
    #[must_use]
    pub const fn panel(self) -> PanelId {
        match self {
            Self::Files => PanelId::Files,
            Self::Review => PanelId::Review,
            Self::GuideRight | Self::GuideBottom => PanelId::Guide,
            Self::ThreadsUnderGuide | Self::ThreadsRight | Self::ThreadsBottom => PanelId::Threads,
            Self::AssistantRight | Self::AssistantBottom => PanelId::Assistant,
        }
    }

    /// The layout id of this place's pane.
    #[must_use]
    pub fn pane_id(self) -> String {
        format!("{LAYOUT_ID}.{self:?}")
    }

    /// What the place allows and needs: every panel but the document closes (which the review
    /// decides), and each keeps its smallest size. Places under the document are left out
    /// when there is no room, the threads before the guide.
    fn spec(self) -> PanelSpec {
        let spec = PanelSpec::new()
            .on_close(CloseBehavior::Request)
            .movable(false)
            .min(MIN_PANE_ROWS, MIN_PANE_ROWS);
        match self {
            Self::Files | Self::ThreadsRight => spec.min_width(FILES_MIN_WIDTH),
            Self::Review => spec.closable(false).min_width(REVIEW_MIN_WIDTH),
            Self::GuideRight => spec.min_width(GUIDE_MIN_WIDTH),
            Self::ThreadsUnderGuide => spec,
            Self::AssistantRight => spec.min_width(ASSISTANT_MIN_WIDTH),
            // Under the document, a panel is as wide as the document's column, which keeps the
            // document's width while the document is minimized.
            Self::GuideBottom => spec.min(REVIEW_MIN_WIDTH, GUIDE_MIN_HEIGHT).priority(2),
            Self::ThreadsBottom => spec.min(REVIEW_MIN_WIDTH, THREADS_MIN_HEIGHT).priority(1),
            Self::AssistantBottom => spec.min(REVIEW_MIN_WIDTH, ASSISTANT_MIN_HEIGHT),
        }
    }

    /// Whether the place is beside the document (its size is a width), else under it.
    const fn beside(self) -> bool {
        matches!(
            self,
            Self::Files | Self::GuideRight | Self::ThreadsRight | Self::AssistantRight
        )
    }
}

/// What a window command did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The panel was maximized (`true`) or restored (`false`).
    Maximized(bool),
    /// The panel was minimized (`true`) or restored (`false`).
    Minimized(bool),
    /// The panel closed (or, the assistant, was asked to).
    Closed,
    /// The panel's size changed (or was reset).
    Resized,
    /// Nothing was done.
    Refused(PanelRefusal),
}

/// What the layout did with pointer input, for the review to follow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutChanges {
    /// A panel the pointer focused.
    pub focused: Option<PanelId>,
    /// Panels closed.
    pub closed: Vec<PanelId>,
    /// Why a control did nothing.
    pub refusal: Option<PanelRefusal>,
    /// Whether the saved panel state changed.
    pub persist: bool,
    /// Whether anything changed.
    pub changed: bool,
}

/// Panel visibility, sizes and window state, and the BMUX layout they are laid out with.
#[derive(Debug)]
pub struct Panels {
    /// The body's layout.
    pub layout: RefCell<PanelLayout<Slot>>,
    /// The user's file panel choice; `None` follows the width.
    pub files_choice: Option<bool>,
    /// Whether the user opened the threads panel.
    pub threads_open: bool,
    /// Whether the user opened the guide panel.
    pub guide_open: bool,
    /// Sizes chosen by resizing, as shares of the body.
    shares: Shares,
    /// Cell sizes from state saved before sizes were proportional, until converted.
    legacy: Legacy,
    /// Whether the last [`Self::sync`] converted a saved cell size into a share.
    converted: bool,
    plan: Option<PanelPlan>,
    body: (u16, u16),
    /// Minimized panels.
    minimized: BTreeSet<PanelId>,
    /// The maximized panel.
    maximized: Option<PanelId>,
    /// Columns of a minimized strip.
    strip_width: Option<u16>,
    /// The app's assistant as the body lays it out.
    assistant: AssistantState,
}

/// The app's assistant as the body lays it out.
#[derive(Debug, Clone, Copy, Default)]
struct AssistantState {
    /// The assistant, while the app shows it on this review.
    member: Option<AssistantMember>,
    /// The size it took by resizing, for the app (its size is the app's).
    size: Option<AssistantSize>,
    /// Whether it has the keyboard (no other panel stays maximized meanwhile).
    focused: bool,
    /// The keyboard moved on to it (`tab`): the app gives it the keyboard.
    focus_requested: bool,
}

/// Sizes chosen by resizing, in parts of [`PANEL_SHARE_SCALE`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Shares {
    /// File panel width, of the body width.
    files: Option<u16>,
    /// Threads panel width beside the document, of the body width.
    threads_right: Option<u16>,
    /// Threads panel height under the document, of the body height.
    threads_bottom: Option<u16>,
    /// Guide panel width beside the document, of the body width.
    guide_right: Option<u16>,
    /// Guide panel height under the document, of the body height.
    guide_bottom: Option<u16>,
    /// The guide's outline height, of the rows it shares with the current section.
    guide_outline: Option<u16>,
    /// Assistant width beside the document, of the body width (kept per review).
    assistant_right: Option<u16>,
    /// Assistant height under the document, of the body height (kept per review).
    assistant_bottom: Option<u16>,
}

/// Cell sizes saved before sizes were proportional.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Legacy {
    files: Option<u16>,
    threads: Option<u16>,
}

impl Default for Panels {
    fn default() -> Self {
        let mut layout = PanelLayout::new(tree(&Shares::default(), None, (0, 0), true, false));
        for slot in Slot::ALL {
            layout = layout.with_spec(&slot, slot.spec());
        }
        layout.set_options(options(None));
        Self {
            layout: RefCell::new(layout),
            files_choice: None,
            threads_open: false,
            guide_open: false,
            shares: Shares::default(),
            legacy: Legacy::default(),
            converted: false,
            plan: None,
            body: (0, 0),
            minimized: BTreeSet::new(),
            maximized: None,
            strip_width: None,
            assistant: AssistantState::default(),
        }
    }
}

/// The layout's options: side by side, a divider covers the right pane's left border (the left
/// pane's right border holds its scrollbar); stacked, the upper pane's bottom border (the lower
/// pane's top border holds its title).
fn options(strip_width: Option<u16>) -> PanelLayoutOptions {
    let defaults = PanelLayoutOptions::default();
    PanelLayoutOptions {
        side_by_side_overlay: Some((0, 1)),
        strip_width: strip_width.unwrap_or(defaults.strip_width),
        ..defaults
    }
}

/// `cells` of `total` as a share (parts of [`PANEL_SHARE_SCALE`]), rounded to the nearest.
#[must_use]
pub fn share_of(cells: u16, total: u16) -> u16 {
    if total == 0 {
        return 0;
    }
    let cells = u32::from(cells.min(total));
    let total = u32::from(total);
    let share = (cells * u32::from(PANEL_SHARE_SCALE) + total / 2) / total;
    u16::try_from(share).unwrap_or(PANEL_SHARE_SCALE)
}

/// The cells `share` (parts of [`PANEL_SHARE_SCALE`]) of `total` is, rounded to the nearest.
#[must_use]
pub fn cells_of(share: u16, total: u16) -> u16 {
    let share = u32::from(share.min(PANEL_SHARE_SCALE));
    let scale = u32::from(PANEL_SHARE_SCALE);
    let cells = (share * u32::from(total) + scale / 2) / scale;
    u16::try_from(cells).unwrap_or(total)
}

/// `Some(true)` for a set flag, else `None` (left out of the saved state).
const fn flag(set: bool) -> Option<bool> {
    if set { Some(true) } else { None }
}

/// A share as a layout size, or `default` cells without one. Laid out (`total` is the cells
/// it is a share of), it is the cells the share is, rounded to the nearest; saved, the share.
fn sized(share: Option<u16>, default: u16, total: Option<u16>) -> Size {
    match (share, total) {
        (Some(share), Some(total)) => Size::cells(cells_of(share, total)),
        (Some(share), None) => Size::share(share),
        (None, _) => Size::cells(default),
    }
}

/// The body's tree: every place, sized by `shares` (else its default for a body `width` x
/// `height`), with the assistant at `assistant` (its length beside or under the document).
///
/// ```text
/// row: Files | column: Review, GuideBottom, ThreadsBottom, AssistantBottom
///            | column: GuideRight, ThreadsUnderGuide | ThreadsRight | AssistantRight
/// ```
///
/// Laid out (`laid_out`), shares are the cells they are of the body; else (to save) shares.
fn tree(
    shares: &Shares,
    assistant: Option<(Size, Size)>,
    (width, height): (u16, u16),
    laid_out: bool,
    under: bool,
) -> Member<Slot> {
    let files_default = (width / 4).clamp(FILES_MIN_WIDTH, FILES_DEFAULT_MAX);
    let across = laid_out.then_some(width);
    let down = laid_out.then_some(height);
    let sized_across = |share, default| sized(share, default, across);
    let sized_down = |share, default| sized(share, default, down);
    // The document keeps one panel of its column expanded while panels sit under it; alone
    // there, it minimizes in the body's row like the panels beside it.
    let document_column = |members: [Member<Slot>; 4]| {
        let group = column(members);
        if under {
            group.keep_one_expanded()
        } else {
            group
        }
    };
    let (assistant_right, assistant_bottom) = assistant.unwrap_or((
        Size::cells(ASSISTANT_MIN_WIDTH),
        Size::cells(ASSISTANT_MIN_HEIGHT),
    ));
    row([
        panel(Slot::Files).size(sized_across(shares.files, files_default)),
        document_column([
            panel(Slot::Review).fill(),
            panel(Slot::GuideBottom).size(sized_down(shares.guide_bottom, GUIDE_DEFAULT_HEIGHT)),
            panel(Slot::ThreadsBottom)
                .size(sized_down(shares.threads_bottom, THREADS_DEFAULT_HEIGHT)),
            panel(Slot::AssistantBottom).size(assistant_bottom),
        ])
        .fill(),
        column([
            panel(Slot::GuideRight).size(Size::percent(GUIDE_SIDE_PERCENT)),
            panel(Slot::ThreadsUnderGuide).fill(),
        ])
        .size(sized_across(shares.guide_right, GUIDE_DEFAULT_WIDTH)),
        panel(Slot::ThreadsRight).size(sized_across(shares.threads_right, THREADS_DEFAULT_WIDTH)),
        panel(Slot::AssistantRight).size(assistant_right),
    ])
    .keep_one_expanded()
}

/// The divider before `slot`'s member in the group it sits in beside the document (the body's
/// row) or under it (the document's column), in `arrangement`.
fn edge_before(arrangement: &Arrangement<Slot>, slot: Slot) -> Option<usize> {
    let placed = arrangement.panel(&slot)?;
    let depth = usize::from(!slot.beside());
    let group_path = placed.path.get(..depth)?;
    let member = *placed.path.get(depth)?;
    let group = arrangement
        .groups
        .iter()
        .position(|group| group.path.as_slice() == group_path)?;
    let position = arrangement.groups[group]
        .members
        .iter()
        .position(|placed| placed.index == member)?;
    let before = position.checked_sub(1)?;
    arrangement
        .dividers
        .iter()
        .position(|divider| divider.group == group && divider.before == before)
}

/// The size of every member under `node`, named by the places under it.
fn sizes_of(node: &Node<Slot>) -> BTreeMap<Vec<Slot>, Size> {
    fn places(node: &Node<Slot>) -> Vec<Slot> {
        match node {
            Node::Panel(slot) => vec![*slot],
            Node::Stack(stack) => stack.tabs().to_vec(),
            Node::Group(group) => group
                .members()
                .iter()
                .flat_map(|member| places(member.node()))
                .collect(),
        }
    }
    let mut sizes = BTreeMap::new();
    if let Node::Group(group) = node {
        for member in group.members() {
            sizes.insert(places(member.node()), member.requested());
            sizes.extend(sizes_of(member.node()));
        }
    }
    sizes
}

impl Panels {
    /// Panels restored from presentation state: its `layout` snapshot, or (state saved before
    /// it) its shares per place and minimized flags.
    #[must_use]
    pub fn restore(state: &ReviewPanelState) -> Self {
        let mut panels = Self {
            files_choice: state.file_panel_visible,
            threads_open: state.threads_panel_visible.unwrap_or(false),
            guide_open: state.guide_panel_visible.unwrap_or(false),
            ..Self::default()
        };
        panels.shares.guide_outline = state.guide_outline_share;
        let snapshot = state
            .layout
            .as_ref()
            .and_then(|value| serde_json::from_value::<PanelSnapshot<Slot>>(value.clone()).ok());
        if let Some(snapshot) = snapshot {
            let sizes = sizes_of(&snapshot.root);
            let share = |places: &[Slot]| match sizes.get(places) {
                Some(Size::Share(parts)) => Some(*parts),
                _ => None,
            };
            panels.shares = Shares {
                files: share(&[Slot::Files]),
                threads_right: share(&[Slot::ThreadsRight]),
                threads_bottom: share(&[Slot::ThreadsBottom]),
                guide_right: share(&[Slot::GuideRight, Slot::ThreadsUnderGuide]),
                guide_bottom: share(&[Slot::GuideBottom]),
                guide_outline: state.guide_outline_share,
                assistant_right: share(&[Slot::AssistantRight]),
                assistant_bottom: share(&[Slot::AssistantBottom]),
            };
            panels.minimized = snapshot.minimized.iter().map(|slot| slot.panel()).collect();
        } else {
            // Schema 1: shares per place and minimized flags.
            panels.shares = Shares {
                files: state.file_panel_share,
                threads_right: state.threads_right_share,
                threads_bottom: state.threads_bottom_share,
                guide_right: state.guide_right_share,
                guide_bottom: state.guide_bottom_share,
                guide_outline: state.guide_outline_share,
                assistant_right: state.assistant_right_share,
                assistant_bottom: state.assistant_bottom_share,
            };
            panels.minimized = [
                (PanelId::Files, state.file_panel_minimized),
                (PanelId::Review, state.review_panel_minimized),
                (PanelId::Threads, state.threads_panel_minimized),
                (PanelId::Guide, state.guide_panel_minimized),
            ]
            .into_iter()
            .filter_map(|(id, minimized)| minimized.unwrap_or(false).then_some(id))
            .collect();
        }
        let shares = panels.shares;
        panels.legacy = Legacy {
            files: state.file_panel_width.filter(|_| shares.files.is_none()),
            threads: state
                .threads_panel_size
                .filter(|_| shares.threads_right.is_none() && shares.threads_bottom.is_none()),
        };
        panels
    }

    /// Presentation state of the panels: the layout's snapshot with every place at its share
    /// (or default size) and the minimized panels.
    #[must_use]
    pub fn state(&self) -> ReviewPanelState {
        let minimized = Slot::ALL
            .into_iter()
            .filter(|slot| {
                self.minimized.contains(&slot.panel()) && slot.panel() != PanelId::Assistant
            })
            .collect();
        let assistant = (
            sized(self.shares.assistant_right, ASSISTANT_MIN_WIDTH, None),
            sized(self.shares.assistant_bottom, ASSISTANT_MIN_HEIGHT, None),
        );
        let snapshot = PanelSnapshot {
            root: tree(&self.shares, Some(assistant), self.body, false, false)
                .node()
                .clone(),
            minimized,
            closed: Vec::new(),
            maximized: None,
            focus: None,
        };
        // Nothing sized or minimized: nothing to keep.
        let sized = Shares {
            guide_outline: None,
            ..self.shares
        } != Shares::default();
        let layout = (sized || !snapshot.minimized.is_empty())
            .then(|| serde_json::to_value(snapshot).ok())
            .flatten();
        ReviewPanelState {
            file_panel_visible: self.files_choice,
            file_panel_width: self.legacy.files,
            threads_panel_visible: flag(self.threads_open),
            threads_panel_size: self.legacy.threads,
            guide_panel_visible: flag(self.guide_open),
            guide_outline_share: self.shares.guide_outline,
            layout,
            ..ReviewPanelState::default()
        }
    }

    /// The share kept for panel `id` beside (`right`) or under the document, if the user sized
    /// it.
    #[must_use]
    pub const fn share(&self, id: PanelId, right: bool) -> Option<u16> {
        match (id, right) {
            (PanelId::Files, _) => self.shares.files,
            (PanelId::Threads, true) => self.shares.threads_right,
            (PanelId::Threads, false) => self.shares.threads_bottom,
            (PanelId::Guide | PanelId::Side, true) => self.shares.guide_right,
            (PanelId::Guide | PanelId::Side, false) => self.shares.guide_bottom,
            (PanelId::Assistant, true) => self.shares.assistant_right,
            (PanelId::Assistant, false) => self.shares.assistant_bottom,
            (PanelId::Review, _) => None,
        }
    }

    /// Lay the assistant out as `member` from the next layout on (`None`: it is not shown on
    /// this review). Its minimized and maximized state follows the assistant's.
    pub fn set_assistant(&mut self, member: Option<AssistantMember>) {
        if self.assistant.member == member {
            return;
        }
        // The size a drag hands back to the app comes back while the drag goes on: the layout
        // already has it, and laying it out again would end the drag.
        let size_only = |a: AssistantMember, b: AssistantMember| {
            AssistantMember {
                right_share: None,
                bottom_share: None,
                ..a
            } == AssistantMember {
                right_share: None,
                bottom_share: None,
                ..b
            }
        };
        if let (Some(old), Some(new)) = (self.assistant.member, member)
            && size_only(old, new)
            && self.dragging()
        {
            self.assistant.member = member;
            return;
        }
        self.assistant.member = member;
        if member.is_some_and(|member| member.minimized) {
            self.minimized.insert(PanelId::Assistant);
        } else {
            self.minimized.remove(&PanelId::Assistant);
        }
        let maximized = member.is_some_and(|member| member.maximized);
        if maximized {
            self.maximized = Some(PanelId::Assistant);
        } else if self.maximized == Some(PanelId::Assistant) {
            self.maximized = None;
        }
        self.plan = None;
    }

    /// Whether a panel or a divider of the body is being dragged.
    #[must_use]
    pub fn dragging(&self) -> bool {
        let layout = self.layout.borrow();
        layout.dragging().is_some() || layout.divider_dragging().is_some()
    }

    /// Whether the assistant has the keyboard, as the app last said.
    #[must_use]
    pub const fn assistant_focused(&self) -> bool {
        self.assistant.focused
    }

    /// Note whether the assistant has the keyboard (only while it is laid out).
    pub const fn set_assistant_focused(&mut self, focused: bool) {
        self.assistant.focused = focused && self.assistant.member.is_some();
    }

    /// Ask the app to give the assistant the keyboard.
    pub const fn request_assistant_focus(&mut self) {
        self.assistant.focus_requested = true;
    }

    /// Whether the keyboard was asked to move to the assistant since the last call.
    pub const fn take_assistant_focus(&mut self) -> bool {
        std::mem::replace(&mut self.assistant.focus_requested, false)
    }

    /// The assistant as laid out, while the app shows it on this review.
    #[must_use]
    pub const fn assistant(&self) -> Option<AssistantMember> {
        self.assistant.member
    }

    /// The size the assistant took by resizing since the last call, for the app to keep (its
    /// size is the app's). Reading clears it.
    pub const fn take_assistant_size(&mut self) -> Option<AssistantSize> {
        self.assistant.size.take()
    }

    /// The guide's outline height as dragged, of the rows it shares with the current section
    /// (parts of [`PANEL_SHARE_SCALE`]).
    #[must_use]
    pub const fn guide_outline_share(&self) -> Option<u16> {
        self.shares.guide_outline
    }

    /// Keep the guide's outline height as dragged. Returns whether it changed.
    pub fn set_guide_outline_share(&mut self, share: u16) -> bool {
        let share = Some(share.min(PANEL_SHARE_SCALE));
        let changed = self.shares.guide_outline != share;
        self.shares.guide_outline = share;
        changed
    }

    /// Whether the last layout converted sizes saved in cells into shares (the state to save
    /// changed). Reading clears it.
    pub const fn take_converted(&mut self) -> bool {
        std::mem::replace(&mut self.converted, false)
    }

    /// Panels for a body of `width` x `height` cells.
    #[must_use]
    pub const fn plan(&self, width: u16, height: u16) -> PanelPlan {
        self.plan_for(width, height, self.guide_open)
    }

    /// Panels for a body of `width` x `height` cells, with the guide panel open or not.
    const fn plan_for(&self, width: u16, height: u16, guide_open: bool) -> PanelPlan {
        let bordered = width >= MIN_BORDERED_WIDTH && height >= MIN_BORDERED_HEIGHT;
        let assistant = if !bordered || self.assistant.member.is_none() {
            SidePlacement::Hidden
        } else if width >= ASSISTANT_RIGHT_BODY {
            SidePlacement::Right
        } else if height >= ASSISTANT_BOTTOM_BODY_HEIGHT {
            SidePlacement::Bottom
        } else {
            SidePlacement::Hidden
        };
        // The other panels are planned for what the assistant leaves at its narrowest.
        let (width, height) = match assistant {
            SidePlacement::Right => (width - ASSISTANT_MIN_WIDTH, height),
            SidePlacement::Bottom => (width, height - ASSISTANT_MIN_HEIGHT),
            SidePlacement::Hidden => (width, height),
        };
        let threads = if !bordered || !self.threads_open {
            SidePlacement::Hidden
        } else if width >= THREADS_RIGHT_BODY {
            SidePlacement::Right
        } else if height >= THREADS_BOTTOM_BODY_HEIGHT {
            SidePlacement::Bottom
        } else {
            SidePlacement::Hidden
        };
        let guide = if !bordered || !guide_open {
            SidePlacement::Hidden
        } else if width >= GUIDE_RIGHT_BODY {
            SidePlacement::Right
        } else if height >= GUIDE_BOTTOM_BODY_HEIGHT {
            SidePlacement::Bottom
        } else {
            SidePlacement::Hidden
        };
        let mut files = bordered
            && width >= FILES_MIN_BODY
            && match self.files_choice {
                Some(open) => open,
                None => width >= FILES_AUTO_BODY,
            };
        // Beside the guide, the file panel is left out when both at their narrowest would leave
        // the document too little.
        if files
            && matches!(guide, SidePlacement::Right)
            && width.saturating_sub(REVIEW_MIN_WIDTH) < FILES_MIN_WIDTH + GUIDE_MIN_WIDTH
        {
            files = false;
        }
        PanelPlan {
            bordered,
            files,
            threads,
            guide,
            assistant,
        }
    }

    /// The plan of the last [`Self::sync`].
    #[must_use]
    pub const fn current(&self) -> Option<PanelPlan> {
        self.plan
    }

    /// The place panel `id` takes under `plan`, if any.
    #[must_use]
    pub const fn slot_in(plan: PanelPlan, id: PanelId) -> Option<Slot> {
        if !plan.bordered {
            return None;
        }
        let guide_right = matches!(plan.guide, SidePlacement::Right);
        match id {
            PanelId::Files if plan.files => Some(Slot::Files),
            PanelId::Files => None,
            PanelId::Review => Some(Slot::Review),
            PanelId::Guide | PanelId::Side => match plan.guide {
                SidePlacement::Right => Some(Slot::GuideRight),
                SidePlacement::Bottom if matches!(id, PanelId::Guide) => Some(Slot::GuideBottom),
                SidePlacement::Bottom | SidePlacement::Hidden => None,
            },
            PanelId::Threads => match plan.threads {
                SidePlacement::Right if guide_right => Some(Slot::ThreadsUnderGuide),
                SidePlacement::Right => Some(Slot::ThreadsRight),
                SidePlacement::Bottom => Some(Slot::ThreadsBottom),
                SidePlacement::Hidden => None,
            },
            PanelId::Assistant => match plan.assistant {
                SidePlacement::Right => Some(Slot::AssistantRight),
                SidePlacement::Bottom => Some(Slot::AssistantBottom),
                SidePlacement::Hidden => None,
            },
        }
    }

    /// The place panel `id` takes in the body as last laid out.
    #[must_use]
    pub fn slot(&self, id: PanelId) -> Option<Slot> {
        self.plan.and_then(|plan| Self::slot_in(plan, id))
    }

    /// Convert cell sizes saved before sizes were proportional into shares of this body, as
    /// clamped to the panels' limits here.
    fn convert_legacy(&mut self, plan: PanelPlan, width: u16, height: u16) {
        let side_max = width.saturating_sub(REVIEW_MIN_WIDTH).max(FILES_MIN_WIDTH);
        if plan.files
            && let Some(cells) = self.legacy.files.take()
        {
            let cells = cells.clamp(FILES_MIN_WIDTH, side_max);
            self.shares.files = Some(share_of(cells, width));
            self.converted = true;
        }
        let bottom_max = height.saturating_sub(MIN_PANE_ROWS).max(THREADS_MIN_HEIGHT);
        let threads = match plan.threads {
            SidePlacement::Right => Some((
                &mut self.shares.threads_right,
                width,
                (FILES_MIN_WIDTH, side_max),
            )),
            SidePlacement::Bottom => Some((
                &mut self.shares.threads_bottom,
                height,
                (THREADS_MIN_HEIGHT, bottom_max),
            )),
            SidePlacement::Hidden => None,
        };
        if let Some((share, total, (min, max))) = threads
            && let Some(cells) = self.legacy.threads.take()
        {
            *share = Some(share_of(cells.clamp(min, max), total));
            self.converted = true;
        }
    }

    /// Lay the body out for a `width` x `height` body: the places the plan shows, at their
    /// shares (or default sizes), with the window state.
    pub fn sync(&mut self, width: u16, height: u16) -> PanelPlan {
        let plan = self.plan(width, height);
        if self.plan == Some(plan) && self.body == (width, height) {
            return plan;
        }
        self.convert_legacy(plan, width, height);
        self.plan = Some(plan);
        self.body = (width, height);
        self.rebuild();
        plan
    }

    /// Put the tree, presence and window state in the layout for the current plan and body.
    fn rebuild(&mut self) {
        let Some(plan) = self.plan else {
            return;
        };
        let (width, height) = self.body;
        let assistant = self.assistant.member.map(|_| {
            (
                Size::cells(self.assistant_length(width, true)),
                Size::cells(self.assistant_length(height, false)),
            )
        });
        let shown: BTreeSet<Slot> = [
            PanelId::Files,
            PanelId::Review,
            PanelId::Guide,
            PanelId::Threads,
            PanelId::Assistant,
        ]
        .into_iter()
        .filter_map(|id| Self::slot_in(plan, id))
        .collect();
        let maximized = self
            .maximized
            .and_then(|id| Self::slot_in(plan, id))
            .filter(|slot| shown.contains(slot));
        if self.maximized.is_some() && maximized.is_none() {
            self.maximized = None;
        }
        let under = [
            Slot::GuideBottom,
            Slot::ThreadsBottom,
            Slot::AssistantBottom,
        ]
        .iter()
        .any(|slot| shown.contains(slot));
        let mut layout = self.layout.borrow_mut();
        let focus = layout.snapshot().focus;
        layout.restore(PanelSnapshot {
            root: tree(&self.shares, assistant, self.body, true, under)
                .node()
                .clone(),
            minimized: Slot::ALL
                .into_iter()
                .filter(|slot| self.minimized.contains(&slot.panel()))
                .collect(),
            closed: Vec::new(),
            maximized,
            focus,
        });
        for slot in Slot::ALL {
            layout.set_present(&slot, shown.contains(&slot));
        }
        layout.set_options(options(self.strip_width));
        layout.arrange_in(Rect::new(0, 0, width, height));
        let _ = layout.drain_events();
    }

    /// The assistant's preferred length along a body of `length` cells, beside the document
    /// (`right`) or under it: the size kept with this review when its size is per review, else
    /// (or before one was) the app's, else the configured one.
    fn assistant_length(&self, length: u16, right: bool) -> u16 {
        let Some(member) = self.assistant.member else {
            return 0;
        };
        let (own, app, configured) = if right {
            (
                self.shares.assistant_right,
                member.right_share,
                member.width,
            )
        } else {
            (
                self.shares.assistant_bottom,
                member.bottom_share,
                member.height,
            )
        };
        own.filter(|_| member.per_review).or(app).map_or_else(
            || configured.cells_of(length),
            |share| cells_of(share, length),
        )
    }

    /// Record the sizes the body's panels have now (after a divider drag or a size key), as
    /// shares of the body. Returns whether a persisted size changed. Minimized panels keep
    /// their sizes, and nothing is recorded while the document is minimized or a panel is
    /// maximized (other panels hold its cells meanwhile).
    pub fn note_resize(&mut self) -> bool {
        let before = self.shares;
        let (width, height) = self.body;
        let Some(arrangement) = self.layout.borrow().arrangement() else {
            return false;
        };
        if arrangement.maximized.is_some() || self.minimized.contains(&PanelId::Review) {
            return false;
        }
        for placed in &arrangement.panels {
            if placed.shape.minimized() {
                continue;
            }
            let share = if placed.key.beside() {
                share_of(placed.rect.width, width)
            } else {
                share_of(placed.rect.height, height)
            };
            match placed.key {
                Slot::Files => self.shares.files = Some(share),
                Slot::ThreadsRight => self.shares.threads_right = Some(share),
                Slot::GuideRight => self.shares.guide_right = Some(share),
                Slot::GuideBottom => self.shares.guide_bottom = Some(share),
                Slot::ThreadsBottom => self.shares.threads_bottom = Some(share),
                Slot::AssistantRight => self.note_assistant(AssistantSize::Right(share)),
                Slot::AssistantBottom => self.note_assistant(AssistantSize::Bottom(share)),
                Slot::Review | Slot::ThreadsUnderGuide => {}
            }
        }
        before != self.shares
    }

    /// Keep a size the assistant took: with this review when its size is per review (then the
    /// review's state changes), else for the app, when it differs from the app's.
    fn note_assistant(&mut self, size: AssistantSize) {
        let Some(member) = self.assistant.member else {
            return;
        };
        let length = |share| match size {
            AssistantSize::Right(_) => cells_of(share, self.body.0),
            AssistantSize::Bottom(_) | AssistantSize::Reset => cells_of(share, self.body.1),
        };
        // Unchanged from what the body gave it: nothing was resized.
        let given = match size {
            AssistantSize::Right(share) => {
                self.assistant_length(self.body.0, true) == length(share)
            }
            AssistantSize::Bottom(share) => {
                self.assistant_length(self.body.1, false) == length(share)
            }
            AssistantSize::Reset => true,
        };
        if given {
            return;
        }
        match (size, member.per_review) {
            (AssistantSize::Right(share), true) => self.shares.assistant_right = Some(share),
            (AssistantSize::Bottom(share), true) => self.shares.assistant_bottom = Some(share),
            (AssistantSize::Right(share), false) if member.right_share != Some(share) => {
                self.assistant.size = Some(size);
            }
            (AssistantSize::Bottom(share), false) if member.bottom_share != Some(share) => {
                self.assistant.size = Some(size);
            }
            _ => {}
        }
    }

    /// Follow what the layout did with pointer input: the controls' minimize, maximize and
    /// close (closing is the review's), divider drags, and the panel a press focused.
    pub fn take_changes(&mut self) -> LayoutChanges {
        let (events, refusal) = {
            let mut layout = self.layout.borrow_mut();
            (layout.drain_events(), layout.take_refusal())
        };
        let mut changes = LayoutChanges {
            refusal,
            changed: refusal.is_some() || !events.is_empty(),
            ..LayoutChanges::default()
        };
        let mut relayout = false;
        for event in events {
            match event {
                PanelEvent::Focused(Some(slot)) => changes.focused = Some(slot.panel()),
                PanelEvent::Minimized(slot, minimized) => {
                    let id = slot.panel();
                    if minimized {
                        self.minimized.insert(id);
                    } else {
                        self.minimized.remove(&id);
                    }
                    changes.persist = true;
                }
                PanelEvent::Maximized(slot) => {
                    self.maximized = slot.map(Slot::panel);
                }
                PanelEvent::CloseRequested(slot) => {
                    let id = slot.panel();
                    if self.close(id) {
                        changes.closed.push(id);
                        changes.persist = true;
                        relayout = true;
                    }
                }
                PanelEvent::Resized => changes.persist |= self.note_resize(),
                _ => {}
            }
        }
        if relayout {
            self.relayout();
        }
        changes
    }

    /// Show panel `id` focused (its border and title), as the review's focus is.
    pub fn focus(&mut self, id: PanelId) {
        let Some(slot) = self.slot(id) else {
            return;
        };
        let mut layout = self.layout.borrow_mut();
        if layout.snapshot().focus != Some(slot) {
            let _ = layout.focus(&slot);
            let _ = layout.drain_events();
        }
    }

    /// Toggle the file panel at the current body width; returns whether it is now shown.
    pub fn toggle_files(&mut self) -> bool {
        let (width, height) = self.body;
        let shown = self.plan(width, height).files;
        self.files_choice = Some(!shown);
        self.opened_or_closed(PanelId::Files);
        self.plan(width, height).files
    }

    /// Show the file panel (when the body is wide enough for it at all).
    pub fn show_files(&mut self) {
        self.files_choice = Some(true);
        self.opened_or_closed(PanelId::Files);
    }

    /// Toggle the threads panel; returns whether the user wants it open.
    pub fn toggle_threads(&mut self) -> bool {
        self.threads_open = !self.threads_open;
        self.opened_or_closed(PanelId::Threads);
        self.threads_open
    }

    /// Toggle the guide panel; returns whether the user wants it open.
    pub fn toggle_guide(&mut self) -> bool {
        self.guide_open = !self.guide_open;
        self.opened_or_closed(PanelId::Guide);
        self.guide_open
    }

    /// Whether the guide panel has room in the body as last laid out (beside or under the
    /// document), opened or not.
    #[must_use]
    pub const fn guide_fits(&self) -> bool {
        let (width, height) = self.body;
        !matches!(
            self.plan_for(width, height, true).guide,
            SidePlacement::Hidden
        )
    }

    /// Open the guide panel (restored, when it was minimized).
    pub fn show_guide(&mut self) {
        self.guide_open = true;
        self.opened_or_closed(PanelId::Guide);
    }

    /// A panel was opened (it shows at its size, not minimized) or closed (it is no longer
    /// maximized, and opens at its size next time).
    fn opened_or_closed(&mut self, id: PanelId) {
        self.minimized.remove(&id);
        if self.maximized == Some(id) {
            self.maximized = None;
        }
        self.plan = None;
    }

    /// Lay the body out again at its size now (the window state changed).
    fn relayout(&mut self) {
        self.plan = None;
        let (width, height) = self.body;
        self.sync(width, height);
    }

    /// Close panel `id`; returns whether it closed. The review document never closes.
    pub fn close(&mut self, id: PanelId) -> bool {
        match id {
            PanelId::Files => self.files_choice = Some(false),
            PanelId::Threads => self.threads_open = false,
            PanelId::Guide => self.guide_open = false,
            // The assistant closes itself (it is the app's).
            PanelId::Review | PanelId::Side | PanelId::Assistant => return false,
        }
        self.opened_or_closed(id);
        true
    }

    /// Set the width of a minimized strip.
    pub fn set_strip_width(&mut self, cells: u16) {
        if self.strip_width != Some(cells) {
            self.strip_width = Some(cells);
            self.layout.borrow_mut().set_options(options(Some(cells)));
        }
    }

    /// Whether panel `id` shows in the body as last laid out (nothing until the next layout
    /// once a panel opened or closed).
    #[must_use]
    pub fn shown(&self, id: PanelId) -> bool {
        let Some(slot) = self.slot(id) else {
            return false;
        };
        let layout = self.layout.borrow();
        match id {
            PanelId::Side => self.slot(PanelId::Threads) == Some(Slot::ThreadsUnderGuide),
            _ => layout.is_shown(&slot),
        }
    }

    /// The maximized panel, while it shows: the only panel the body lays out.
    #[must_use]
    pub fn maximized(&self) -> Option<PanelId> {
        self.maximized.filter(|id| self.shown(*id))
    }

    /// How panel `id` is shown in the body as last laid out.
    #[must_use]
    pub fn shape(&self, id: PanelId) -> Shape {
        let Some(slot) = self.slot(id) else {
            return Shape::Normal;
        };
        self.layout
            .borrow()
            .arrangement()
            .and_then(|arrangement: Arrangement<Slot>| arrangement.panel(&slot).map(|p| p.shape))
            .unwrap_or(Shape::Normal)
    }

    /// Restore a maximized panel; returns whether one was.
    pub fn restore_maximized(&mut self) -> bool {
        let restored = self.maximized.take().is_some();
        if restored {
            self.relayout();
        }
        restored
    }

    /// Run window command `command` on panel `id` (`count` times for a grow or shrink).
    /// Returns what it did, and whether a persisted part of the state changed.
    pub fn command(
        &mut self,
        id: PanelId,
        command: Command,
        count: Option<u32>,
    ) -> (CommandOutcome, bool) {
        let refused = |refusal| (CommandOutcome::Refused(refusal), false);
        // Until the next layout after a panel opened or closed, no panel shows.
        if self.plan.is_none() {
            match command {
                Command::Maximize | Command::Minimize => return refused(PanelRefusal::Hidden),
                Command::Grow | Command::Shrink => return refused(PanelRefusal::NotResizable),
                Command::Close | Command::ResetSize => {}
            }
        }
        match command {
            Command::Maximize => {
                if self.maximized == Some(id) {
                    self.restore_maximized();
                    return (CommandOutcome::Maximized(false), false);
                }
                if !self.shown(id) {
                    return refused(PanelRefusal::Hidden);
                }
                self.maximized = Some(id);
                self.relayout();
                (CommandOutcome::Maximized(true), false)
            }
            Command::Minimize => {
                let Some(slot) = self.slot(id).filter(|_| self.shown(id)) else {
                    return refused(PanelRefusal::Hidden);
                };
                let minimize = !self.minimized.contains(&id);
                // The layout checks a group keeps one panel expanded.
                let result = self.layout.borrow_mut().set_minimized(&slot, minimize);
                let _ = self.layout.borrow_mut().drain_events();
                if let Err(refusal) = result {
                    return refused(refusal);
                }
                if minimize {
                    self.minimized.insert(id);
                } else {
                    self.minimized.remove(&id);
                }
                if self.maximized == Some(id) {
                    self.maximized = None;
                }
                self.relayout();
                (CommandOutcome::Minimized(minimize), true)
            }
            Command::Close => {
                if id == PanelId::Review {
                    return refused(PanelRefusal::NotClosable);
                }
                let closed = self.close(id);
                (CommandOutcome::Closed, closed)
            }
            Command::Grow | Command::Shrink => {
                let delta = command.delta(count, crate::panel_controls::RESIZE_STEP);
                if self.resize(id, delta) {
                    (CommandOutcome::Resized, true)
                } else {
                    refused(PanelRefusal::NotResizable)
                }
            }
            Command::ResetSize => {
                let persist = self.reset_size(id);
                (CommandOutcome::Resized, persist)
            }
        }
    }

    /// Grow (positive) or shrink panel `id` by `delta` cells, moving its edge (beside the
    /// document, along the width; under it, along the height), within the same limits as
    /// dragging it. Returns whether a size changed. Minimized and maximized panels keep their
    /// size.
    pub fn resize(&mut self, id: PanelId, delta: i32) -> bool {
        let Some(slot) = self.slot(id).filter(|_| self.shown(id)) else {
            return false;
        };
        if self.maximized().is_some() || self.minimized.contains(&id) {
            return false;
        }
        let resized = {
            let mut layout = self.layout.borrow_mut();
            let resized = match slot {
                // Its edge toward the document, after it.
                Slot::Files => layout
                    .resize(&slot, Some(PanelGroupAxis::Horizontal), delta)
                    .is_ok(),
                Slot::Review => layout.resize(&slot, None, delta).is_ok(),
                // The other panels come after the document: their edge before them.
                slot => layout
                    .arrangement()
                    .and_then(|arrangement| edge_before(&arrangement, slot))
                    .is_some_and(|divider| layout.resize_divider(divider, -delta).is_ok()),
            };
            let _ = layout.drain_events();
            resized
        };
        resized && self.note_resize()
    }

    /// Grow (positive) or shrink the file panel by `delta` columns, within the same limits as
    /// dragging its divider. Returns whether its size changed.
    pub fn resize_files(&mut self, delta: i32) -> bool {
        self.resize(PanelId::Files, delta)
    }

    /// Forget the sizes chosen for panel `id` by resizing (for the document, every panel's),
    /// so it takes its default size again. Returns whether a saved size changed.
    pub fn reset_size(&mut self, id: PanelId) -> bool {
        let before = (self.shares, self.legacy);
        let files = |panels: &mut Self| {
            panels.shares.files = None;
            panels.legacy.files = None;
        };
        let threads = |panels: &mut Self| {
            panels.shares.threads_right = None;
            panels.shares.threads_bottom = None;
            panels.legacy.threads = None;
        };
        let guide = |panels: &mut Self| {
            panels.shares.guide_right = None;
            panels.shares.guide_bottom = None;
        };
        let panels_column = |panels: &mut Self| panels.shares.guide_right = None;
        match id {
            PanelId::Files => files(self),
            // Sharing the right column with the guide, its width is the column's.
            PanelId::Threads if self.slot(PanelId::Threads) == Some(Slot::ThreadsUnderGuide) => {
                threads(self);
                panels_column(self);
            }
            PanelId::Threads => threads(self),
            PanelId::Guide => guide(self),
            PanelId::Side => {
                threads(self);
                guide(self);
            }
            PanelId::Review => {
                files(self);
                threads(self);
                guide(self);
            }
            PanelId::Assistant => {
                self.shares.assistant_right = None;
                self.shares.assistant_bottom = None;
                if !self
                    .assistant
                    .member
                    .is_some_and(|member| member.per_review)
                {
                    self.assistant.size = Some(AssistantSize::Reset);
                }
            }
        }
        self.plan = None;
        before != (self.shares, self.legacy)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_panel_follows_width_until_the_user_chooses() {
        let mut panels = Panels::default();
        assert!(panels.plan(FILES_AUTO_BODY, 30).files);
        assert!(!panels.plan(FILES_AUTO_BODY - 1, 30).files);
        panels.sync(FILES_AUTO_BODY - 1, 30);
        assert!(panels.toggle_files());
        assert!(panels.plan(FILES_MIN_BODY, 30).files);
        // Below the minimum body width it never shows, whatever the choice.
        assert!(!panels.plan(FILES_MIN_BODY - 1, 30).files);
        panels.sync(200, 30);
        assert!(!panels.toggle_files());
        assert!(!panels.plan(200, 30).files);
        // Tiny bodies drop all chrome.
        let plan = Panels::default().plan(MIN_BORDERED_WIDTH - 1, 30);
        assert!(!plan.bordered && !plan.files);
        let plan = Panels::default().plan(200, MIN_BORDERED_HEIGHT - 1);
        assert!(!plan.bordered && !plan.files);
    }

    #[test]
    fn threads_panel_moves_below_the_document_when_narrow() {
        let mut panels = Panels::default();
        assert_eq!(panels.plan(200, 40).threads, SidePlacement::Hidden);
        panels.toggle_threads();
        assert_eq!(panels.plan(200, 40).threads, SidePlacement::Right);
        assert_eq!(panels.plan(120, 40).threads, SidePlacement::Bottom);
        assert_eq!(panels.plan(120, 10).threads, SidePlacement::Hidden);
    }

    /// The panels laid out along the top of the body, left to right, with their widths (the
    /// guide sharing the right column with the threads reads as `Side`).
    fn root(panels: &Panels) -> Vec<(PanelId, u16)> {
        let arrangement = panels.layout.borrow().arrangement().unwrap();
        let shared = arrangement.shows(&Slot::ThreadsUnderGuide);
        let mut top: Vec<_> = arrangement
            .panels
            .iter()
            .filter(|placed| placed.rect.y == 0)
            .map(|placed| (placed.rect.x, placed.key, placed.rect.width))
            .collect();
        top.sort_unstable();
        top.into_iter()
            .map(|(_, slot, width)| match slot {
                Slot::GuideRight if shared => (PanelId::Side, width),
                slot => (slot.panel(), width),
            })
            .collect()
    }

    fn root_members(panels: &Panels) -> Vec<PanelId> {
        root(panels).into_iter().map(|(id, _)| id).collect()
    }

    /// The panels laid out under one another in the document's column, top to bottom, with
    /// their heights.
    fn column(panels: &Panels) -> Vec<(PanelId, u16)> {
        let arrangement = panels.layout.borrow().arrangement().unwrap();
        let review = arrangement.panel(&Slot::Review).unwrap().rect;
        let mut column: Vec<_> = arrangement
            .panels
            .iter()
            .filter(|placed| placed.rect.x == review.x && placed.rect.width == review.width)
            .map(|placed| (placed.rect.y, placed.key.panel(), placed.rect.height))
            .collect();
        column.sort_unstable();
        column
            .into_iter()
            .map(|(_, id, height)| (id, height))
            .collect()
    }

    fn column_members(panels: &Panels) -> Vec<PanelId> {
        column(panels).into_iter().map(|(id, _)| id).collect()
    }

    /// Lengths of the panels along the top of the body at `width` x `height`.
    fn root_widths(panels: &mut Panels, width: u16, height: u16) -> Vec<u16> {
        panels.sync(width, height);
        root(panels).into_iter().map(|(_, width)| width).collect()
    }

    #[test]
    fn saved_cell_widths_convert_to_shares_at_the_first_layout() {
        let mut panels = Panels::restore(&ReviewPanelState {
            file_panel_visible: Some(true),
            file_panel_width: Some(500),
            ..ReviewPanelState::default()
        });
        // Clamped so the document keeps its minimum, then kept as that share of the body.
        assert_eq!(root_widths(&mut panels, 120, 30)[0], 120 - REVIEW_MIN_WIDTH);
        assert!(panels.take_converted());
        assert!(!panels.take_converted(), "reported once");
        let state = panels.state();
        assert_eq!(state.file_panel_width, None);
        assert_eq!(
            Panels::restore(&state).share(PanelId::Files, true),
            Some(share_of(80, 120))
        );
        assert_eq!(root_widths(&mut panels, 240, 30)[0], 160);
        assert_eq!(Panels::restore(&state).state(), state);

        // A cell size that fits converts as is; the threads size converts for where it shows.
        let mut panels = Panels::restore(&ReviewPanelState {
            file_panel_visible: Some(true),
            file_panel_width: Some(30),
            threads_panel_visible: Some(true),
            threads_panel_size: Some(12),
            ..ReviewPanelState::default()
        });
        panels.sync(120, 40);
        assert!(panels.take_converted());
        let state = panels.state();
        assert_eq!(
            Panels::restore(&state).share(PanelId::Files, true),
            Some(share_of(30, 120))
        );
        assert_eq!(
            Panels::restore(&state).share(PanelId::Threads, false),
            Some(share_of(12, 40))
        );
        assert_eq!(state.threads_panel_size, None);
        assert_eq!(Panels::restore(&state).share(PanelId::Threads, true), None);
    }

    #[test]
    fn keyboard_resizing_keeps_the_document_minimum_and_scales_with_the_body() {
        let mut panels = Panels::restore(&ReviewPanelState {
            file_panel_visible: Some(true),
            ..ReviewPanelState::default()
        });
        assert_eq!(root_widths(&mut panels, 120, 30), [30, 90]);
        assert!(panels.resize_files(10));
        assert_eq!(root_widths(&mut panels, 120, 30), [40, 80]);
        assert!(panels.resize_files(100));
        assert_eq!(root_widths(&mut panels, 120, 30), [80, 40]);
        assert!(!panels.resize_files(1), "the document keeps its minimum");
        assert!(panels.resize_files(-40));
        // A third of the body, at any width.
        assert_eq!(root_widths(&mut panels, 240, 30), [80, 160]);
        assert_eq!(root_widths(&mut panels, 90, 30), [30, 60]);
        assert!(panels.resize_files(-100));
        assert_eq!(root_widths(&mut panels, 90, 30), [FILES_MIN_WIDTH, 72]);
        assert!(!panels.resize_files(-1), "the file panel keeps its minimum");
    }

    #[test]
    fn side_panels_give_way_to_the_document_threads_first() {
        let mut panels = Panels::restore(&ReviewPanelState {
            file_panel_visible: Some(true),
            threads_panel_visible: Some(true),
            file_panel_share: Some(5_000),
            threads_right_share: Some(5_000),
            ..ReviewPanelState::default()
        });
        // Half and half would leave the document nothing: the threads panel gives way.
        assert_eq!(
            root_widths(&mut panels, 200, 40),
            [100, REVIEW_MIN_WIDTH, 60]
        );
        // Past its minimum, the file panel gives way too.
        panels.shares.files = Some(8_000);
        panels.plan = None;
        assert_eq!(
            root_widths(&mut panels, 200, 40),
            [
                200 - REVIEW_MIN_WIDTH - FILES_MIN_WIDTH,
                REVIEW_MIN_WIDTH,
                FILES_MIN_WIDTH
            ]
        );
        // At the narrowest body that puts threads on the right, everything still fits.
        let widths = root_widths(&mut panels, THREADS_RIGHT_BODY, 40);
        assert_eq!(widths.iter().sum::<u16>(), THREADS_RIGHT_BODY);
        assert!(widths[1] >= REVIEW_MIN_WIDTH, "{widths:?}");
    }

    #[test]
    fn guide_panel_sits_beside_the_document_or_under_it() {
        let mut panels = Panels::default();
        assert_eq!(panels.plan(200, 40).guide, SidePlacement::Hidden);
        assert!(panels.toggle_guide());
        assert_eq!(
            panels.plan(GUIDE_RIGHT_BODY, 40).guide,
            SidePlacement::Right
        );
        assert_eq!(
            panels
                .plan(GUIDE_RIGHT_BODY - 1, GUIDE_BOTTOM_BODY_HEIGHT)
                .guide,
            SidePlacement::Bottom
        );
        assert_eq!(
            panels
                .plan(GUIDE_RIGHT_BODY - 1, GUIDE_BOTTOM_BODY_HEIGHT - 1)
                .guide,
            SidePlacement::Hidden
        );
        assert_eq!(
            panels.plan(MIN_BORDERED_WIDTH - 1, 40).guide,
            SidePlacement::Hidden
        );
        let state = panels.state();
        assert_eq!(state.guide_panel_visible, Some(true));
        assert_eq!(Panels::restore(&state).state(), state);
    }

    #[test]
    fn beside_the_guide_the_file_panel_gives_way_first() {
        let mut panels = Panels::restore(&ReviewPanelState {
            file_panel_visible: Some(true),
            guide_panel_visible: Some(true),
            ..ReviewPanelState::default()
        });
        for width in [GUIDE_RIGHT_BODY, 120, 150, 200, 333] {
            let widths = root_widths(&mut panels, width, 40);
            assert_eq!(widths.iter().sum::<u16>(), width, "{width}: {widths:?}");
            let members = root_members(&panels);
            let review = members.iter().position(|member| *member == PanelId::Review);
            let guide = members.iter().position(|member| *member == PanelId::Guide);
            let (Some(review), Some(guide)) = (review, guide) else {
                panic!("{width}: {members:?}");
            };
            assert!(widths[review] >= REVIEW_MIN_WIDTH, "{width}: {widths:?}");
            assert!(widths[guide] >= GUIDE_MIN_WIDTH, "{width}: {widths:?}");
        }
        // From the narrowest body with the guide beside it, both fit at their narrowest.
        assert!(panels.plan(GUIDE_RIGHT_BODY, 40).files);
    }

    #[test]
    fn guide_and_threads_share_the_right_column_or_stack_under_the_document() {
        let mut panels = Panels::restore(&ReviewPanelState {
            threads_panel_visible: Some(true),
            guide_panel_visible: Some(true),
            ..ReviewPanelState::default()
        });
        panels.sync(200, 40);
        assert_eq!(root_members(&panels).last(), Some(&PanelId::Side));
        panels.sync(90, 40);
        assert_eq!(
            column_members(&panels),
            [PanelId::Review, PanelId::Guide, PanelId::Threads]
        );
        let heights: Vec<u16> = column(&panels)
            .into_iter()
            .map(|(_, height)| height)
            .collect();
        assert_eq!(heights.iter().sum::<u16>(), 40);
        assert!(
            heights[0] >= MIN_PANE_ROWS && heights[1] >= GUIDE_MIN_HEIGHT,
            "{heights:?}"
        );
        // Short: no room for both under the document; the threads panel is left out.
        panels.sync(90, GUIDE_BOTTOM_BODY_HEIGHT);
        assert_eq!(column_members(&panels), [PanelId::Review, PanelId::Guide]);
    }

    fn assistant(per_review: bool) -> AssistantMember {
        AssistantMember {
            minimized: false,
            maximized: false,
            right_share: None,
            bottom_share: None,
            width: DockLength::Percent(40),
            height: DockLength::Percent(40),
            per_review,
        }
    }

    #[test]
    fn the_assistant_has_the_far_right_column_and_the_others_plan_for_what_it_leaves() {
        let mut panels = Panels::restore(&ReviewPanelState {
            threads_panel_visible: Some(true),
            guide_panel_visible: Some(true),
            ..ReviewPanelState::default()
        });
        panels.set_assistant(Some(assistant(false)));
        for width in [ASSISTANT_RIGHT_BODY, 120, 170, 200, 260] {
            let widths = root_widths(&mut panels, width, 40);
            assert_eq!(widths.iter().sum::<u16>(), width, "{width}: {widths:?}");
            let members = root_members(&panels);
            assert_eq!(
                members.last(),
                Some(&PanelId::Assistant),
                "{width}: {members:?}"
            );
            let review = members.iter().position(|member| *member == PanelId::Review);
            assert!(
                widths[review.unwrap()] >= REVIEW_MIN_WIDTH,
                "{width}: {widths:?}"
            );
            assert!(
                *widths.last().unwrap() >= ASSISTANT_MIN_WIDTH,
                "{width}: {widths:?}"
            );
        }
        // The threads and guide panels move under the document before the assistant does.
        let plan = panels.plan(ASSISTANT_RIGHT_BODY, 40);
        assert_eq!(plan.assistant, SidePlacement::Right);
        assert_eq!(plan.threads, SidePlacement::Bottom);
        assert_eq!(plan.guide, SidePlacement::Bottom);
        // Narrower, the assistant moves under the document too; then out of the body.
        let plan = panels.plan(ASSISTANT_RIGHT_BODY - 1, 40);
        assert_eq!(plan.assistant, SidePlacement::Bottom);
        panels.sync(ASSISTANT_RIGHT_BODY - 1, 40);
        assert_eq!(column_members(&panels).last(), Some(&PanelId::Assistant));
        let heights: Vec<u16> = column(&panels)
            .into_iter()
            .map(|(_, height)| height)
            .collect();
        assert_eq!(heights.iter().sum::<u16>(), 40, "{heights:?}");
        assert!(
            *heights.last().unwrap() >= ASSISTANT_MIN_HEIGHT,
            "{heights:?}"
        );
        assert_eq!(
            panels
                .plan(ASSISTANT_RIGHT_BODY - 1, ASSISTANT_BOTTOM_BODY_HEIGHT - 1)
                .assistant,
            SidePlacement::Hidden
        );
        assert_eq!(
            panels.plan(MIN_BORDERED_WIDTH - 1, 40).assistant,
            SidePlacement::Hidden
        );
        // Not shown on the review: nothing of it is laid out.
        panels.set_assistant(None);
        panels.sync(200, 40);
        assert!(!root_members(&panels).contains(&PanelId::Assistant));
        assert_eq!(panels.plan(200, 40).assistant, SidePlacement::Hidden);
    }

    #[test]
    fn the_guide_fits_where_the_plan_beside_the_assistant_has_room_for_it() {
        let mut panels = Panels::default();
        panels.set_assistant(Some(assistant(false)));
        // Under the document with the assistant: the guide needs its rows on top of its own.
        panels.sync(80, ASSISTANT_MIN_HEIGHT + GUIDE_BOTTOM_BODY_HEIGHT);
        assert!(panels.guide_fits());
        panels.sync(80, ASSISTANT_MIN_HEIGHT + GUIDE_BOTTOM_BODY_HEIGHT - 1);
        assert!(!panels.guide_fits());
        panels.set_assistant(None);
        panels.sync(80, ASSISTANT_MIN_HEIGHT + GUIDE_BOTTOM_BODY_HEIGHT - 1);
        assert!(panels.guide_fits());
    }

    #[test]
    fn the_assistant_takes_the_apps_size_or_keeps_its_own_with_the_review() {
        // The app's size: a resize is handed back, and nothing is saved with the review.
        let mut panels = Panels::default();
        let member = AssistantMember {
            right_share: Some(share_of(50, 200)),
            ..assistant(false)
        };
        panels.set_assistant(Some(member));
        assert_eq!(*root_widths(&mut panels, 200, 40).last().unwrap(), 50);
        assert!(panels.resize(PanelId::Assistant, 10));
        assert_eq!(
            panels.take_assistant_size(),
            Some(AssistantSize::Right(share_of(60, 200)))
        );
        assert_eq!(panels.take_assistant_size(), None, "taken once");
        assert_eq!(
            Panels::restore(&panels.state()).share(PanelId::Assistant, true),
            None
        );
        assert!(!panels.reset_size(PanelId::Assistant));
        assert_eq!(panels.take_assistant_size(), Some(AssistantSize::Reset));

        // Kept with the review: saved, restored, and preferred over the app's size.
        let mut panels = Panels::default();
        panels.set_assistant(Some(AssistantMember {
            per_review: true,
            ..member
        }));
        root_widths(&mut panels, 200, 40);
        assert!(panels.resize(PanelId::Assistant, 10));
        assert_eq!(panels.take_assistant_size(), None);
        let state = panels.state();
        assert_eq!(
            Panels::restore(&state).share(PanelId::Assistant, true),
            Some(share_of(60, 200))
        );
        let mut restored = Panels::restore(&state);
        restored.set_assistant(Some(AssistantMember {
            per_review: true,
            ..member
        }));
        assert_eq!(*root_widths(&mut restored, 200, 40).last().unwrap(), 60);
        assert!(restored.reset_size(PanelId::Assistant));
        assert_eq!(restored.take_assistant_size(), None);
        // Without a size of its own, the review takes the app's.
        assert_eq!(*root_widths(&mut restored, 200, 40).last().unwrap(), 50);
    }

    #[test]
    fn the_assistant_window_state_follows_the_app() {
        let mut panels = Panels::default();
        panels.set_assistant(Some(AssistantMember {
            minimized: true,
            ..assistant(false)
        }));
        panels.sync(200, 40);
        assert_eq!(panels.shape(PanelId::Assistant), Shape::Strip);
        panels.set_assistant(Some(AssistantMember {
            maximized: true,
            ..assistant(false)
        }));
        panels.sync(200, 40);
        assert_eq!(panels.maximized(), Some(PanelId::Assistant));
        assert_eq!(panels.shape(PanelId::Assistant), Shape::Maximized);
        panels.set_assistant(Some(assistant(false)));
        panels.sync(200, 40);
        assert_eq!(panels.maximized(), None);
        assert_eq!(panels.shape(PanelId::Assistant), Shape::Normal);
    }

    #[test]
    fn shares_round_trip_cells_at_every_terminal_width() {
        for total in [1_u16, 7, 80, 333, 1_000, 4_999] {
            for cells in 0..=total.min(400) {
                assert_eq!(
                    cells_of(share_of(cells, total), total),
                    cells,
                    "{cells}/{total}"
                );
            }
        }
        assert_eq!(share_of(5, 0), 0);
        assert_eq!(cells_of(PANEL_SHARE_SCALE, 0), 0);
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn schema_1_shares_and_minimized_flags_load_into_the_layout_and_save_as_a_snapshot() {
        let v1 = ReviewPanelState {
            file_panel_visible: Some(true),
            threads_panel_visible: Some(true),
            file_panel_share: Some(2_500),
            threads_right_share: Some(1_000),
            threads_bottom_share: Some(3_000),
            guide_right_share: Some(4_000),
            file_panel_minimized: Some(true),
            ..ReviewPanelState::default()
        };
        let panels = Panels::restore(&v1);
        assert_eq!(panels.share(PanelId::Files, true), Some(2_500));
        assert_eq!(panels.share(PanelId::Threads, true), Some(1_000));
        assert_eq!(panels.share(PanelId::Threads, false), Some(3_000));
        assert_eq!(panels.share(PanelId::Guide, true), Some(4_000));
        // Saved again: a layout snapshot, with every place's share as a share of the body.
        let v2 = panels.state();
        assert_eq!(v2.file_panel_share, None);
        assert_eq!(v2.file_panel_minimized, None);
        let snapshot: PanelSnapshot<Slot> =
            serde_json::from_value(v2.layout.clone().expect("a snapshot")).unwrap();
        let sizes = sizes_of(&snapshot.root);
        assert_eq!(sizes.get(&vec![Slot::Files]), Some(&Size::Share(2_500)));
        assert_eq!(
            sizes.get(&vec![Slot::ThreadsBottom]),
            Some(&Size::Share(3_000))
        );
        assert_eq!(snapshot.minimized, [Slot::Files]);
        // And read back the same.
        let restored = Panels::restore(&v2);
        assert_eq!(restored.state(), v2);
        assert_eq!(restored.share(PanelId::Threads, true), Some(1_000));
        assert!(restored.minimized.contains(&PanelId::Files));
    }
}
