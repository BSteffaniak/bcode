//! Panel layout of the review body and its narrow-width rules.
//!
//! The body is one BMUX [`PanelLayout`] keyed by panel ([`PanelId`]): the file panel, the
//! review document, the threads and guide panels and the app's review assistant. BMUX's
//! `PanelLayoutComponent` draws and drives it: dividers on the panes' shared borders, the
//! title-row window controls, double clicks on a title row, and dragging a title to swap, dock
//! or stack panels (and a tab back out). The user's arrangement is the layout's tree; it and
//! the window state are kept in [`ReviewPanelState`] (the workspace's presentation state) as a
//! [`PanelSave`].
//!
//! **Narrow bodies.** The library's rules adapt the user's arrangement when room runs out,
//! without changing it:
//!
//! * Below [`MIN_BORDERED_WIDTH`] columns or [`MIN_BORDERED_HEIGHT`] rows the review document
//!   is shown alone, without pane chrome (`focus_only_below`, `bare_when_alone`, the document
//!   is the primary panel).
//! * The file panel shows from [`FILES_AUTO_BODY`] columns unless the user closed it, from
//!   [`FILES_MIN_BODY`] columns once the user opened it, and never below that
//!   (`auto_hide_below`, `hide_below`; opening is `reveal`, closing `close`).
//! * The threads panel moves under the document below [`THREADS_RIGHT_BODY`] columns, the
//!   guide below [`GUIDE_RIGHT_BODY`], the assistant below [`ASSISTANT_RIGHT_BODY`]
//!   (relocation rules: each keeps its own size there).
//! * When the panels do not fit their minimum sizes (the document keeps [`REVIEW_MIN_WIDTH`]
//!   columns), the file panel gives way first, then the threads panel, the guide and the
//!   assistant (priorities).
//!
//! **Window controls.** Every panel has the controls of [`crate::panel_controls`]; the
//! document never closes. The threads and guide panels start closed; closing any panel hides
//! it where it is, and opening it again brings it back there with its size. Minimized panels
//! are kept with the presentation state; the maximized panel is not.
//!
//! **The assistant.** While the app's review assistant is open on a review, it is a panel of
//! the body like the others ([`Panels::set_assistant`]): the layout draws its chrome (the
//! assistant's title row, buttons and hints) and sizes, minimizes, maximizes, moves and stacks
//! it; the app paints its content inside. Its own title-row buttons and closing it are the
//! app's ([`LayoutChanges::assistant_actions`], [`LayoutChanges::assistant_close`]). While it
//! has the keyboard, a body too small for more than one panel shows it alone. Its size is the
//! app's (handed back after a resize, [`Panels::take_assistant_size`]) unless it is kept per
//! review ([`AssistantMember::per_review`]), saved with the review's panels.
//!
//! **Saved state.** Schema 3 is the layout's [`PanelSave`] (`panel_save`). Schema 2 (a
//! snapshot of a layout with one panel per possible place) and schema 1 (shares per place
//! and minimized flags) are read into the same layout.

use crate::assistant::profile::DockLength;
use crate::panel_controls::{Command, Shape};
use bcode_code_review_models::{PANEL_SHARE_SCALE, ReviewPanelState};
use bmux_tui::geometry::Rect;
use bmux_tui_components::panel_group::PanelGroupAxis;
use bmux_tui_components::panel_layout::{
    Arrangement, CloseBehavior, Direction, Member, Node, PanelEvent, PanelLayout,
    PanelLayoutOptions, PanelMode, PanelRefusal, PanelSave, PanelSnapshot, PanelSpec, Relocation,
    Size, Target, column, panel, row,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeMap;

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
/// Columns the document keeps beside side panels.
pub const REVIEW_MIN_WIDTH: u16 = 40;
/// Rows the document keeps over panels under it.
pub const REVIEW_MIN_HEIGHT: u16 = 6;
/// Body width from which the threads panel sits where the user put it (by default to the
/// right); narrower, it moves under the document.
pub const THREADS_RIGHT_BODY: u16 = 150;
/// Smallest threads panel height.
const THREADS_MIN_HEIGHT: u16 = 4;
/// Smallest bordered panel height.
const MIN_PANE_ROWS: u16 = 3;
/// Body width from which the guide panel sits where the user put it (by default to the
/// right); narrower, it moves under the document.
pub const GUIDE_RIGHT_BODY: u16 = 100;
/// Narrowest guide panel.
pub const GUIDE_MIN_WIDTH: u16 = 36;
/// Shortest guide panel.
pub const GUIDE_MIN_HEIGHT: u16 = 8;
/// Default file panel width, in percent of the body: shares keep their proportions as the
/// terminal is resized (and so do sizes dragged from them).
const FILES_PERCENT: u16 = 25;
/// Default width of the right column holding the guide and the threads, in percent.
const SIDE_PERCENT: u16 = 30;
/// Share of the right column the guide takes over the threads panel, in percent.
const GUIDE_SIDE_PERCENT: u16 = 60;
/// Default height of the threads panel moved under the document, in percent of its place.
const THREADS_UNDER_PERCENT: u16 = 25;
/// Default height of the guide moved under the document, in percent of its place.
const GUIDE_UNDER_PERCENT: u16 = 30;
/// Default assistant width and height, in percent (the assistant's configured default).
const ASSISTANT_PERCENT: u16 = 40;
/// Body width from which the assistant sits where the user put it (by default its own column
/// at the far right); narrower, it moves under the document.
pub const ASSISTANT_RIGHT_BODY: u16 = crate::assistant::panel::RIGHT_DOCK_WIDTH;
/// Narrowest assistant.
pub const ASSISTANT_MIN_WIDTH: u16 = crate::assistant::panel::MIN_WIDTH;
/// Shortest assistant.
pub const ASSISTANT_MIN_HEIGHT: u16 = crate::assistant::panel::MIN_HEIGHT;

/// A panel of the body: the key of its panel in the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PanelId {
    /// File tree.
    Files,
    /// Review document.
    Review,
    /// The app's review assistant (the app paints its content).
    Assistant,
    /// Threads list.
    Threads,
    /// The guide.
    Guide,
}

impl PanelId {
    /// Every panel. (Relocation rules apply in this order, each panel moved under the
    /// document going right under it: the guide ends up first, then the threads and the
    /// assistant.)
    pub const ALL: [Self; 5] = [
        Self::Files,
        Self::Review,
        Self::Assistant,
        Self::Threads,
        Self::Guide,
    ];

    /// What the panel allows and needs.
    fn spec(self) -> PanelSpec {
        let spec = PanelSpec::new().min(MIN_PANE_ROWS, MIN_PANE_ROWS);
        match self {
            Self::Files => spec
                .min_width(FILES_MIN_WIDTH)
                .auto_hide_below(FILES_AUTO_BODY)
                .hide_below(FILES_MIN_BODY)
                .priority(1),
            Self::Review => spec
                .closable(false)
                .min(REVIEW_MIN_WIDTH, REVIEW_MIN_HEIGHT)
                .primary(true),
            Self::Threads => spec.min(FILES_MIN_WIDTH, THREADS_MIN_HEIGHT).priority(2),
            Self::Guide => spec.min(GUIDE_MIN_WIDTH, GUIDE_MIN_HEIGHT).priority(3),
            // Closing the assistant is the app's.
            Self::Assistant => spec
                .min(ASSISTANT_MIN_WIDTH, ASSISTANT_MIN_HEIGHT)
                .priority(4)
                .on_close(CloseBehavior::Request),
        }
    }

    /// The body width below which the panel moves under the document, and its height there.
    const fn relocation(self) -> Option<(u16, u16)> {
        match self {
            Self::Threads => Some((THREADS_RIGHT_BODY, THREADS_UNDER_PERCENT)),
            Self::Guide => Some((GUIDE_RIGHT_BODY, GUIDE_UNDER_PERCENT)),
            Self::Assistant => Some((ASSISTANT_RIGHT_BODY, ASSISTANT_PERCENT)),
            Self::Files | Self::Review => None,
        }
    }

    /// The layout id of the panel's pane.
    #[must_use]
    pub fn pane_id(self) -> String {
        format!("{LAYOUT_ID}.{self:?}")
    }
}

/// Where a side panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidePlacement {
    /// Not shown.
    Hidden,
    /// In a tall place, such as to the right of the document.
    Right,
    /// In a wide place, such as under the document.
    Bottom,
}

/// Panels shown in the body as last laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelPlan {
    /// Whether panes have chrome (else the document shows alone without it).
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

/// The size the app's review assistant takes in the body while it is open on the review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantMember {
    /// The app's width share for it beside the document, when dragged.
    pub right_share: Option<u16>,
    /// The app's height share for it under the document, when dragged.
    pub bottom_share: Option<u16>,
    /// Its configured width until dragged.
    pub width: DockLength,
    /// Its configured height until dragged.
    pub height: DockLength,
    /// Whether its size is kept with this review (else it is the app's).
    pub per_review: bool,
}

/// A size the assistant took in the body by resizing, for the app to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantSize {
    /// Its width where the user put it.
    Right(u16),
    /// Its height under the document.
    Bottom(u16),
    /// Its size was reset to the configured default.
    Reset,
}

/// Layout id of the body's panel layout. Its panes are `review.panels.<panel>`, for example
/// `review.panels.Files`.
pub const LAYOUT_ID: &str = "review.panels";

/// What a window command did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// The panel was maximized (`true`) or restored (`false`).
    Maximized(bool),
    /// The panel was minimized (`true`) or restored (`false`).
    Minimized(bool),
    /// The panel closed.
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
    /// The assistant's own title-row buttons clicked (their ids).
    pub assistant_actions: Vec<String>,
    /// Closing the assistant was asked for (its control).
    pub assistant_close: bool,
    /// Whether the saved panel state changed.
    pub persist: bool,
    /// Whether anything changed.
    pub changed: bool,
}

/// The body's panel layout, with the review's own state around it.
#[derive(Debug)]
pub struct Panels {
    /// The body's layout.
    pub layout: RefCell<PanelLayout<PanelId>>,
    /// The guide's outline height, of the rows it shares with the current section.
    guide_outline: Option<u16>,
    /// Cell sizes from state saved before sizes were proportional, until converted.
    legacy: Legacy,
    /// Whether the last [`Self::sync`] converted a saved cell size into a share.
    converted: bool,
    body: (u16, u16),
    /// Columns of a minimized strip.
    strip_width: Option<u16>,
    /// The app's assistant as the body lays it out.
    assistant: AssistantState,
    /// The panel the review's focus last put the layout's focus on.
    synced_focus: Option<PanelId>,
}

/// The app's assistant as the body lays it out.
#[derive(Debug, Clone, Copy, Default)]
struct AssistantState {
    /// The assistant, while the app shows it on this review.
    member: Option<AssistantMember>,
    /// The size it took by resizing, for the app (its size is the app's).
    size: Option<AssistantSize>,
    /// Whether it has the keyboard.
    focused: bool,
    /// The keyboard moved on to it (`tab`): the app gives it the keyboard.
    focus_requested: bool,
}

/// Cell sizes saved before sizes were proportional.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Legacy {
    files: Option<u16>,
    threads: Option<u16>,
}

/// The body's default tree: the file panel, the document, the guide over the threads in a
/// right column, and the assistant's column at the far right.
fn tree(files: Size, side: Size, assistant: Size) -> Member<PanelId> {
    row([
        panel(PanelId::Files).size(files),
        panel(PanelId::Review).fill(),
        column([
            panel(PanelId::Guide).size(Size::percent(GUIDE_SIDE_PERCENT)),
            panel(PanelId::Threads).fill(),
        ])
        .size(side),
        panel(PanelId::Assistant).size(assistant),
    ])
    .keep_one_expanded()
}

/// The layout's options: side by side, a divider covers the right pane's left border (the left
/// pane's right border holds its scrollbar); a tiny body shows the document alone, bare.
fn options(strip_width: Option<u16>) -> PanelLayoutOptions {
    let defaults = PanelLayoutOptions::default();
    PanelLayoutOptions {
        side_by_side_overlay: Some((0, 1)),
        strip_width: strip_width.unwrap_or(defaults.strip_width),
        focus_only_below: Some(MIN_BORDERED_WIDTH),
        focus_only_below_height: Some(MIN_BORDERED_HEIGHT),
        bare_when_alone: true,
        ..defaults
    }
}

/// A fresh layout of `root` with the panels' specs, relocation rules and options, the threads
/// and guide panels closed and the assistant absent until the app shows it.
fn layout(root: Member<PanelId>) -> PanelLayout<PanelId> {
    let mut layout = PanelLayout::new(root);
    for id in PanelId::ALL {
        layout.set_spec(&id, id.spec());
        if let Some((below, percent)) = id.relocation() {
            layout.set_relocation(
                &id,
                Some(Relocation::new(below, under_document()).size(Size::percent(percent))),
            );
        }
    }
    layout.set_options(options(None));
    let _ = layout.close(&PanelId::Threads);
    let _ = layout.close(&PanelId::Guide);
    layout.set_present(&PanelId::Assistant, false);
    let _ = layout.focus(&PanelId::Review);
    let _ = layout.drain_events();
    layout
}

/// Under the review document.
const fn under_document() -> Target<PanelId> {
    Target::Edge {
        of: PanelId::Review,
        side: Direction::Down,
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

/// A configured assistant length as a layout size.
const fn dock_size(length: DockLength) -> Size {
    match length {
        DockLength::Cells(cells) => Size::cells(cells),
        DockLength::Percent(percent) => Size::percent(percent),
    }
}

/// Where `id` shows in `arrangement`: moved under the document by its relocation rule, or in
/// a wide place (at least three times as many columns as rows, and room for two guide
/// columns), it is [`SidePlacement::Bottom`], else [`SidePlacement::Right`]; a minimized panel
/// by its shape.
fn placement(arrangement: &Arrangement<PanelId>, id: PanelId) -> SidePlacement {
    if !arrangement.shows(&id) {
        return SidePlacement::Hidden;
    }
    let Some(placed) = arrangement.panel(&id) else {
        return SidePlacement::Hidden;
    };
    match placed.shape {
        Shape::Strip => return SidePlacement::Right,
        Shape::Row => return SidePlacement::Bottom,
        Shape::Normal | Shape::Maximized => {}
    }
    let rect = placed.rect;
    let wide = arrangement.relocated.contains(&id)
        || rect.width >= rect.height.saturating_mul(3).max(GUIDE_MIN_WIDTH * 2);
    if wide {
        SidePlacement::Bottom
    } else {
        SidePlacement::Right
    }
}

/// The size of the group member holding exactly `id` in `node`, if any.
fn member_size(node: &Node<PanelId>, id: PanelId) -> Option<Size> {
    let Node::Group(group) = node else {
        return None;
    };
    group
        .members()
        .iter()
        .find_map(|member| match member.node() {
            Node::Panel(key) if *key == id => Some(member.requested()),
            node => member_size(node, id),
        })
}

/// The panels that are members of the group `id` is a member of (`id` included), if any.
fn siblings(node: &Node<PanelId>, id: PanelId) -> Option<Vec<PanelId>> {
    let Node::Group(group) = node else {
        return None;
    };
    let direct = |member: &Member<PanelId>| match member.node() {
        Node::Panel(key) => Some(*key),
        _ => None,
    };
    if group
        .members()
        .iter()
        .any(|member| direct(member) == Some(id))
    {
        return Some(group.members().iter().filter_map(direct).collect());
    }
    group
        .members()
        .iter()
        .find_map(|member| siblings(member.node(), id))
}

/// The saved state of schema 2: a snapshot of a layout with one panel per possible place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
enum LegacySlot {
    Files,
    Review,
    GuideRight,
    ThreadsUnderGuide,
    ThreadsRight,
    AssistantRight,
    GuideBottom,
    ThreadsBottom,
    AssistantBottom,
}

impl LegacySlot {
    const fn panel(self) -> PanelId {
        match self {
            Self::Files => PanelId::Files,
            Self::Review => PanelId::Review,
            Self::GuideRight | Self::GuideBottom => PanelId::Guide,
            Self::ThreadsUnderGuide | Self::ThreadsRight | Self::ThreadsBottom => PanelId::Threads,
            Self::AssistantRight | Self::AssistantBottom => PanelId::Assistant,
        }
    }
}

/// Shares per place saved by schemas 1 and 2.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LegacyShares {
    files: Option<u16>,
    threads_right: Option<u16>,
    threads_bottom: Option<u16>,
    guide_right: Option<u16>,
    guide_bottom: Option<u16>,
    assistant_right: Option<u16>,
    assistant_bottom: Option<u16>,
}

/// The size of every member under `node`, named by the places under it.
fn legacy_sizes(node: &Node<LegacySlot>) -> BTreeMap<Vec<LegacySlot>, Size> {
    fn places(node: &Node<LegacySlot>) -> Vec<LegacySlot> {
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
            sizes.extend(legacy_sizes(member.node()));
        }
    }
    sizes
}

/// State saved by schema 1 or 2 as the layout's save: the same panels open, minimized and
/// sized (shares of the body become shares of the panels' places).
fn convert_legacy(state: &ReviewPanelState) -> PanelSave<PanelId> {
    let snapshot = state
        .layout
        .as_ref()
        .and_then(|value| serde_json::from_value::<PanelSnapshot<LegacySlot>>(value.clone()).ok());
    let (shares, minimized): (LegacyShares, Vec<PanelId>) = if let Some(snapshot) = snapshot {
        let sizes = legacy_sizes(&snapshot.root);
        let share = |places: &[LegacySlot]| match sizes.get(places) {
            Some(Size::Share(parts)) => Some(*parts),
            _ => None,
        };
        let shares = LegacyShares {
            files: share(&[LegacySlot::Files]),
            threads_right: share(&[LegacySlot::ThreadsRight]),
            threads_bottom: share(&[LegacySlot::ThreadsBottom]),
            guide_right: share(&[LegacySlot::GuideRight, LegacySlot::ThreadsUnderGuide]),
            guide_bottom: share(&[LegacySlot::GuideBottom]),
            assistant_right: share(&[LegacySlot::AssistantRight]),
            assistant_bottom: share(&[LegacySlot::AssistantBottom]),
        };
        let mut minimized: Vec<PanelId> =
            snapshot.minimized.iter().map(|slot| slot.panel()).collect();
        minimized.sort_unstable();
        minimized.dedup();
        (shares, minimized)
    } else {
        let shares = LegacyShares {
            files: state.file_panel_share,
            threads_right: state.threads_right_share,
            threads_bottom: state.threads_bottom_share,
            guide_right: state.guide_right_share,
            guide_bottom: state.guide_bottom_share,
            assistant_right: state.assistant_right_share,
            assistant_bottom: state.assistant_bottom_share,
        };
        let minimized = [
            (PanelId::Files, state.file_panel_minimized),
            (PanelId::Review, state.review_panel_minimized),
            (PanelId::Threads, state.threads_panel_minimized),
            (PanelId::Guide, state.guide_panel_minimized),
        ]
        .into_iter()
        .filter_map(|(id, minimized)| minimized.unwrap_or(false).then_some(id))
        .collect();
        (shares, minimized)
    };
    let guide_open = state.guide_panel_visible.unwrap_or(false);
    let threads_open = state.threads_panel_visible.unwrap_or(false);
    // The right column is as wide as the panel the user sized there.
    let side = if guide_open {
        shares.guide_right.or(shares.threads_right)
    } else {
        shares.threads_right.or(shares.guide_right)
    };
    let root = tree(
        shares
            .files
            .map_or(Size::percent(FILES_PERCENT), Size::share),
        side.map_or(Size::percent(SIDE_PERCENT), Size::share),
        shares
            .assistant_right
            .map_or(Size::percent(ASSISTANT_PERCENT), Size::share),
    );
    let mut closed = Vec::new();
    if state.file_panel_visible == Some(false) {
        closed.push(PanelId::Files);
    }
    if !threads_open {
        closed.push(PanelId::Threads);
    }
    if !guide_open {
        closed.push(PanelId::Guide);
    }
    PanelSave {
        snapshot: PanelSnapshot {
            root: root.node().clone(),
            minimized: minimized
                .into_iter()
                .filter(|id| *id != PanelId::Assistant)
                .collect(),
            closed,
            maximized: None,
            focus: Some(PanelId::Review),
        },
        spot_sizes: [
            (PanelId::Threads, shares.threads_bottom),
            (PanelId::Guide, shares.guide_bottom),
            (PanelId::Assistant, shares.assistant_bottom),
        ]
        .into_iter()
        .filter_map(|(id, share)| Some((id, Size::share(share?))))
        .collect(),
        kept_shown: if state.file_panel_visible == Some(true) {
            vec![PanelId::Files]
        } else {
            Vec::new()
        },
        relocation_suspended: Vec::new(),
    }
}

/// The stacks under `node`: their tabs and the shown one.
fn stacks_of(node: &Node<PanelId>) -> Vec<(Vec<PanelId>, usize)> {
    match node {
        Node::Panel(_) => Vec::new(),
        Node::Stack(stack) => vec![(stack.tabs().to_vec(), stack.active())],
        Node::Group(group) => group
            .members()
            .iter()
            .flat_map(|member| stacks_of(member.node()))
            .collect(),
    }
}

/// Stack the panels of each of `stacks` again where loading the save split them up.
///
/// BMUX's `PanelLayout::load` drops the shown tab of a saved stack (its duplicate check sees
/// that tab twice), so the stack comes back as separate panels; each is stacked again behind
/// the first tab, and the shown tab is shown again.
fn restore_stacks(layout: &mut PanelLayout<PanelId>, stacks: &[(Vec<PanelId>, usize)]) {
    for (tabs, active) in stacks {
        let Some(first) = tabs.first() else {
            continue;
        };
        if layout.stack_of(first) == *tabs {
            continue;
        }
        for tab in &tabs[1..] {
            if !layout.stack_of(first).contains(tab) {
                let _ = layout.move_panel(tab, &Target::Stack(*first));
            }
        }
        if let Some(shown) = tabs.get(*active) {
            layout.activate_tab(shown);
        }
    }
}

impl Default for Panels {
    fn default() -> Self {
        Self {
            layout: RefCell::new(layout(tree(
                Size::percent(FILES_PERCENT),
                Size::percent(SIDE_PERCENT),
                Size::percent(ASSISTANT_PERCENT),
            ))),
            guide_outline: None,
            legacy: Legacy::default(),
            converted: false,
            body: (0, 0),
            strip_width: None,
            assistant: AssistantState::default(),
            synced_focus: None,
        }
    }
}

impl Panels {
    /// Panels restored from presentation state: its layout save (schema 3), else the state
    /// saved before it (schemas 2 and 1).
    #[must_use]
    pub fn restore(state: &ReviewPanelState) -> Self {
        let mut panels = Self {
            guide_outline: state.guide_outline_share,
            ..Self::default()
        };
        let save = state
            .panel_save
            .as_ref()
            .and_then(|value| serde_json::from_value::<PanelSave<PanelId>>(value.clone()).ok());
        let legacy_state = save.is_none();
        let save = save.unwrap_or_else(|| convert_legacy(state));
        {
            let layout = panels.layout.get_mut();
            let stacks = stacks_of(&save.snapshot.root);
            layout.load(save);
            restore_stacks(layout, &stacks);
            // The assistant is the app's: absent until it shows it.
            layout.set_present(&PanelId::Assistant, false);
            let _ = layout.drain_events();
        }
        if legacy_state {
            panels.legacy = Legacy {
                files: state
                    .file_panel_width
                    .filter(|_| state.file_panel_share.is_none()),
                threads: state.threads_panel_size.filter(|_| {
                    state.threads_right_share.is_none() && state.threads_bottom_share.is_none()
                }),
            };
        }
        panels
    }

    /// Presentation state of the panels: the layout's save (without the maximized and the
    /// focused panel, which are the session's).
    #[must_use]
    pub fn state(&self) -> ReviewPanelState {
        let saved = |layout: &PanelLayout<PanelId>| {
            let mut save = layout.save();
            save.snapshot.maximized = None;
            save.snapshot.focus = None;
            save
        };
        let save = saved(&self.layout.borrow());
        // The default layout as it is: nothing to keep.
        let untouched = save == saved(&Self::default().layout.borrow());
        ReviewPanelState {
            file_panel_width: self.legacy.files,
            threads_panel_size: self.legacy.threads,
            guide_outline_share: self.guide_outline,
            panel_save: (!untouched)
                .then(|| serde_json::to_value(save).ok())
                .flatten(),
            ..ReviewPanelState::default()
        }
    }

    /// The share panel `id` is sized to where the user put it (`right`) or where its
    /// relocation rule puts it, if it is a share.
    #[must_use]
    pub fn share(&self, id: PanelId, right: bool) -> Option<u16> {
        let layout = self.layout.borrow();
        let size = if right {
            member_size(layout.root(), id)
        } else {
            layout
                .save()
                .spot_sizes
                .into_iter()
                .find_map(|(key, size)| (key == id).then_some(size))
        };
        match size {
            Some(Size::Share(parts)) => Some(parts),
            _ => None,
        }
    }

    /// Whether the user wants the threads panel open.
    #[must_use]
    pub fn threads_open(&self) -> bool {
        !self.layout.borrow().is_closed(&PanelId::Threads)
    }

    /// Whether the user wants the guide panel open.
    #[must_use]
    pub fn guide_open(&self) -> bool {
        !self.layout.borrow().is_closed(&PanelId::Guide)
    }

    /// Lay the assistant out as `member` from the next layout on (`None`: it is not shown on
    /// this review).
    pub fn set_assistant(&mut self, member: Option<AssistantMember>) {
        if self.assistant.member == member {
            return;
        }
        let first = self.assistant.member.is_none();
        self.assistant.member = member;
        let layout = self.layout.get_mut();
        layout.set_present(&PanelId::Assistant, member.is_some());
        let Some(member) = member else {
            if layout.maximized() == Some(&PanelId::Assistant) {
                let _ = layout.set_maximized(None);
            }
            let _ = layout.drain_events();
            return;
        };
        // Kept per review, it starts at its configured size until the user sizes it.
        if member.per_review && first {
            if member_size(layout.root(), PanelId::Assistant)
                == Some(Size::percent(ASSISTANT_PERCENT))
            {
                let _ = layout.set_size(&PanelId::Assistant, dock_size(member.width));
            }
            layout.set_relocation(
                &PanelId::Assistant,
                Some(
                    Relocation::new(ASSISTANT_RIGHT_BODY, under_document())
                        .size(dock_size(member.height)),
                ),
            );
        }
        let _ = layout.drain_events();
    }

    /// Give the assistant the app's size where it is now, when its size is the app's.
    fn apply_assistant_size(&mut self) {
        let Some(member) = self.assistant.member.filter(|member| !member.per_review) else {
            return;
        };
        if self.dragging() {
            return;
        }
        let relocated = self.relocated(PanelId::Assistant);
        let size = if relocated {
            member
                .bottom_share
                .map_or_else(|| dock_size(member.height), Size::share)
        } else {
            member
                .right_share
                .map_or_else(|| dock_size(member.width), Size::share)
        };
        let layout = self.layout.get_mut();
        let _ = layout.set_size(&PanelId::Assistant, size);
        let _ = layout.drain_events();
    }

    /// Whether panel `id`'s relocation rule puts it under the document in the last layout.
    fn relocated(&self, id: PanelId) -> bool {
        self.layout
            .borrow()
            .arrangement()
            .is_some_and(|arrangement| arrangement.relocated.contains(&id))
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
        self.guide_outline
    }

    /// Keep the guide's outline height as dragged. Returns whether it changed.
    pub fn set_guide_outline_share(&mut self, share: u16) -> bool {
        let share = Some(share.min(PANEL_SHARE_SCALE));
        let changed = self.guide_outline != share;
        self.guide_outline = share;
        changed
    }

    /// Whether the last layout converted sizes saved in cells into shares (the state to save
    /// changed). Reading clears it.
    pub const fn take_converted(&mut self) -> bool {
        std::mem::replace(&mut self.converted, false)
    }

    /// The panels shown in the body as last laid out, once it was.
    #[must_use]
    pub fn current(&self) -> Option<PanelPlan> {
        let arrangement = self.layout.borrow().arrangement()?;
        Some(PanelPlan {
            bordered: !arrangement.bare,
            files: arrangement.shows(&PanelId::Files),
            threads: placement(&arrangement, PanelId::Threads),
            guide: placement(&arrangement, PanelId::Guide),
            assistant: placement(&arrangement, PanelId::Assistant),
        })
    }

    /// Where panel `id` shows in the body as last laid out.
    #[must_use]
    pub fn placement(&self, id: PanelId) -> SidePlacement {
        self.layout
            .borrow()
            .arrangement()
            .map_or(SidePlacement::Hidden, |arrangement| {
                placement(&arrangement, id)
            })
    }

    /// Convert cell sizes saved before sizes were proportional into shares of this body.
    fn convert_cells(&mut self, width: u16, height: u16) {
        if self.legacy == Legacy::default() {
            return;
        }
        let layout = self.layout.get_mut();
        let arrangement = layout.arrange_in(Rect::new(0, 0, width, height)).clone();
        let side_max = width.saturating_sub(REVIEW_MIN_WIDTH).max(FILES_MIN_WIDTH);
        if arrangement.shows(&PanelId::Files)
            && let Some(cells) = self.legacy.files.take()
        {
            let cells = cells.clamp(FILES_MIN_WIDTH, side_max);
            let _ = layout.set_size(&PanelId::Files, Size::share(share_of(cells, width)));
            self.converted = true;
        }
        if arrangement.shows(&PanelId::Threads)
            && let Some(cells) = self.legacy.threads.take()
        {
            let size = if arrangement.relocated.contains(&PanelId::Threads) {
                let max = height
                    .saturating_sub(REVIEW_MIN_HEIGHT)
                    .max(THREADS_MIN_HEIGHT);
                share_of(cells.clamp(THREADS_MIN_HEIGHT, max), height)
            } else {
                share_of(cells.clamp(FILES_MIN_WIDTH, side_max), width)
            };
            let _ = layout.set_size(&PanelId::Threads, Size::share(size));
            self.converted = true;
        }
        let _ = layout.drain_events();
    }

    /// Show the assistant, restored, wherever it is (it was opened or focused from the
    /// keyboard).
    pub fn reveal_assistant(&mut self) {
        self.reveal(PanelId::Assistant);
    }

    /// Lay the body out for a `width` x `height` body.
    pub fn sync(&mut self, width: u16, height: u16) -> PanelPlan {
        self.body = (width, height);
        // Shown alone in a tiny body: the assistant while it has the keyboard, else the
        // document.
        let primary = !self.assistant.focused;
        let layout = self.layout.get_mut();
        if layout.spec(&PanelId::Review).primary != primary {
            let spec = layout.spec(&PanelId::Review).clone().primary(primary);
            layout.set_spec(&PanelId::Review, spec);
        }
        self.convert_cells(width, height);
        let area = Rect::new(0, 0, width, height);
        self.layout.get_mut().arrange_in(area);
        self.apply_assistant_size();
        self.zoom_for_room(area);
        self.layout.get_mut().arrange_in(area);
        self.current().unwrap_or(PanelPlan {
            bordered: false,
            files: false,
            threads: SidePlacement::Hidden,
            guide: SidePlacement::Hidden,
            assistant: SidePlacement::Hidden,
        })
    }

    /// While the assistant has the keyboard but no room in the body, show it zoomed over the
    /// body (a transient mode, not saved); otherwise show the layout as it is.
    fn zoom_for_room(&mut self, area: Rect) {
        let layout = self.layout.get_mut();
        let zoom = self.assistant.focused
            && layout.focused() == Some(&PanelId::Assistant)
            && layout.maximized().is_none()
            && {
                let mut probe = layout.clone();
                probe.set_mode(PanelMode::Normal);
                probe.arrange(area).pushed_out.contains(&PanelId::Assistant)
            };
        let mode = if zoom {
            PanelMode::Zoom
        } else {
            PanelMode::Normal
        };
        if layout.mode() != mode {
            layout.set_mode(mode);
        }
    }

    /// Keep a size the assistant took, for the app, when its size is the app's.
    fn note_assistant_size(&mut self) {
        let Some(member) = self.assistant.member.filter(|member| !member.per_review) else {
            return;
        };
        let relocated = self.relocated(PanelId::Assistant);
        // Its share where it is, or (sized in cells) the share of the body its cells are.
        let rect = self
            .layout
            .borrow()
            .arrangement()
            .and_then(|arrangement| arrangement.panel(&PanelId::Assistant).map(|p| p.rect));
        let (width, height) = self.body;
        let share = self.share(PanelId::Assistant, !relocated).or_else(|| {
            rect.map(|rect| {
                if relocated {
                    share_of(rect.height, height)
                } else {
                    share_of(rect.width, width)
                }
            })
        });
        let size = if relocated {
            share
                .filter(|share| member.bottom_share != Some(*share))
                .map(AssistantSize::Bottom)
        } else {
            share
                .filter(|share| member.right_share != Some(*share))
                .map(AssistantSize::Right)
        };
        if size.is_some() {
            self.assistant.size = size;
        }
    }

    /// Follow what the layout did with pointer input: the panel a press focused, closed
    /// panels, and any change worth saving.
    pub fn take_changes(&mut self) -> LayoutChanges {
        let (events, refusal) = {
            let layout = self.layout.get_mut();
            (layout.drain_events(), layout.take_refusal())
        };
        let mut changes = LayoutChanges {
            refusal,
            changed: refusal.is_some() || !events.is_empty(),
            ..LayoutChanges::default()
        };
        let mut resized = false;
        let mut focused = false;
        for event in &events {
            match event {
                PanelEvent::Focused(_) => focused = true,
                PanelEvent::Closed(id) => changes.closed.push(*id),
                PanelEvent::Action(PanelId::Assistant, id) => {
                    changes.assistant_actions.push(id.clone());
                }
                PanelEvent::CloseRequested(PanelId::Assistant) => changes.assistant_close = true,
                PanelEvent::Resized => resized = true,
                _ => {}
            }
            // The maximized panel is not kept.
            if event.changes_layout() && !matches!(event, PanelEvent::Maximized(_)) {
                changes.persist = true;
            }
        }
        if resized {
            self.note_assistant_size();
        }
        // Focus the review did not put there (a press on a panel).
        let now = self.layout.get_mut().focused().copied();
        if focused && now != self.synced_focus {
            changes.focused = now;
            self.synced_focus = now;
        }
        changes
    }

    /// Show panel `id` focused (its border and title), as the review's focus is.
    pub fn focus(&mut self, id: PanelId) {
        self.synced_focus = Some(id);
        let layout = self.layout.get_mut();
        if layout.focused() != Some(&id) && layout.is_open(&id) {
            let _ = layout.focus(&id);
        }
    }

    /// Toggle the file panel; returns whether it is now shown.
    pub fn toggle_files(&mut self) -> bool {
        let layout = self.layout.get_mut();
        if layout.is_shown(&PanelId::Files) {
            let _ = layout.close(&PanelId::Files);
        } else {
            let _ = layout.reveal(&PanelId::Files);
        }
        let _ = layout.drain_events();
        layout.is_shown(&PanelId::Files)
    }

    /// Show the file panel (when the body is wide enough for it at all).
    pub fn show_files(&mut self) {
        self.reveal(PanelId::Files);
    }

    /// Show panel `id` wherever it is, restored.
    fn reveal(&mut self, id: PanelId) {
        let layout = self.layout.get_mut();
        let _ = layout.reveal(&id);
        let _ = layout.drain_events();
    }

    /// Toggle the threads panel; returns whether the user wants it open.
    pub fn toggle_threads(&mut self) -> bool {
        if self.threads_open() {
            self.close(PanelId::Threads);
        } else {
            self.reveal(PanelId::Threads);
        }
        self.threads_open()
    }

    /// Toggle the guide panel; returns whether the user wants it open.
    pub fn toggle_guide(&mut self) -> bool {
        if self.guide_open() {
            self.close(PanelId::Guide);
        } else {
            self.show_guide();
        }
        self.guide_open()
    }

    /// Whether the guide panel has room in the body as last laid out, opened or not.
    #[must_use]
    pub fn guide_fits(&self) -> bool {
        let (width, height) = self.body;
        let mut probe = self.layout.borrow().clone();
        let _ = probe.reveal(&PanelId::Guide);
        probe
            .arrange(Rect::new(0, 0, width, height))
            .shows(&PanelId::Guide)
    }

    /// Open the guide panel (restored, when it was minimized).
    pub fn show_guide(&mut self) {
        self.reveal(PanelId::Guide);
    }

    /// Close panel `id`; returns whether it closed. The review document never closes, and the
    /// assistant closes itself (it is the app's).
    pub fn close(&mut self, id: PanelId) -> bool {
        if matches!(id, PanelId::Review | PanelId::Assistant) {
            return false;
        }
        let layout = self.layout.get_mut();
        let closed = layout.close(&id).is_ok();
        let _ = layout.drain_events();
        closed
    }

    /// Set the width of a minimized strip.
    pub fn set_strip_width(&mut self, cells: u16) {
        if self.strip_width != Some(cells) {
            self.strip_width = Some(cells);
            self.layout.get_mut().set_options(options(Some(cells)));
        }
    }

    /// Whether panel `id` shows in the body as last laid out (a stack's shown tab only).
    #[must_use]
    pub fn shown(&self, id: PanelId) -> bool {
        self.layout
            .borrow()
            .arrangement()
            .is_some_and(|arrangement| arrangement.shows(&id))
    }

    /// The layout id of panel `id`'s pane, while it shows.
    #[must_use]
    pub fn pane_id(&self, id: PanelId) -> Option<String> {
        self.shown(id).then(|| id.pane_id())
    }

    /// The maximized panel, while it shows: the only panel the body lays out.
    #[must_use]
    pub fn maximized(&self) -> Option<PanelId> {
        let maximized = self.layout.borrow().maximized().copied();
        maximized.filter(|id| self.shown(*id))
    }

    /// How panel `id` is shown in the body as last laid out.
    #[must_use]
    pub fn shape(&self, id: PanelId) -> Shape {
        self.layout
            .borrow()
            .arrangement()
            .filter(|arrangement| arrangement.shows(&id))
            .and_then(|arrangement| arrangement.panel(&id).map(|placed| placed.shape))
            .unwrap_or(Shape::Normal)
    }

    /// Restore a maximized panel; returns whether one was.
    pub fn restore_maximized(&mut self) -> bool {
        let layout = self.layout.get_mut();
        let restored = layout.restore_maximized();
        let _ = layout.drain_events();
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
        match command {
            Command::Maximize => {
                let layout = self.layout.get_mut();
                let result = layout.toggle_maximize(&id);
                let _ = layout.drain_events();
                match result {
                    Ok(maximized) => (CommandOutcome::Maximized(maximized), false),
                    Err(refusal) => refused(refusal),
                }
            }
            Command::Minimize => {
                if !self.shown(id) {
                    return refused(PanelRefusal::Hidden);
                }
                let layout = self.layout.get_mut();
                let result = layout.toggle_minimize(&id);
                let _ = layout.drain_events();
                match result {
                    Ok(minimized) => (CommandOutcome::Minimized(minimized), true),
                    Err(refusal) => refused(refusal),
                }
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

    /// Grow (positive) or shrink panel `id` by `delta` cells along its width in a tall place
    /// (beside the document) or its height in a wide place (under it), within the same
    /// limits as dragging. Returns whether a size changed. Minimized and maximized panels
    /// keep their size.
    pub fn resize(&mut self, id: PanelId, delta: i32) -> bool {
        let axis = match (id, self.placement(id)) {
            (PanelId::Review, _) => None,
            (PanelId::Files, _) | (_, SidePlacement::Right) => Some(PanelGroupAxis::Horizontal),
            (_, SidePlacement::Bottom) => Some(PanelGroupAxis::Vertical),
            (_, SidePlacement::Hidden) => return false,
        };
        if !self.shown(id) {
            return false;
        }
        let resized = {
            let layout = self.layout.get_mut();
            let resized = layout
                .resize(&id, axis, delta)
                .or_else(|_| layout.resize(&id, None, delta))
                .is_ok();
            let _ = layout.drain_events();
            resized
        };
        if resized && id == PanelId::Assistant {
            self.note_assistant_size();
        }
        resized
    }

    /// Grow (positive) or shrink the file panel by `delta` columns, within the same limits as
    /// dragging its divider. Returns whether its size changed.
    pub fn resize_files(&mut self, delta: i32) -> bool {
        self.resize(PanelId::Files, delta)
    }

    /// Forget the size chosen for panel `id` (for the document, every panel's), so it takes
    /// its default size again. Returns whether a saved size changed.
    pub fn reset_size(&mut self, id: PanelId) -> bool {
        // A size is relative to the panel's neighbours in its group: they get theirs back too.
        let ids: Vec<PanelId> = if id == PanelId::Review {
            PanelId::ALL.to_vec()
        } else {
            siblings(self.layout.borrow().root(), id).unwrap_or_else(|| vec![id])
        };
        let ids = ids.as_slice();
        let mut changed = false;
        {
            let layout = self.layout.get_mut();
            for id in ids {
                changed |= layout.reset_size(id).is_ok();
            }
            let _ = layout.drain_events();
        }
        if ids.contains(&PanelId::Assistant)
            && self
                .assistant
                .member
                .is_some_and(|member| !member.per_review)
        {
            self.assistant.size = Some(AssistantSize::Reset);
        }
        let had_legacy = self.legacy != Legacy::default();
        if ids.contains(&PanelId::Files) {
            self.legacy.files = None;
        }
        if ids.contains(&PanelId::Threads) {
            self.legacy.threads = None;
        }
        changed || (had_legacy && self.legacy == Legacy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrangement(panels: &Panels) -> Arrangement<PanelId> {
        panels.layout.borrow().arrangement().unwrap()
    }

    /// The panels laid out along the top of the body, left to right, with their widths.
    fn root(panels: &Panels) -> Vec<(PanelId, u16)> {
        let mut top: Vec<_> = arrangement(panels)
            .panels
            .iter()
            .filter(|placed| placed.rect.y == 0)
            .map(|placed| (placed.rect.x, placed.key, placed.rect.width))
            .collect();
        top.sort_unstable();
        top.into_iter().map(|(_, id, width)| (id, width)).collect()
    }

    fn root_members(panels: &Panels) -> Vec<PanelId> {
        root(panels).into_iter().map(|(id, _)| id).collect()
    }

    /// The panels under one another in the document's column, top to bottom.
    fn column_members(panels: &Panels) -> Vec<PanelId> {
        let arrangement = arrangement(panels);
        let review = arrangement.panel(&PanelId::Review).unwrap().rect;
        let mut column: Vec<_> = arrangement
            .panels
            .iter()
            .filter(|placed| placed.rect.x == review.x && placed.rect.width == review.width)
            .map(|placed| (placed.rect.y, placed.key))
            .collect();
        column.sort_unstable();
        column.into_iter().map(|(_, id)| id).collect()
    }

    #[test]
    fn file_panel_follows_width_until_the_user_chooses() {
        let mut panels = Panels::default();
        assert!(panels.sync(FILES_AUTO_BODY, 30).files);
        assert!(!panels.sync(FILES_AUTO_BODY - 1, 30).files);
        // Opened by the user, it shows down to its minimum body width.
        assert!(panels.toggle_files());
        assert!(panels.sync(FILES_MIN_BODY, 30).files);
        assert!(!panels.sync(FILES_MIN_BODY - 1, 30).files);
        // Closed, it stays closed when wide.
        panels.sync(200, 30);
        assert!(!panels.toggle_files());
        assert!(!panels.sync(200, 30).files);
        // Tiny bodies show the document alone without chrome.
        let plan = Panels::default().sync(MIN_BORDERED_WIDTH - 1, 30);
        assert!(!plan.bordered && !plan.files);
        let plan = Panels::default().sync(200, MIN_BORDERED_HEIGHT - 1);
        assert!(!plan.bordered && !plan.files);
    }

    #[test]
    fn side_panels_move_under_the_document_when_narrow() {
        let mut panels = Panels::default();
        assert_eq!(panels.sync(200, 40).threads, SidePlacement::Hidden);
        panels.toggle_threads();
        assert_eq!(panels.sync(200, 40).threads, SidePlacement::Right);
        assert_eq!(
            root_members(&panels),
            [PanelId::Files, PanelId::Review, PanelId::Threads]
        );
        assert_eq!(panels.sync(120, 40).threads, SidePlacement::Bottom);
        assert_eq!(column_members(&panels), [PanelId::Review, PanelId::Threads]);
        panels.toggle_guide();
        // The guide stays to the right down to its own width.
        let plan = panels.sync(120, 40);
        assert_eq!(plan.guide, SidePlacement::Right);
        assert_eq!(plan.threads, SidePlacement::Bottom);
        let plan = panels.sync(90, 40);
        assert_eq!(plan.guide, SidePlacement::Bottom);
        assert_eq!(
            column_members(&panels),
            [PanelId::Review, PanelId::Guide, PanelId::Threads]
        );
        // The user's arrangement is unchanged: wide again, both are back to the right.
        let plan = panels.sync(200, 40);
        assert_eq!(
            (plan.guide, plan.threads),
            (SidePlacement::Right, SidePlacement::Right)
        );
    }

    #[test]
    fn beside_the_guide_the_file_panel_gives_way_first() {
        let mut panels = Panels::default();
        panels.toggle_guide();
        let plan = panels.sync(110, 40);
        assert!(plan.files && plan.guide == SidePlacement::Right);
        // Too narrow for the file panel, the document and the guide at their minimums: the
        // file panel goes first.
        let width = FILES_MIN_WIDTH + REVIEW_MIN_WIDTH + GUIDE_MIN_WIDTH - 1;
        panels.toggle_files();
        let plan = panels.sync(width.max(FILES_MIN_BODY), 40);
        assert!(!plan.files, "{plan:?}");
        assert_eq!(plan.guide, SidePlacement::Bottom);
    }

    #[test]
    fn panels_are_rearranged_and_the_arrangement_is_saved() {
        let mut panels = Panels::default();
        panels.toggle_threads();
        panels.toggle_guide();
        panels.sync(200, 40);
        // Stack the threads behind the guide's tab, and dock the file panel at the right.
        let layout = panels.layout.get_mut();
        layout
            .move_panel(&PanelId::Threads, &Target::Stack(PanelId::Guide))
            .unwrap();
        layout
            .move_panel(&PanelId::Files, &Target::Root(Direction::Right))
            .unwrap();
        panels.sync(200, 40);
        let members = root_members(&panels);
        assert_eq!(members.first(), Some(&PanelId::Review));
        assert_eq!(members.last(), Some(&PanelId::Files));
        let state = panels.state();
        let mut restored = Panels::restore(&state);
        restored.sync(200, 40);
        assert_eq!(root_members(&restored), members);
        assert_eq!(restored.layout.borrow().stack_of(&PanelId::Guide).len(), 2);
        assert_eq!(restored.state(), state);
    }

    #[test]
    fn a_moved_panel_still_moves_under_the_document_when_narrow() {
        let mut panels = Panels::default();
        panels.toggle_threads();
        panels.toggle_guide();
        panels.sync(180, 42);
        let layout = panels.layout.get_mut();
        layout
            .move_panel(&PanelId::Threads, &Target::Stack(PanelId::Files))
            .unwrap();
        layout
            .move_panel(
                &PanelId::Threads,
                &Target::Edge {
                    of: PanelId::Guide,
                    side: Direction::Down,
                },
            )
            .unwrap();
        panels.sync(180, 42);
        assert_eq!(panels.placement(PanelId::Threads), SidePlacement::Right);
        let plan = panels.sync(140, 42);
        assert_eq!(
            plan.threads,
            SidePlacement::Bottom,
            "{:?}",
            arrangement(&panels)
        );
    }

    #[test]
    fn keyboard_resizing_keeps_the_document_minimum() {
        let mut panels = Panels::default();
        panels.sync(120, 30);
        let before = root(&panels)[0].1;
        assert!(panels.resize_files(10));
        panels.sync(120, 30);
        assert_eq!(root(&panels)[0].1, before + 10);
        assert!(panels.resize_files(200));
        panels.sync(120, 30);
        assert_eq!(root(&panels)[1], (PanelId::Review, REVIEW_MIN_WIDTH));
        assert!(!panels.resize_files(1), "the document keeps its minimum");
        assert!(panels.resize_files(-200));
        panels.sync(120, 30);
        assert_eq!(root(&panels)[0], (PanelId::Files, FILES_MIN_WIDTH));
        assert!(panels.reset_size(PanelId::Files));
    }

    #[test]
    fn window_commands_run_on_the_layout() {
        let mut panels = Panels::default();
        panels.toggle_threads();
        panels.sync(200, 40);
        let (outcome, persist) = panels.command(PanelId::Threads, Command::Minimize, None);
        assert_eq!(outcome, CommandOutcome::Minimized(true));
        assert!(persist);
        assert_eq!(panels.shape(PanelId::Threads), Shape::Strip);
        let (outcome, _) = panels.command(PanelId::Threads, Command::Maximize, None);
        assert_eq!(outcome, CommandOutcome::Maximized(true));
        assert_eq!(panels.maximized(), Some(PanelId::Threads));
        assert!(panels.restore_maximized());
        let (outcome, _) = panels.command(PanelId::Review, Command::Close, None);
        assert_eq!(outcome, CommandOutcome::Refused(PanelRefusal::NotClosable));
        let (outcome, persist) = panels.command(PanelId::Threads, Command::Close, None);
        assert_eq!(outcome, CommandOutcome::Closed);
        assert!(persist && !panels.threads_open());
        // Opened again, it comes back where it was.
        panels.toggle_threads();
        panels.sync(200, 40);
        assert_eq!(panels.placement(PanelId::Threads), SidePlacement::Right);
    }

    #[test]
    fn the_guide_fits_where_the_body_has_room_for_it() {
        let mut panels = Panels::default();
        panels.sync(200, 40);
        assert!(panels.guide_fits());
        assert!(!panels.guide_open(), "probing does not open it");
        panels.sync(30, 10);
        assert!(!panels.guide_fits());
        panels.sync(90, 40);
        assert!(panels.guide_fits());
    }

    fn assistant(per_review: bool) -> AssistantMember {
        AssistantMember {
            right_share: None,
            bottom_share: None,
            width: DockLength::Cells(50),
            height: DockLength::Percent(40),
            per_review,
        }
    }

    #[test]
    fn the_assistant_has_its_column_or_moves_under_the_document() {
        let mut panels = Panels::default();
        panels.set_assistant(Some(assistant(false)));
        let plan = panels.sync(200, 40);
        assert_eq!(plan.assistant, SidePlacement::Right);
        assert_eq!(root(&panels).last(), Some(&(PanelId::Assistant, 50)));
        let plan = panels.sync(ASSISTANT_RIGHT_BODY - 1, 40);
        assert_eq!(plan.assistant, SidePlacement::Bottom);
        panels.set_assistant(None);
        assert_eq!(panels.sync(200, 40).assistant, SidePlacement::Hidden);
    }

    #[test]
    fn the_assistant_takes_the_apps_size_or_keeps_its_own_with_the_review() {
        let mut panels = Panels::default();
        panels.set_assistant(Some(AssistantMember {
            width: DockLength::Percent(30),
            ..assistant(false)
        }));
        panels.sync(200, 40);
        assert!(panels.resize(PanelId::Assistant, 10));
        let Some(AssistantSize::Right(share)) = panels.take_assistant_size() else {
            panic!("the app keeps the size");
        };
        panels.set_assistant(Some(AssistantMember {
            right_share: Some(share),
            width: DockLength::Percent(30),
            ..assistant(false)
        }));
        panels.sync(200, 40);
        assert_eq!(panels.take_assistant_size(), None);

        let mut panels = Panels::default();
        panels.set_assistant(Some(AssistantMember {
            width: DockLength::Percent(30),
            ..assistant(true)
        }));
        panels.sync(200, 40);
        assert!(panels.resize(PanelId::Assistant, 10));
        assert_eq!(panels.take_assistant_size(), None, "kept with the review");
        let share = panels.share(PanelId::Assistant, true);
        assert!(share.is_some());
        let restored = Panels::restore(&panels.state());
        assert_eq!(restored.share(PanelId::Assistant, true), share);
    }

    #[test]
    fn the_assistant_is_a_panel_like_the_others() {
        let mut panels = Panels::default();
        panels.set_assistant(Some(assistant(false)));
        panels.sync(200, 40);
        // Minimized, maximized, stacked and closed through the layout.
        let (outcome, _) = panels.command(PanelId::Assistant, Command::Minimize, None);
        assert_eq!(outcome, CommandOutcome::Minimized(true));
        assert_eq!(panels.shape(PanelId::Assistant), Shape::Strip);
        let (outcome, _) = panels.command(PanelId::Assistant, Command::Maximize, None);
        assert_eq!(outcome, CommandOutcome::Maximized(true));
        assert_eq!(panels.maximized(), Some(PanelId::Assistant));
        assert!(panels.restore_maximized());
        panels
            .layout
            .get_mut()
            .move_panel(&PanelId::Assistant, &Target::Stack(PanelId::Files))
            .unwrap();
        panels.sync(200, 40);
        assert_eq!(
            panels.layout.borrow().stack_of(&PanelId::Files),
            [PanelId::Files, PanelId::Assistant]
        );
        panels.layout.get_mut().close(&PanelId::Assistant).unwrap();
        let changes = panels.take_changes();
        assert!(changes.assistant_close, "closing it is the app's");
        assert!(panels.shown(PanelId::Assistant));
        // With the keyboard, it is the panel a tiny body shows.
        panels.set_assistant_focused(true);
        panels.focus(PanelId::Assistant);
        panels.sync(MIN_BORDERED_WIDTH - 1, 30);
        assert!(panels.shown(PanelId::Assistant) && !panels.shown(PanelId::Review));
        panels.set_assistant_focused(false);
        panels.focus(PanelId::Review);
        panels.sync(MIN_BORDERED_WIDTH - 1, 30);
        assert!(panels.shown(PanelId::Review) && !panels.shown(PanelId::Assistant));
    }

    #[test]
    fn shares_round_trip_cells_at_every_terminal_width() {
        for total in 1..=400 {
            for cells in 0..=total {
                assert_eq!(cells_of(share_of(cells, total), total), cells);
            }
        }
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    fn width_of(panels: &Panels, id: PanelId) -> u16 {
        panels
            .layout
            .borrow()
            .arrangement()
            .unwrap()
            .panel(&id)
            .unwrap()
            .rect
            .width
    }

    #[test]
    fn schema_1_shares_and_minimized_flags_load_into_the_layout() {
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
        assert_eq!(panels.share(PanelId::Threads, false), Some(3_000));
        assert!(panels.threads_open() && !panels.guide_open());
        assert!(panels.layout.borrow().is_minimized(&PanelId::Files));
        assert!(panels.layout.borrow().is_kept_shown(&PanelId::Files));
        // Saved again: schema 3, the layout's save.
        let v3 = panels.state();
        assert_eq!(v3.file_panel_share, None);
        assert_eq!(v3.file_panel_minimized, None);
        assert_eq!(v3.layout, None);
        let save: PanelSave<PanelId> =
            serde_json::from_value(v3.panel_save.clone().expect("a save")).unwrap();
        assert_eq!(save.snapshot.minimized, [PanelId::Files]);
        assert_eq!(save.snapshot.closed, [PanelId::Guide]);
        let mut restored = Panels::restore(&v3);
        assert_eq!(restored.state(), v3);
        // Only the threads are open on the right: the right column is as wide as they were.
        restored.sync(200, 40);
        assert!(
            (cells_of(1_000, 200) - 1..=cells_of(1_000, 200) + 1)
                .contains(&width_of(&restored, PanelId::Threads))
        );
    }

    #[test]
    fn schema_2_snapshots_of_places_load_into_the_layout() {
        let snapshot = PanelSnapshot {
            root: row([
                panel("Files").size(Size::share(3_000)),
                column([
                    panel("Review").fill(),
                    panel("GuideBottom").size(Size::share(2_500)),
                ])
                .fill(),
                column([
                    panel("GuideRight").size(Size::percent(60)),
                    panel("ThreadsUnderGuide").fill(),
                ])
                .size(Size::share(3_500)),
            ])
            .node()
            .clone(),
            minimized: vec!["GuideRight", "GuideBottom"],
            closed: Vec::new(),
            maximized: None,
            focus: None,
        };
        let v2 = ReviewPanelState {
            file_panel_visible: Some(false),
            guide_panel_visible: Some(true),
            layout: serde_json::to_value(snapshot).ok(),
            ..ReviewPanelState::default()
        };
        let panels = Panels::restore(&v2);
        assert!(panels.guide_open());
        assert!(panels.layout.borrow().is_closed(&PanelId::Files));
        assert_eq!(panels.share(PanelId::Files, true), Some(3_000));
        assert_eq!(panels.share(PanelId::Guide, false), Some(2_500));
        assert!(panels.layout.borrow().is_minimized(&PanelId::Guide));
    }

    #[test]
    fn an_unreadable_save_falls_back_to_the_default_layout() {
        let state = ReviewPanelState {
            panel_save: Some(serde_json::json!({"nonsense": true})),
            ..ReviewPanelState::default()
        };
        let mut panels = Panels::restore(&state);
        let plan = panels.sync(200, 40);
        assert!(plan.files && plan.threads == SidePlacement::Hidden);
    }
}
