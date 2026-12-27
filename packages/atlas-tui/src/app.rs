//! The Atlas application: every session on one zoomable plane of nested frames.
//!
//! Each frame of the render loop:
//!
//! 1. The world lays out again when the graph or the view changed, and the frame stack takes
//!    the layout's frames (one per panel, nested through their transforms).
//! 2. The snap's lock follows the snapped panel's morphing rectangle, and the stack re-roots
//!    the camera into whatever frame it is now in.
//! 3. The frames the camera (and its flight target) sees are flattened into anchor
//!    coordinates; the residency planner assigns each node a band and a data tier, and the
//!    coordinator's commands go to the host (window follows become panel feeds).
//! 4. The plane paints every node at its band through [`crate::bands::faded_band_content`], zones
//!    behind, connectors between, and the snapped panel's subtree on top.
//! 5. Inline child slots are measured from the transcript rows just painted.
//!
//! Input: typing goes to the selected session's composer at any zoom (with a floating
//! composer strip when its band draws none); plane navigation uses the keys of the
//! `atlas.plane` keymap scope (modifier chords, Esc, and `/` while the composer is empty); the
//! mouse selects, snaps, drags titles (pinning), resizes edges, pans the background, scrolls
//! transcripts and zooms elsewhere.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bcode_atlas::coordinator::{Command, Completion};
use bcode_atlas::graph::WorldUpdate;
use bcode_atlas::layout::INLINE_SLOT_ASPECT;
use bcode_atlas::plugins::{PluginCompletion, PluginTask, PluginTaskInput};
use bcode_atlas_models::plugin::PanelDecoration;
use bcode_atlas_models::{
    ChildPlacementPolicy, DataTier, DetailBand, FrameId as AtlasFrame, NodeId, PinnedPlacement,
    PluginNodeKey, Point as ModelPoint, Rect as ModelRect, Size as ModelSize,
};
use bcode_plugin_models::notification::PluginNotificationSnapshot;
use bcode_plugin_models::tui_visual::SerializedTuiRow;
use bcode_session_models::{SessionDiscoveryScope, SessionId, SessionSummary};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::blend::CellBlend;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::selection::{
    SelectionAffinity, SelectionAutoScrollRequest, SelectionController, SelectionOutcome,
    SelectionScene, SelectionScopeId, SelectionScrollAxis, SelectionScrollDirection,
};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{
    ActivityClock, Connector, ConnectorInk, EditOutcome, EditResponse, FrameId, FrameStack,
    FrameStackConfig, FrameView, Heading, ItemBounds, ItemContent, ItemEmphasis, ItemId, LiveInput,
    OverviewConfig, Plane, PlaneCamera, PlaneConfig, PlaneController, PlaneEditor,
    PlaneEditorConfig, PlaneEditorStyles, PlaneIndex, PlaneInputContext, PlaneItem, PlaneItems,
    PlaneMotion, PlaneOptions, PlaneOutcome, PlanePaint, PlaneState, PlaneStyles, ResizeConfig,
    WorldBounds, WorldRect, WorldTransform, Zone, ZoomControl, ZoomLimits,
};
use bmux_tui_components::virtual_list::{ItemOrder, LogicalSelection, LogicalSelectionEndpoint};

use crate::bands::live::LiveBand;
use crate::bands::live::widgets::Faded;
use crate::bands::{
    self, AdapterVisual, BandData, Cached, ChildRef, Motion, PluginData, SessionData,
};
use crate::feed::{FeedCommand, FeedUpdate};
use crate::keymap::{Action, AtlasKeymap, DOCK_SCOPE, PANEL_SCOPE, PLANE_SCOPE};
use crate::overlay::{Overlay, SearchHit, Setting};
use crate::panel::{Dispatch, Effect, PanelId, SessionPanel};
use crate::snap::{Snap, viewport_shaped};
use crate::theme::AtlasTheme;
use crate::visuals::{VisualRequest, Visuals};
use crate::world::{DrawnZone, ROOT, Relayout, World};

/// Where daemon work runs: the client runtime in production, a recorder in tests.
pub trait Host {
    /// Run `dispatch` for `panel`; its settlement comes back as [`AppMessage::Settled`].
    fn dispatch(&self, panel: PanelId, dispatch: Dispatch);
    /// Send `command` to `panel`'s feed. Only a live follow pages or trims; a request for older
    /// history is always answered ([`FeedUpdate::PageSettled`]).
    fn feed(&self, panel: PanelId, command: FeedCommand);
    /// Start following `session` for `panel`: `live` for the selected panel (a pageable
    /// window with its composer state), otherwise a condensed window.
    fn follow(&self, panel: PanelId, session: SessionId, live: bool);
    /// Stop following `panel`'s session.
    fn unfollow(&self, panel: PanelId);
    /// Run coordinator commands (other than window follows); completions come back as
    /// [`AppMessage::Completion`].
    fn submit(&self, commands: Vec<Command>);
    /// Run plugin tasks; completions come back as [`AppMessage::Plugin`].
    fn plugin_tasks(&self, tasks: Vec<PluginTask>);
    /// Render a plugin node's rich visual; the answer comes back as [`AppMessage::Visual`].
    fn render_visual(&self, request: VisualRequest);
    /// Put `text` on the clipboard (see [`crate::copy`]); how it ended comes back as
    /// [`AppMessage::Copied`].
    fn copy(&self, text: String);
    /// Search every session of the discovery `scope` for `text` (title or working
    /// directory), at most `limit` rows; the answer comes back as
    /// [`AppMessage::SearchResults`] with `serial`.
    fn search_sessions(
        &self,
        serial: u64,
        scope: SessionDiscoveryScope,
        text: String,
        limit: usize,
    );
    /// Read `session`'s summary (a bounded, read-only lookup); the answer comes back as
    /// [`AppMessage::Resolved`].
    fn resolve_session(&self, session: SessionId);
}

/// What the client runtime reports to the application.
#[derive(Debug)]
pub enum AppMessage {
    /// A panel's feed reported.
    Feed {
        /// The panel.
        panel: PanelId,
        /// What it reported.
        update: FeedUpdate,
    },
    /// A panel's action finished.
    Settled {
        /// The panel.
        panel: PanelId,
        /// What the user asked for.
        label: &'static str,
        /// The request it answered ([`Dispatch::request`]).
        request: Option<String>,
        /// Why it failed, when it did.
        error: Option<String>,
    },
    /// A coordinator command completed.
    Completion(Box<Completion>),
    /// A plugin task completed.
    Plugin(Box<PluginCompletion>),
    /// Plugin providers and their changes, pushed by the daemon.
    PluginNotifications(Box<PluginNotificationSnapshot>),
    /// The plugin notification subscription ended; the next snapshot resynchronizes.
    PluginNotificationsLost,
    /// A session search answered.
    SearchResults {
        /// The search it answers ([`Host::search_sessions`]).
        serial: u64,
        /// Matching sessions, or why the search failed.
        result: Result<Vec<SessionSummary>, String>,
    },
    /// A copy finished ([`Host::copy`]).
    Copied(crate::copy::Copied),
    /// A session summary lookup answered.
    Resolved {
        /// The session looked up.
        session: SessionId,
        /// Its summary, or why it could not be read.
        result: Result<Box<SessionSummary>, String>,
    },
    /// A plugin node's visual adapter answered.
    Visual {
        /// The node.
        node: PluginNodeKey,
        /// The revision rendered.
        revision: u64,
        /// Its validated rows, or why the render failed.
        result: Result<Vec<SerializedTuiRow>, String>,
    },
}

/// What handling an input or message asks of the runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Draw again.
    pub redraw: bool,
    /// Leave Atlas.
    pub quit: bool,
    /// When the next animation frame is due.
    pub next_frame: Option<Instant>,
}

impl Outcome {
    const REDRAW: Self = Self {
        redraw: true,
        quit: false,
        next_frame: None,
    };

    fn merge(self, other: Self) -> Self {
        Self {
            redraw: self.redraw || other.redraw,
            quit: self.quit || other.quit,
            next_frame: match (self.next_frame, other.next_frame) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    const fn animate(next_frame: Option<Instant>) -> Self {
        Self {
            redraw: true,
            quit: false,
            next_frame,
        }
    }
}

/// Time between animation frames.
pub const FRAME: Duration = Duration::from_millis(16);
/// Rows a wheel notch scrolls a transcript.
const WHEEL_ROWS: i64 = 3;
/// Hit-region prefix of the plane.
const HIT_PREFIX: &str = "atlas.plane";

/// One node drawn this frame.
#[derive(Debug, Clone)]
struct Entry {
    node: NodeId,
    frame: FrameId,
    /// Its drawn rectangle, in anchor coordinates.
    rect: WorldRect,
    /// Its band, after falling back to what resident data supports.
    band: DetailBand,
    /// Screen cells per panel cell.
    zoom: f64,
    /// The crossfade drawn over it, while one runs.
    fade: Option<CellBlend>,
    /// Whether it is drawn larger than [`MAX_CONTENT_CELLS`] on a side, so its content is not
    /// laid out (see [`MAX_CONTENT_CELLS`]).
    oversized: bool,
}

/// The longest side, in screen cells, at which a panel's content is laid out and painted.
///
/// Band content is laid out at the size it is drawn, so its cost grows with that size: zoomed
/// far into a panel (or passing through one during a flight) it would be millions of cells.
/// Larger panels draw their frame alone; at `Condensed` they keep the child slots measured
/// before.
pub const MAX_CONTENT_CELLS: f64 = 2_048.0;

/// Cells kept around the viewport when an oversized rectangle is cut down to what is visible.
const CLAMP_MARGIN_CELLS: f64 = 8.0;

/// `rect` cut down to `view` grown by `margin` on every side, when it is larger than
/// [`MAX_CONTENT_CELLS`] at `zoom` (screen cells per unit).
///
/// Every edge within the margin stays where it is, and the others move to just outside the
/// viewport, so what is drawn (fill, frame) is unchanged. BMUX paints an item only where it
/// meets the viewport, so this is no longer about painting cost: it keeps the screen geometry
/// the plane derives from these rectangles (cell offsets, centred zone labels, the spatial index)
/// near the viewport, far from where `f64` cells saturate when zoomed deep into a tree.
fn clamp_to_view(rect: WorldRect, view: WorldBounds, zoom: f64) -> WorldRect {
    if rect.width.max(rect.height) * zoom <= MAX_CONTENT_CELLS || zoom.is_nan() || zoom <= 0.0 {
        return rect;
    }
    let margin = CLAMP_MARGIN_CELLS / zoom;
    let left = rect.x.max(view.min_x - margin);
    let top = rect.y.max(view.min_y - margin);
    let right = rect.right().min(view.max_x + margin);
    let bottom = rect.bottom().min(view.max_y + margin);
    if right <= left || bottom <= top {
        return rect;
    }
    WorldRect::new(left, top, right - left, bottom - top)
}

/// What a drawn item shows, compared frame to frame: a change starts a crossfade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    band: DetailBand,
    tier: DataTier,
    window: bool,
}

/// How long a crossfade runs.
const FADE: Duration = Duration::from_millis(220);
/// How far toward the background a crossfade starts.
const FADE_START: f64 = 0.6;

/// What a press grabbed for authoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grab {
    /// A panel's title row: the panel moves (and is pinned).
    Title,
    /// A resize handle.
    Handle,
}

/// The nodes as plane items.
struct Board<'a> {
    entries: &'a BTreeMap<ItemId, Entry>,
    world: &'a World,
    panels: &'a BTreeMap<PanelId, SessionPanel>,
    decorations: BTreeMap<SessionId, Vec<(&'a str, &'a PanelDecoration)>>,
    children: BTreeMap<SessionId, Vec<ChildRef<'a>>>,
    visuals: &'a Visuals,
    theme: &'a AtlasTheme,
    keymap: &'a AtlasKeymap,
    motion: Motion,
}

impl Board<'_> {
    fn panel(&self, node: &NodeId) -> Option<&SessionPanel> {
        self.world
            .ids
            .get(node)
            .and_then(|id| self.panels.get(&PanelId(id)))
    }

    /// The tier the plan wants for `node` (what its bands show as loading).
    fn wanted(&self, node: &NodeId) -> DataTier {
        self.world
            .plan
            .nodes
            .get(node)
            .map_or(DataTier::Catalog, |plan| plan.wanted)
    }

    /// What `node`'s bands draw, from the graph's cached tiers and its followed window.
    fn data<'b>(&'b self, node: &'b NodeId) -> Option<BandData<'b>> {
        match node {
            NodeId::Session(id) => {
                let wanted = self.wanted(node);
                let session = self.world.graph.session(*id).map_or_else(
                    || SessionData::empty(*id, wanted),
                    |session| SessionData::from_node(session, wanted),
                );
                let panel = self.panel(node);
                let view = panel.and_then(|panel| panel.snapshot.as_deref());
                // A window that failed to attach is not loading: it shows why instead.
                let failed = panel
                    .filter(|panel| panel.snapshot.is_none())
                    .and_then(|panel| panel.failed.as_deref());
                let session = session
                    .with_view(Cached::of(
                        view,
                        wanted >= DataTier::Window && failed.is_none(),
                    ))
                    .with_issue(failed)
                    .with_decorations(self.decorations.get(id).map_or(&[][..], Vec::as_slice))
                    .with_children(self.children.get(id).map_or(&[][..], Vec::as_slice));
                Some(BandData::session(session, self.theme, self.motion))
            }
            NodeId::Plugin(key) => {
                let plugin = self.world.graph.plugin_node(key)?;
                Some(BandData::plugin(
                    PluginData {
                        key,
                        node: plugin,
                        adapter: self.visuals.visual(key),
                    },
                    self.theme,
                    self.motion,
                ))
            }
            NodeId::Zone(_) => None,
        }
    }

    fn title(&self, node: &NodeId) -> String {
        match node {
            NodeId::Session(id) => self
                .world
                .graph
                .session(*id)
                .and_then(|session| session.summary.title().map(str::to_owned))
                .or_else(|| {
                    self.panel(node)
                        .and_then(|panel| panel.snapshot.as_ref())
                        .and_then(|snapshot| snapshot.title.clone())
                })
                .unwrap_or_else(|| short_id(&id.to_string())),
            NodeId::Plugin(key) => self.world.graph.plugin_node(key).map_or_else(
                || key.key.clone(),
                |plugin| plugin.presentation.title.clone(),
            ),
            NodeId::Zone(zone) => zone.leaf().unwrap_or("all").to_owned(),
        }
    }
}

/// The first eight characters of an id.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

impl PlaneItems for Board<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let entry = self.entries.get(&id)?;
        let mut item = PlaneItem::new(id, entry.rect, self.title(&entry.node));
        if let Some(data) = self.data(&entry.node) {
            item.tone = bands::point_tone(&data);
        }
        // Panels stay plain: an emphasised item is drawn over the others, and a panel's
        // nested panels must stay on top of it. The selection shows through `focused`.
        item.emphasis = ItemEmphasis::default();
        Some(item)
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let entry = self.entries.get(&id)?;
        if entry.band == DetailBand::Point || entry.oversized {
            return None;
        }
        if entry.band == DetailBand::Live
            && let Some(panel) = self
                .panel(&entry.node)
                .filter(|panel| panel.snapshot.is_some())
        {
            let band = LiveBand {
                panel,
                theme: self.theme,
                keymap: self.keymap,
                composer: true,
                transcript: true,
            };
            let content = match entry.fade {
                Some(blend) => ItemContent::component(Faded { child: band, blend }),
                None => ItemContent::component(band),
            };
            return Some(content.framed(false));
        }
        let data = self.data(&entry.node)?;
        Some(bands::faded_band_content(entry.band, &data, entry.fade))
    }
}

/// The blend of a crossfade `share` of the way toward the background.
const fn fade_blend(share: f64, styles: &PlaneStyles, theme: &AtlasTheme) -> CellBlend {
    CellBlend::new()
        .fade(share)
        .over(Some(styles.palette.surface), theme.text.fg)
        .fallback(Modifier::DIM)
}

/// The band a node is drawn at: `Live` needs its followed window (and draws as `Condensed`
/// until it arrives); every other band draws from whatever is resident.
const fn drawable(band: DetailBand, window: bool) -> DetailBand {
    match band {
        DetailBand::Live if !window => DetailBand::Condensed,
        band => band,
    }
}

/// The board over the parts of the application it reads (borrowed apart from the camera and
/// input state the paint and routing change).
fn board<'a>(
    entries: &'a BTreeMap<ItemId, Entry>,
    world: &'a World,
    panels: &'a BTreeMap<PanelId, SessionPanel>,
    visuals: &'a Visuals,
    theme: &'a AtlasTheme,
    keymap: &'a AtlasKeymap,
    motion: Motion,
) -> Board<'a> {
    let mut decorations = BTreeMap::new();
    let mut children = BTreeMap::new();
    for entry in entries.values() {
        if let Some(session) = entry.node.session_id() {
            let found = world.plugins.decorations(session);
            if !found.is_empty() {
                decorations.insert(session, found);
            }
            if entry.band >= DetailBand::Condensed {
                let refs: Vec<ChildRef<'a>> = world
                    .graph
                    .children_of(session)
                    .into_iter()
                    .filter_map(|child| world.graph.session(child))
                    .map(|child| ChildRef {
                        data: SessionData::from_node(child, DataTier::Glance),
                        anchor: child.spawn_anchor,
                    })
                    .collect();
                if !refs.is_empty() {
                    children.insert(session, refs);
                }
            }
        }
    }
    Board {
        entries,
        world,
        panels,
        decorations,
        children,
        visuals,
        theme,
        keymap,
        motion,
    }
}

/// A frame slower than this is logged with where its time went.
const SLOW_FRAME: Duration = Duration::from_millis(50);

/// Work counters of an [`Atlas`]; regression checks bound these rather than wall-clock time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameWork {
    /// The world's counters.
    pub world: crate::world::WorkStats,
    /// Frames in the last frame-stack window.
    pub window_frames: usize,
    /// Items in the last plane index.
    pub indexed_items: usize,
    /// Whole-graph scans made to plan plugin tasks.
    pub plugin_graph_scans: u64,
    /// Where the last frame's time went (diagnostics only; checks never bound it).
    pub timings: FrameTimings,
}

/// Where one frame's time went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameTimings {
    /// Layout and frame sync, when either ran.
    pub layout: Duration,
    /// Snap, frame-stack update and windows.
    pub camera: Duration,
    /// Residency planning and command routing.
    pub plan: Duration,
    /// Plane entries and index.
    pub entries: Duration,
    /// Painting the plane.
    pub paint: Duration,
    /// Measuring inline child slots and painting chrome.
    pub after: Duration,
}

impl FrameTimings {
    /// The whole frame.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.layout + self.camera + self.plan + self.entries + self.paint + self.after
    }
}

/// The application.
pub struct Atlas<H> {
    host: H,
    world: World,
    panels: BTreeMap<PanelId, SessionPanel>,
    followed: BTreeSet<PanelId>,
    /// The followed panel whose window is the selected panel's live follow.
    live_follow: Option<PanelId>,
    selected: Option<NodeId>,
    pending_snap: Option<NodeId>,
    stack: FrameStack,
    plane: PlaneState,
    controller: PlaneController,
    editor: PlaneEditor,
    editing: bool,
    live: LiveInput,
    snap: Snap,
    painted: Option<PlanePaint>,
    index: PlaneIndex,
    window: Vec<FrameView>,
    target_window: Vec<FrameView>,
    entries: BTreeMap<ItemId, Entry>,
    zones: Vec<DrawnZone>,
    links: Vec<(ItemId, ItemId)>,
    preview: Option<(ItemId, WorldRect)>,
    overlay: Option<Overlay>,
    styles: PlaneStyles,
    theme: AtlasTheme,
    keymap: AtlasKeymap,
    epoch: Instant,
    now: Instant,
    viewport: Rect,
    state_path: Option<PathBuf>,
    fitted_zone: bool,
    /// The serial of the latest session search sent to the daemon.
    search_serial: u64,
    /// Sessions looked up for search (results and their ancestors), bounded.
    lookups: BTreeMap<SessionId, Lookup>,
    /// The search hit to fly to once its ancestors are known.
    awaiting: Option<SessionId>,
    /// A node to fly to (and snap) once it is laid out.
    pending_fly: Option<NodeId>,
    /// What Esc at the top framed, re-aimed as layout and viewport change until the camera is
    /// moved some other way.
    framing: Option<Framing>,
    notice: Option<String>,
    visuals: Visuals,
    /// What each drawn item showed last frame.
    shown: BTreeMap<ItemId, Shown>,
    /// Crossfades in progress, by start.
    fades: BTreeMap<ItemId, Instant>,
    /// Where each parent with measured child slots was drawn (its own coordinates) when they
    /// were measured.
    slot_origins: BTreeMap<FrameId, WorldRect>,
    /// Text selection in transcripts.
    selection: SelectionController,
    /// The selectable geometry of the last frame.
    scene: SelectionScene,
    /// The press a selection gesture armed, replayed as an ordinary click when it stays one.
    armed: Option<MouseEvent>,
    timings: FrameTimings,
    /// The transcript text selection, kept as logical endpoints so it extends through rows
    /// scrolled out of view.
    text_selection: Option<TextSelection>,
}

/// How often a selection drag resting at a transcript's edge scrolls it.
const AUTO_SCROLL_EVERY: Duration = Duration::from_millis(40);

/// A transcript text selection: logical endpoints (content id and source offset), which do
/// not depend on rows, so the selection survives scrolling and reaches rows not on screen.
#[derive(Debug, Clone)]
struct TextSelection {
    panel: PanelId,
    scope: SelectionScopeId,
    logical: LogicalSelection<String>,
    /// The pointer while the drag goes on.
    dragging: Option<Point>,
    /// Rows to scroll per step while the pointer rests at an edge (negative: up).
    scroll: i64,
    /// When it last scrolled.
    scrolled: Option<Instant>,
}

/// List order of a transcript's selectable contents (`{item}#t` or `{item}#{row}`): by item
/// position in the resident window, then row.
struct TranscriptOrder(BTreeMap<String, usize>);

impl TranscriptOrder {
    fn of(panel: &SessionPanel) -> Self {
        Self(panel.snapshot.as_ref().map_or_default(|snapshot| {
            snapshot
                .transcript
                .items
                .iter()
                .enumerate()
                .map(|(index, item)| (item.id.get().to_owned(), index))
                .collect()
        }))
    }

    fn rank(&self, content: &str) -> Option<(usize, u32)> {
        let (item, part) = content.rsplit_once('#')?;
        let index = *self.0.get(item)?;
        let part = if part == "t" {
            0
        } else {
            part.parse::<u32>().ok()?.saturating_add(1)
        };
        Some((index, part))
    }
}

impl ItemOrder<String> for TranscriptOrder {
    fn compare_items(&self, left: &String, right: &String) -> Option<std::cmp::Ordering> {
        Some(self.rank(left)?.cmp(&self.rank(right)?))
    }
}

/// The panel whose transcript registered selection scope `scope`.
fn transcript_panel(scope: &SelectionScopeId) -> Option<PanelId> {
    scope
        .as_str()
        .strip_prefix("atlas.transcript.")
        .and_then(|id| id.parse::<u64>().ok())
        .map(PanelId)
}

/// Rows per step an edge auto-scroll request asks for (negative: toward the top).
fn auto_scroll_rows(request: &SelectionAutoScrollRequest) -> i64 {
    if request.axis != SelectionScrollAxis::Vertical {
        return 0;
    }
    let rows = i64::from(request.intensity.max(1));
    match request.direction {
        SelectionScrollDirection::Backward => -rows,
        SelectionScrollDirection::Forward => rows,
    }
}

/// Rows a daemon session search asks for.
pub const SEARCH_LIMIT: usize = 24;
/// Search hits listed.
const SHOWN_HITS: usize = 12;
/// Ancestors walked above a search hit at most.
const MAX_ANCESTRY: usize = 16;
/// Session lookups kept for search at most.
const MAX_LOOKUPS: usize = 512;
/// Session lookups in flight at most.
const MAX_RESOLVING: usize = 8;

/// A session summary looked up for search.
#[derive(Debug, Clone, PartialEq)]
enum Lookup {
    Pending,
    Found(Box<SessionSummary>),
    Failed,
}

/// What an Esc at the top frames.
#[derive(Debug, Clone, PartialEq)]
enum FramingScope {
    /// The innermost zone holding a node.
    Zone(NodeId),
    /// The whole world.
    All,
}

/// An Esc framing in effect, and the target it last set (in anchor coordinates).
#[derive(Debug, Clone, PartialEq)]
struct Framing {
    scope: FramingScope,
    target: PlaneCamera,
}

/// Whether two cameras agree up to floating-point rounding (relative to their scale).
fn same_camera(a: PlaneCamera, b: PlaneCamera) -> bool {
    let close = |x: f64, y: f64, scale: f64| (x - y).abs() <= 1e-9 * scale.max(1.0);
    let span = 1.0 / a.zoom.min(b.zoom).max(f64::MIN_POSITIVE);
    close(a.zoom, b.zoom, a.zoom.abs().max(b.zoom.abs()))
        && close(a.x, b.x, a.x.abs().max(span))
        && close(a.y, b.y, a.y.abs().max(span))
}

impl<H: Host> Atlas<H> {
    /// A plane over `world` whose daemon work runs on `host`, at `now`.
    #[must_use]
    pub fn new(host: H, keymap: AtlasKeymap, world: World, now: Instant) -> Self {
        let config = PlaneConfig {
            zoom: ZoomLimits {
                min: 0.002,
                max: 60.0,
            },
            // Short moves converge exponentially; long dives through many nested levels zoom
            // at a steady, legible pace (about 22 000-fold per second) instead of jumping most
            // of the way in their first frame.
            motion: PlaneMotion {
                rate: 11.0,
                max_log_zoom_speed: Some(10.0),
                ..PlaneMotion::DEFAULT
            },
            ..PlaneConfig::DEFAULT
        };
        let editor = PlaneEditor::new(PlaneEditorConfig {
            move_items: true,
            connect: false,
            resize: Some(ResizeConfig {
                min_width: 12.0,
                min_height: 4.0,
                aspect: None,
                edges: true,
            }),
            ..PlaneEditorConfig::DEFAULT
        });
        Self {
            host,
            world,
            panels: BTreeMap::new(),
            followed: BTreeSet::new(),
            live_follow: None,
            selected: None,
            pending_snap: None,
            stack: FrameStack::new(
                FrameStackConfig::DEFAULT,
                FrameId(ROOT),
                WorldRect::new(0.0, 0.0, 120.0, 40.0),
            ),
            plane: PlaneState::new(config),
            controller: PlaneController::default(),
            editor,
            editing: false,
            live: LiveInput::default(),
            snap: Snap::default(),
            painted: None,
            index: PlaneIndex::new(64.0),
            window: Vec::new(),
            target_window: Vec::new(),
            entries: BTreeMap::new(),
            zones: Vec::new(),
            links: Vec::new(),
            preview: None,
            overlay: None,
            styles: PlaneStyles::default(),
            theme: AtlasTheme::default(),
            keymap,
            epoch: now,
            now,
            viewport: Rect::default(),
            state_path: None,
            fitted_zone: false,
            framing: None,
            search_serial: 0,
            lookups: BTreeMap::new(),
            awaiting: None,
            pending_fly: None,
            notice: None,
            visuals: Visuals::new(),
            shown: BTreeMap::new(),
            fades: BTreeMap::new(),
            slot_origins: BTreeMap::new(),
            selection: SelectionController::new(),
            scene: SelectionScene::default(),
            armed: None,
            timings: FrameTimings::default(),
            text_selection: None,
        }
    }

    /// Save view state (pins, sizes, named views) to `path` after each change.
    #[must_use]
    pub fn with_state_path(mut self, path: Option<PathBuf>) -> Self {
        self.state_path = path;
        self
    }

    /// Open `session` (with its catalog row when known): select it and snap to it at once as
    /// soon as it is laid out.
    pub fn open(&mut self, session: SessionId, summary: Option<SessionSummary>) -> PanelId {
        if let Some(summary) = summary {
            self.world.apply(WorldUpdate::Known(Box::new(summary)));
        }
        let node = NodeId::Session(session);
        self.selected = Some(node.clone());
        self.pending_snap = Some(node);
        self.ensure_panel(session)
    }

    /// The host daemon work runs on.
    #[must_use]
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// The world.
    #[must_use]
    pub const fn world(&self) -> &World {
        &self.world
    }

    /// The world, to change it (tests and the runtime apply data directly).
    pub const fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// The panel `id`.
    #[must_use]
    pub fn panel(&self, id: PanelId) -> Option<&SessionPanel> {
        self.panels.get(&id)
    }

    /// The panel `id`, mutably.
    pub fn panel_mut(&mut self, id: PanelId) -> Option<&mut SessionPanel> {
        self.panels.get_mut(&id)
    }

    /// The panel of `session`, when it has one.
    #[must_use]
    pub fn panel_of(&self, session: SessionId) -> Option<PanelId> {
        self.world
            .ids
            .get(&NodeId::Session(session))
            .map(PanelId)
            .filter(|id| self.panels.contains_key(id))
    }

    /// The selected node.
    #[must_use]
    pub const fn selected(&self) -> Option<&NodeId> {
        self.selected.as_ref()
    }

    /// The snapped node (flying there or arrived).
    #[must_use]
    pub fn snapped(&self) -> Option<&NodeId> {
        self.snap
            .snapped()
            .and_then(|frame| self.world.ids.node(frame.0))
    }

    /// What the last paint reported.
    #[must_use]
    pub const fn painted(&self) -> Option<&PlanePaint> {
        self.painted.as_ref()
    }

    /// The plane's camera state.
    #[must_use]
    pub const fn plane(&self) -> &PlaneState {
        &self.plane
    }

    /// The frame stack.
    #[must_use]
    pub const fn stack(&self) -> &FrameStack {
        &self.stack
    }

    /// The band `node` was drawn at in the last frame.
    #[must_use]
    pub fn drawn_band(&self, node: &NodeId) -> Option<DetailBand> {
        self.entries
            .values()
            .find(|entry| entry.node == *node)
            .map(|entry| entry.band)
    }

    /// The rectangle `node` was drawn at in the last frame, in screen cells: `(x, y, width,
    /// height)`.
    #[must_use]
    pub fn drawn_rect(&self, node: &NodeId) -> Option<(f64, f64, f64, f64)> {
        let entry = self.entries.values().find(|entry| entry.node == *node)?;
        let (x, y) = self.plane.to_screen(entry.rect.x, entry.rect.y);
        let (right, bottom) = self
            .plane
            .to_screen(entry.rect.right(), entry.rect.bottom());
        Some((x, y, right - x, bottom - y))
    }

    /// Work counters: the world's, and what the last frame indexed.
    #[must_use]
    pub const fn work(&self) -> FrameWork {
        FrameWork {
            world: self.world.stats,
            window_frames: self.window.len(),
            indexed_items: self.index.len(),
            plugin_graph_scans: self.world.plugins.graph_scans(),
            timings: self.timings,
        }
    }

    /// The screen rectangle `(x, y, width, height)` of the innermost zone holding `node`, as
    /// last painted.
    #[cfg(test)]
    pub(crate) fn drawn_zone(&self, node: &NodeId) -> Option<(f64, f64, f64, f64)> {
        let rect = self.zone_rect(node)?;
        let (x, y) = self.plane.to_screen(rect.x, rect.y);
        let (right, bottom) = self.plane.to_screen(rect.right(), rect.bottom());
        Some((x, y, right - x, bottom - y))
    }

    /// The open overlay (search or view settings).
    #[must_use]
    pub const fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    fn motion(&self) -> Motion {
        Motion {
            clock: ActivityClock::default(),
            since: self.epoch,
            now: self.now,
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.now.saturating_duration_since(self.epoch).as_millis()).unwrap_or(0)
    }

    fn wall_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }

    fn ensure_panel(&mut self, session: SessionId) -> PanelId {
        let id = self.world.ids.panel(session);
        self.panels
            .entry(id)
            .or_insert_with(|| SessionPanel::new(id, session));
        id
    }

    fn item_of(&self, node: &NodeId) -> Option<ItemId> {
        self.world.ids.get(node).map(ItemId)
    }

    // ---------------------------------------------------------------------------------------
    // Frame loop

    /// Paint the plane into `viewport`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        self.viewport = viewport;
        self.sync();
        let started = Instant::now();
        self.paint_plane(cx, viewport);
        // The selection is highlighted on exactly the geometry this frame registered; a drag
        // that scrolled the transcript re-resolves its end under the pointer.
        self.scene = cx.selection().clone();
        if let Some(point) = self
            .text_selection
            .as_ref()
            .filter(|selection| selection.scroll != 0)
            .and_then(|selection| selection.dragging)
        {
            self.extend_text_selection(point, None, true);
        }
        let highlights = self.selection_highlights();
        if !highlights.is_empty() {
            cx.paint_selection_highlights(
                &highlights,
                Style::new().add_modifier(Modifier::REVERSED),
            );
        }
        let painted = Instant::now();
        self.measure_slots();
        self.paint_chrome(cx, viewport);
        self.timings.paint = painted - started;
        self.timings.after = painted.elapsed();
        let total = self.timings.total();
        if total > SLOW_FRAME {
            tracing::debug!(
                target: "bcode_atlas_tui::frame",
                total_us = total.as_micros(),
                layout_us = self.timings.layout.as_micros(),
                camera_us = self.timings.camera.as_micros(),
                plan_us = self.timings.plan.as_micros(),
                entries_us = self.timings.entries.as_micros(),
                paint_us = self.timings.paint.as_micros(),
                after_us = self.timings.after.as_micros(),
                indexed = self.index.len(),
                "slow frame"
            );
        }
    }

    /// Bring layout, frames, camera, plan and entries up to date for the current viewport.
    fn sync(&mut self) {
        let viewport = self.viewport;
        let now = self.now;
        let started = Instant::now();
        self.plane.set_viewport(viewport);
        match self.world.relayout(Self::wall_ms()) {
            Relayout::None => {}
            Relayout::Children(children) => self.world.sync_children(&mut self.stack, &children),
            Relayout::Full => {
                if let Some(map) = self.world.sync_frames(&mut self.stack, &mut self.plane) {
                    self.rebase(&map);
                }
                if let Some(frame) = self.snap.snapped()
                    && self.stack.frame(frame).is_none()
                {
                    self.snap.forget(frame);
                }
            }
        }
        if let Some(node) = self.pending_fly.clone()
            && let Some(id) = self.world.ids.get(&node)
            && self.stack.frame(FrameId(id)).is_some()
            && viewport.width > 0
        {
            self.pending_fly = None;
            let _ = self.snap_to(&node);
        }
        if let Some(node) = self.pending_snap.clone()
            && let Some(id) = self.world.ids.get(&node)
            && self.stack.frame(FrameId(id)).is_some()
            && viewport.width > 0
        {
            self.pending_snap = None;
            let bounds = self.natural_bounds(&node);
            self.snap.snap_now(
                &mut self.stack,
                &mut self.plane,
                FrameId(id),
                bounds,
                viewport,
            );
        }
        let laid_out = Instant::now();
        let _ = self
            .snap
            .follow(&mut self.stack, &mut self.plane, viewport, now);
        if let Some(map) = self.stack.update(&mut self.plane) {
            self.rebase(&map);
        }
        // A camera resting on a locked panel draws from that panel's frame. Re-rooting
        // follows the camera's centre with a margin, so a jump (a resize re-placing a lock
        // deep in the tree) can leave the anchor at a neighbour whose content would then be
        // drawn magnified thousands of times.
        if let Some((frame, _)) = self.stack.locked()
            && frame != self.stack.anchor()
            && !self.plane.is_animating()
            && let Some(map) = self.stack.set_anchor(frame, &mut self.plane)
        {
            self.rebase(&map);
        }
        self.stack
            .window(self.plane.camera(), viewport, &mut self.window);
        let windowed = Instant::now();
        self.replan();
        let planned = Instant::now();
        self.build_entries();
        self.timings.layout = laid_out - started;
        self.timings.camera = windowed - laid_out;
        self.timings.plan = planned - windowed;
        self.timings.entries = planned.elapsed();
        self.reframe();
        self.request_visuals();
    }

    /// Keep an Esc framing exact: re-derive the framed rectangle from this frame's layout,
    /// frames and viewport, and re-aim the camera when it moved. A target that no longer is the
    /// one the framing set means the camera was moved some other way; the framing then ends.
    fn reframe(&mut self) {
        let Some(framing) = self.framing.clone() else {
            return;
        };
        if !same_camera(self.plane.target(), framing.target) {
            self.framing = None;
            return;
        }
        let rect = match &framing.scope {
            FramingScope::Zone(node) => self.zone_rect(node),
            FramingScope::All => self.root_rect(),
        };
        let Some(rect) = rect else {
            return;
        };
        let bounds = WorldBounds::union_of([rect]);
        let (x, y) = bounds.center();
        let wanted = PlaneCamera::new(x, y, self.plane.fit_zoom(bounds));
        if same_camera(wanted, framing.target) {
            return;
        }
        self.plane.frame(bounds);
        self.framing = Some(Framing {
            target: self.plane.target(),
            ..framing
        });
    }

    /// Ask for the rich visuals of plugin nodes drawn at a band that shows them, at their
    /// natural content width (one revision per payload, whatever the zoom).
    fn request_visuals(&mut self) {
        let mut requests = Vec::new();
        for entry in self.entries.values() {
            let NodeId::Plugin(key) = &entry.node else {
                continue;
            };
            if entry.band < DetailBand::Condensed {
                continue;
            }
            let Some(node) = self.world.graph.plugin_node(key) else {
                continue;
            };
            let Some(declaration) = self
                .world
                .plugins
                .node_kind(key, &node.kind)
                .and_then(|kind| kind.visual.as_ref())
            else {
                continue;
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let width = (self.world.natural(&entry.node).width - 2.0).clamp(1.0, 512.0) as u16;
            let data = PluginData {
                key,
                node,
                adapter: AdapterVisual::Unavailable,
            };
            if let Some(request) = self.visuals.want(&data, declaration, width, &self.theme) {
                requests.push(request);
            }
        }
        for request in requests {
            self.host.render_visual(request);
        }
    }

    fn rebase(&mut self, map: &WorldTransform) {
        self.controller.rebase(map);
        if let Some(framing) = self.framing.as_mut() {
            framing.target = framing.target.mapped(map);
        }
        if let Some((_, rect)) = self.preview.as_mut() {
            *rect = map.apply_rect(rect);
        }
    }

    fn natural_bounds(&self, node: &NodeId) -> WorldRect {
        let natural = self.world.natural(node);
        WorldRect::new(0.0, 0.0, natural.width, natural.height)
    }

    /// `views` with each morphing panel at the rectangle it is drawn at (or, `landing`, the
    /// one it lands at) when that is larger than its natural extent: a snapped panel is planned
    /// as filling the viewport, whatever its natural shape.
    fn morphed(&self, views: &[FrameView], landing: bool) -> Vec<FrameView> {
        views
            .iter()
            .map(|view| {
                let mut view = *view;
                if self.snap.morphing(view.id)
                    && let Some(node) = self.world.ids.node(view.id.0)
                {
                    let bounds = self.natural_bounds(node);
                    let local = if landing {
                        self.snap.target_rect(view.id, bounds)
                    } else {
                        self.snap.rect(view.id, bounds, self.now)
                    };
                    // Never planned smaller than its natural extent (a viewport smaller than
                    // the panel still shows it live).
                    if local.width * local.height > bounds.width * bounds.height {
                        view.rect = view.to_anchor.apply_rect(&local);
                    }
                }
                view
            })
            .collect()
    }

    fn replan(&mut self) {
        let now_ms = self.now_ms();
        let selected = self.selected.clone();
        let resident = |node: &NodeId| -> Option<DataTier> {
            let panel = self
                .world
                .ids
                .get(node)
                .and_then(|id| self.panels.get(&PanelId(id)))?;
            panel.snapshot.as_ref()?;
            Some(if selected.as_ref() == Some(node) {
                DataTier::Live
            } else {
                DataTier::Window
            })
        };
        let mut nodes = Vec::new();
        let mut seen = BTreeSet::new();
        let drawn = self.morphed(&self.window, false);
        self.world.plan_nodes(
            &drawn,
            self.plane.camera().zoom,
            selected.as_ref(),
            &resident,
            &mut seen,
            &mut nodes,
        );
        let target = self.plane.is_animating().then(|| self.plane.target());
        if let Some(target) = target {
            // Target-aware prefetch: what the flight will show when it lands.
            self.stack
                .window(target, self.viewport, &mut self.target_window);
            let landing = self.morphed(&self.target_window, true);
            self.world.plan_nodes(
                &landing,
                target.zoom,
                selected.as_ref(),
                &resident,
                &mut seen,
                &mut nodes,
            );
        }
        let commands = self.world.replan(
            &nodes,
            self.plane.camera(),
            target,
            self.viewport,
            selected.as_ref(),
            now_ms,
        );
        self.route_commands(commands);
        let visible: Vec<SessionId> = nodes
            .iter()
            .filter(|node| self.world.band(&node.id) >= DetailBand::Label)
            .filter_map(|node| node.id.session_id())
            .collect();
        let grouping = self.world.view().settings.grouping.clone();
        let tasks = self.world.plugins.tasks(
            now_ms,
            &PluginTaskInput {
                graph: &self.world.graph,
                grouping: &grouping,
                visible: &visible,
            },
        );
        if !tasks.is_empty() {
            self.host.plugin_tasks(tasks);
        }
    }

    fn route_commands(&mut self, commands: Vec<Command>) {
        let mut rest = Vec::new();
        for command in commands {
            match command {
                Command::OpenWindow { session, .. } => {
                    let panel = self.ensure_panel(session);
                    let live = self.selected == Some(NodeId::Session(session));
                    if self.followed.insert(panel) {
                        self.follow(panel, session, live);
                        if live {
                            self.live_follow = Some(panel);
                        }
                    }
                }
                Command::CloseWindow { session } => {
                    let panel = self.world.ids.panel(session);
                    if self.followed.remove(&panel) {
                        self.host.unfollow(panel);
                    }
                    if self.live_follow == Some(panel) {
                        self.live_follow = None;
                    }
                    self.drop_panel(panel);
                }
                other => rest.push(other),
            }
        }
        if !rest.is_empty() {
            self.host.submit(rest);
        }
    }

    /// Start `panel`'s feed. What an earlier feed was asked for is not answered any more.
    fn follow(&mut self, panel: PanelId, session: SessionId, live: bool) {
        if let Some(state) = self.panels.get_mut(&panel) {
            state.feed_changed();
        }
        self.host.follow(panel, session, live);
    }

    /// Forget a panel nobody shows or types into.
    fn drop_panel(&mut self, panel: PanelId) {
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|node| self.world.ids.get(node) == Some(panel.0));
        let typed = self
            .panels
            .get(&panel)
            .is_some_and(|state| !state.composer_text().is_empty());
        if self.followed.contains(&panel) {
            return;
        }
        if selected || typed {
            if let Some(state) = self.panels.get_mut(&panel) {
                state.snapshot = None;
            }
        } else {
            self.panels.remove(&panel);
        }
    }

    fn build_entries(&mut self) {
        let now = self.now;
        let camera = self.plane.camera();
        let visible = camera.visible_world(self.viewport);
        self.entries.clear();
        let snapped = self.snap.snapped();
        let mut on_top = Vec::new();
        let mut order = Vec::new();
        let window = std::mem::take(&mut self.window);
        for view in &window {
            if view.id.0 == ROOT {
                continue;
            }
            let Some(node) = self.world.ids.node(view.id.0).cloned() else {
                continue;
            };
            let natural = self.world.natural(&node);
            let bounds = WorldRect::new(0.0, 0.0, natural.width, natural.height);
            let local = self.snap.rect(view.id, bounds, now);
            let oversized = local.width.max(local.height) * view.zoom > MAX_CONTENT_CELLS;
            let mut rect = view.to_anchor.apply_rect(&local);
            rect = self.carried(view.id, rect);
            let id = ItemId(view.id.0);
            if let Some((preview, preview_rect)) = self.preview
                && preview == id
            {
                rect = preview_rect;
            }
            let rect = clamp_to_view(rect, visible, camera.zoom);
            let planned = self.world.band(&node);
            let followed = self
                .panels
                .get(&PanelId(view.id.0))
                .is_some_and(|panel| panel.snapshot.is_some());
            let band = drawable(planned, followed);
            let lifted = snapped.is_some_and(|snapped| self.descends(view.id, snapped))
                || self.snap.morphing(view.id);
            let (band, fade) = self.presentation(id, &node, band, lifted, followed);
            if lifted {
                on_top.push(id);
            } else {
                order.push(id);
            }
            self.entries.insert(
                id,
                Entry {
                    node,
                    frame: view.id,
                    rect,
                    band,
                    zoom: view.zoom,
                    fade,
                    oversized,
                },
            );
        }
        let entries = &self.entries;
        self.shown.retain(|id, _| entries.contains_key(id));
        self.fades.retain(|id, start| {
            entries.contains_key(id) && now.saturating_duration_since(*start) < FADE
        });
        self.window = window;
        order.extend(on_top);
        self.index = PlaneIndex::from_items(
            order
                .iter()
                .filter_map(|id| self.entries.get(id).map(|entry| (*id, entry.rect))),
        );
        let root = self
            .window
            .iter()
            .find(|view| view.id.0 == ROOT)
            .map(|view| view.to_anchor)
            .or_else(|| self.stack.to_anchor(FrameId(ROOT)));
        match root {
            Some(map) => self.world.zones_into(&map, &mut self.zones),
            None => self.zones.clear(),
        }
        for zone in &mut self.zones {
            zone.rect = clamp_to_view(zone.rect, visible, camera.zoom);
        }
        self.links = self
            .world
            .layout
            .connections
            .iter()
            .filter_map(|link| Some((self.item_of(&link.from)?, self.item_of(&link.to)?)))
            .filter(|(from, to)| self.entries.contains_key(from) && self.entries.contains_key(to))
            .collect();
    }

    /// How item `id` (`node`, planned at `band`) is presented this frame, and the crossfade
    /// running over it.
    ///
    /// Every band is drawn reflowed at the size it is drawn, moving or not: the planner picks
    /// the purpose-built band for that size (with hysteresis), so a panel shrinking in a flight
    /// steps down `Condensed → Outline → Card → Label` instead of being drawn as a resampled
    /// picture of a transcript, whose text cannot be read. A band change crossfades, at rest
    /// and mid-flight alike. `Live` needs a resting camera or a lifted panel (the snapped panel
    /// and its subtree); others moving past draw `Condensed`.
    fn presentation(
        &mut self,
        id: ItemId,
        node: &NodeId,
        mut band: DetailBand,
        lifted: bool,
        followed: bool,
    ) -> (DetailBand, Option<CellBlend>) {
        let now = self.now;
        if band == DetailBand::Live && !lifted && self.plane.is_animating() {
            band = DetailBand::Condensed;
        }
        let shown = Shown {
            band,
            tier: self.world.graph.cached_tier(node),
            window: followed,
        };
        if let Some(previous) = self.shown.insert(id, shown)
            && previous != shown
        {
            self.fades.insert(id, now);
        }
        let fade = self.fades.get(&id).and_then(|start| {
            let elapsed = now.saturating_duration_since(*start).as_secs_f64();
            let left = 1.0 - elapsed / FADE.as_secs_f64();
            (left > 0.0).then(|| fade_blend(FADE_START * left * left, &self.styles, &self.theme))
        });
        (band, fade)
    }

    /// `rect` (frame `frame`'s, in anchor coordinates) carried along by each ancestor that
    /// placed it in measured slots and is now drawn elsewhere than when they were measured (a
    /// parent morphing to or from the viewport): moved with the parent's drawn origin and, when
    /// the parent is drawn narrower, shrunk with it, so nested children stay inside it until
    /// their slots are measured again at rest.
    fn carried(&self, frame: FrameId, mut rect: WorldRect) -> WorldRect {
        if self.snap.snapped() == Some(frame) {
            return rect;
        }
        let mut current = self.stack.frame(frame).and_then(|frame| frame.parent);
        for _ in 0..512 {
            let Some(parent) = current else {
                break;
            };
            if let Some(measured) = self.slot_origins.get(&parent)
                && let Some(node) = self.world.ids.node(parent.0)
                && let Some(map) = self.stack.to_anchor(parent)
            {
                let drawn = self.snap.rect(parent, self.natural_bounds(node), self.now);
                if drawn != *measured {
                    let scale = if measured.width > 0.0 {
                        (drawn.width / measured.width).min(1.0)
                    } else {
                        1.0
                    };
                    let (mx, my) = map.apply(measured.x, measured.y);
                    let (dx, dy) = map.apply(drawn.x, drawn.y);
                    rect = WorldRect::new(
                        (rect.x - mx).mul_add(scale, dx),
                        (rect.y - my).mul_add(scale, dy),
                        rect.width * scale,
                        rect.height * scale,
                    );
                }
            }
            // The snapped panel is where the camera is locked: what it contains moves with it,
            // and it does not move with its own ancestors.
            if self.snap.snapped() == Some(parent) {
                break;
            }
            current = self.stack.frame(parent).and_then(|frame| frame.parent);
        }
        rect
    }

    /// Whether `frame` is `ancestor` or nested in it.
    fn descends(&self, mut frame: FrameId, ancestor: FrameId) -> bool {
        for _ in 0..512 {
            if frame == ancestor {
                return true;
            }
            match self.stack.frame(frame).and_then(|f| f.parent) {
                Some(parent) => frame = parent,
                None => return false,
            }
        }
        false
    }

    fn paint_plane(&mut self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        let chrome = self.world.view().settings.chrome;
        let snapped = self.plane.is_lock_engaged();
        let options = PlaneOptions {
            overview: (chrome.overview && !snapped).then_some(OverviewConfig::DEFAULT),
            zoom_control: (chrome.zoom_slider && !snapped).then_some(ZoomControl::DEFAULT),
            ..PlaneOptions::DEFAULT
        };
        let zones: Vec<Zone<'_>> = self
            .zones
            .iter()
            .map(|zone| {
                Zone::new(
                    zone.key.depth().saturating_sub(1),
                    zone.outer,
                    zone.label.as_str(),
                    vec![WorldBounds::union_of([zone.rect])],
                    zone.count,
                )
            })
            .collect();
        let routes: Vec<[(f64, f64); 2]> = self
            .links
            .iter()
            .filter_map(|(from, to)| {
                let from = self.entries.get(from)?.rect;
                let to = self.entries.get(to)?.rect;
                Some([
                    (from.right(), from.height.mul_add(0.5, from.y)),
                    (to.x, to.height.mul_add(0.5, to.y)),
                ])
            })
            .collect();
        let ink = ConnectorInk::new(1, bmux_color::Rgb::new(110, 115, 135));
        let bounds = |rect: WorldRect| ItemBounds::new(rect.x, rect.y, rect.width, rect.height);
        let connectors: Vec<Connector<'_>> = self
            .links
            .iter()
            .zip(&routes)
            .filter_map(|((from, to), points)| {
                Some(Connector::new(
                    points,
                    bounds(self.entries.get(from)?.rect),
                    bounds(self.entries.get(to)?.rect),
                    ink,
                ))
            })
            .collect();
        let focused = self.selected.as_ref().and_then(|node| self.item_of(node));
        let board = board(
            &self.entries,
            &self.world,
            &self.panels,
            &self.visuals,
            &self.theme,
            &self.keymap,
            self.motion(),
        );
        let plane = Plane::new(&board, &self.index, self.styles)
            .options(options)
            .zones(&zones)
            .connectors(&connectors)
            .hit_prefix(HIT_PREFIX)
            .focused(focused)
            .grabbing(self.controller.is_pressed())
            .dragging(
                self.controller
                    .gesture()
                    .is_some_and(|gesture| gesture.moved),
            );
        let painted = plane.paint(cx, &mut self.plane, viewport);
        drop(board);
        self.painted = Some(painted);
        if !self.plane.is_lock_engaged() {
            let context = PlaneInputContext::new(&self.index).expanded(
                self.painted
                    .as_ref()
                    .map_or(&[][..], |painted| painted.expanded.as_slice()),
            );
            self.editor.paint(
                cx,
                &self.plane,
                &context,
                self.controller.hover(),
                &PlaneEditorStyles::from_palette(&self.styles.palette),
                HIT_PREFIX,
            );
        }
    }

    /// Measure inline child slots from the transcript rows just painted: each child sits in
    /// the rows its parent reserved after the spawning item, converted to the parent's cells.
    #[allow(clippy::too_many_lines)]
    fn measure_slots(&mut self) {
        if self.world.view().settings.child_placement != ChildPlacementPolicy::InlineAtSpawn {
            return;
        }
        // Slots hold still while the camera moves, so a flight's target does not move under it
        // as the parent reflows at each size it passes through.
        if self.plane.is_animating() || self.snap.animating() {
            return;
        }
        let Some(painted) = self.painted.as_ref() else {
            return;
        };
        // Only what was measured this frame: a parent that no longer draws its transcript (or
        // its condensed band) gives its children back to the layout's fallback.
        let mut slots = BTreeMap::new();
        // Half a screen cell in each parent's cells: measurement noise below it is ignored.
        let mut tolerance: BTreeMap<SessionId, f64> = BTreeMap::new();
        let mut reserve: BTreeMap<PanelId, BTreeMap<String, Vec<(SessionId, u64)>>> =
            BTreeMap::new();
        for live in &painted.live {
            // Only a `Live` band paints the transcript whose rows are measured here.
            let Some(entry) = self
                .entries
                .get(&live.id)
                .filter(|entry| entry.band == DetailBand::Live)
            else {
                continue;
            };
            let Some(parent) = entry.node.session_id() else {
                continue;
            };
            let panel_id = PanelId(live.id.0);
            let Some(panel) = self.panels.get(&panel_id) else {
                continue;
            };
            let Some(snapshot) = panel.snapshot.as_ref() else {
                continue;
            };
            let children = self.world.graph.children_of(parent);
            if children.is_empty() {
                continue;
            }
            let Some(resolved) = panel.transcript.list.borrow().resolved() else {
                continue;
            };
            let Some(view) = self.window.iter().find(|view| view.id == entry.frame) else {
                continue;
            };
            let to_local = view.to_anchor.inverse();
            tolerance.insert(parent, 0.5 / view.zoom.max(f64::MIN_POSITIVE));
            let mut wanted: BTreeMap<String, Vec<(SessionId, u64)>> = BTreeMap::new();
            for child in children {
                // A child whose spawn is not known yet sits after the transcript, as the
                // condensed band places it.
                let anchor = self
                    .world
                    .graph
                    .session(child)
                    .and_then(|node| node.spawn_anchor)
                    .unwrap_or(u64::MAX);
                let Some(item) = snapshot.transcript.items.iter().rev().find(|item| {
                    item.sequence
                        .map_or(anchor == u64::MAX, |sequence| sequence <= anchor)
                }) else {
                    // Spawned before the resident window: the card is scrolled away above the
                    // transcript, folded to a point at its top edge (never over the composer).
                    #[allow(clippy::cast_precision_loss)]
                    let top = live.y as f64;
                    let (wx, wy) = self.plane.to_world(f64::from(live.x) + 2.0, top);
                    let (lx, ly) = to_local.apply(wx, wy);
                    slots.insert((parent, child), ModelRect::new(lx, ly, 0.5, 0.5));
                    continue;
                };
                let key = item.id.get().to_owned();
                // At least the slot shape the nested panel takes, so it fills its rows.
                let height = (self.world.inline_slot_height(child) * entry.zoom)
                    .max((f64::from(live.size.width) - 3.0).max(1.0) / INLINE_SLOT_ASPECT);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rows = height.ceil().max(1.0) as u64;
                wanted.entry(key.clone()).or_default().push((child, rows));
                let Some(range) = panel.transcript.item_rows(&key) else {
                    continue;
                };
                let reserved = panel.transcript.reserved(&key);
                let Some(own) = reserved
                    .iter()
                    .find(|(id, _)| *id == child)
                    .map(|(_, rows)| *rows)
                else {
                    continue;
                };
                let before: u64 = reserved
                    .iter()
                    .take_while(|(id, _)| *id != child)
                    .map(|(_, rows)| *rows)
                    .sum();
                let total: u64 = reserved.iter().map(|(_, rows)| *rows).sum();
                let top = range.end.saturating_sub(total) + before;
                // Rows relative to the transcript's top row, kept inside the visible rows (a
                // card scrolled out of view sticks to the edge it left by).
                let visible = resolved.viewport_height.max(1);
                let own = own.min(visible);
                #[allow(clippy::cast_precision_loss)]
                let relative = (top as f64 - resolved.top_offset as f64)
                    .clamp(0.0, visible.saturating_sub(own) as f64);
                #[allow(clippy::cast_precision_loss)]
                let own = own as f64;
                let screen_x = f64::from(live.x) + 2.0;
                #[allow(clippy::cast_precision_loss)]
                let screen_y = live.y as f64 + relative;
                let width = (f64::from(live.size.width) - 3.0).max(1.0);
                let (wx, wy) = self.plane.to_world(screen_x, screen_y);
                let (wr, wb) = self.plane.to_world(screen_x + width, screen_y + own);
                let (lx, ly) = to_local.apply(wx, wy);
                let (lr, lb) = to_local.apply(wr, wb);
                slots.insert(
                    (parent, child),
                    ModelRect::new(lx, ly, (lr - lx).max(0.5), (lb - ly).max(0.5)),
                );
            }
            reserve.insert(panel_id, wanted);
        }
        self.measure_condensed_slots(&mut slots, &mut tolerance);
        // Where each parent was drawn when its children's slots were measured, so its children
        // move with it while it morphs (until the next measurement at rest).
        let parents: BTreeSet<FrameId> = slots
            .keys()
            .filter_map(|(parent, _)| self.world.ids.get(&NodeId::Session(*parent)))
            .map(FrameId)
            .collect();
        self.slot_origins.retain(|frame, _| parents.contains(frame));
        for frame in parents {
            if let Some(node) = self.world.ids.node(frame.0) {
                let drawn = self.snap.rect(frame, self.natural_bounds(node), self.now);
                self.slot_origins.insert(frame, drawn);
            }
        }
        for (panel, wanted) in reserve {
            if let Some(panel) = self.panels.get_mut(&panel) {
                panel.transcript.set_reserved(wanted);
            }
        }
        let _ = self.world.set_slots(slots, &|parent| {
            tolerance.get(&parent).copied().unwrap_or(0.0)
        });
    }

    /// Slots of children nested in panels drawn at `Condensed`, from the band's own layout at
    /// the content size it was painted at.
    fn measure_condensed_slots(
        &self,
        slots: &mut BTreeMap<(SessionId, SessionId), ModelRect>,
        tolerance: &mut BTreeMap<SessionId, f64>,
    ) {
        let board = board(
            &self.entries,
            &self.world,
            &self.panels,
            &self.visuals,
            &self.theme,
            &self.keymap,
            self.motion(),
        );
        for entry in self.entries.values() {
            if entry.band != DetailBand::Condensed {
                continue;
            }
            let Some(parent) = entry.node.session_id() else {
                continue;
            };
            let Some(view) = self.window.iter().find(|view| view.id == entry.frame) else {
                continue;
            };
            let Some(data) = board.data(&entry.node) else {
                continue;
            };
            // The framed content: the item's cells less its one-cell border.
            let (x, y) = self.plane.to_screen(entry.rect.x, entry.rect.y);
            let (right, bottom) = self
                .plane
                .to_screen(entry.rect.right(), entry.rect.bottom());
            let (x, y) = (x.round() + 1.0, y.round() + 1.0);
            let (width, height) = (right.round() - 1.0 - x, bottom.round() - 1.0 - y);
            if entry.oversized {
                // Its content is not drawn at this size: its children keep their slots.
                slots.extend(
                    self.world
                        .slots
                        .range((parent, SessionId(uuid::Uuid::nil()))..)
                        .take_while(|((owner, _), _)| *owner == parent)
                        .map(|(key, rect)| (*key, *rect)),
                );
                continue;
            }
            if width < 1.0 || height < 1.0 {
                continue;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let size = bmux_tui::geometry::Size::new(width as u16, height as u16);
            let to_local = view.to_anchor.inverse();
            tolerance.insert(parent, 0.5 / view.zoom.max(f64::MIN_POSITIVE));
            for slot in bands::condensed_child_slots(&data, size) {
                #[allow(clippy::cast_precision_loss)]
                let (sx, sy, sw, sh) = (
                    x + slot.x as f64,
                    y + slot.y as f64,
                    slot.width as f64,
                    slot.height as f64,
                );
                let (wx, wy) = self.plane.to_world(sx, sy);
                let (wr, wb) = self.plane.to_world(sx + sw, sy + sh);
                let (lx, ly) = to_local.apply(wx, wy);
                let (lr, lb) = to_local.apply(wr, wb);
                slots.insert(
                    (parent, slot.child),
                    ModelRect::new(lx, ly, (lr - lx).max(0.5), (lb - ly).max(0.5)),
                );
            }
        }
    }

    fn paint_chrome(&self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        self.paint_composer_strip(cx, viewport);
        if let Some(overlay) = &self.overlay {
            overlay.paint(cx, viewport, &self.theme, &self.styles);
        } else if !self.plane.is_lock_engaged() {
            self.paint_hints(cx, viewport);
        }
    }

    /// Whether the selected session's band draws its own composer.
    fn composer_drawn(&self) -> bool {
        let Some(node) = &self.selected else {
            return true;
        };
        if !node.is_session() {
            return true;
        }
        self.item_of(node)
            .and_then(|id| self.entries.get(&id))
            .is_some_and(|entry| entry.band == DetailBand::Live)
    }

    fn composer_strip_rect(&self, viewport: Rect) -> Option<(Rect, PanelId)> {
        if self.composer_drawn() || viewport.height < 4 || viewport.width < 8 {
            return None;
        }
        let session = self.selected.as_ref()?.session_id()?;
        let panel_id = self.panel_of(session)?;
        let panel = self.panels.get(&panel_id)?;
        let width = viewport.width.saturating_sub(4).max(1);
        let band = LiveBand::strip(panel, &self.theme, &self.keymap);
        let layout = band.layout(
            Constraints::for_width(u64::from(width)),
            &mut LayoutCx::new(),
        );
        let height = u16::try_from(layout.size.height)
            .unwrap_or(u16::MAX)
            .saturating_add(1)
            .min(viewport.height / 2)
            .max(2);
        Some((
            Rect::new(
                viewport.x + 2,
                viewport.bottom().saturating_sub(height + 1),
                width,
                height,
            ),
            panel_id,
        ))
    }

    fn paint_composer_strip(&self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        let Some((area, panel_id)) = self.composer_strip_rect(viewport) else {
            return;
        };
        let Some(panel) = self.panels.get(&panel_id) else {
            return;
        };
        let background = Style::new().bg(self.styles.palette.surface);
        cx.fill(LocalRect::terminal(area), " ", background);
        let title = self
            .world
            .graph
            .session(panel.session_id)
            .and_then(|node| node.summary.title().map(str::to_owned))
            .unwrap_or_else(|| short_id(&panel.session_id.to_string()));
        cx.write_line(
            LocalRect::new(i32::from(area.x), i64::from(area.y), area.width, 1),
            &Line::from_spans(vec![
                Span::styled("✎ ", self.theme.prompt),
                Span::styled(title, self.theme.prompt),
            ]),
        );
        let body = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1),
        );
        cx.paint_component(&LiveBand::strip(panel, &self.theme, &self.keymap), body);
    }

    /// Route a pointer event inside the floating composer strip to its dock and composer,
    /// through the same layout the strip is painted from.
    fn strip_pointer(&mut self, event: &Event, strip: Rect, id: PanelId) -> Outcome {
        let body = Rect::new(
            strip.x,
            strip.y + 1,
            strip.width,
            strip.height.saturating_sub(1),
        );
        let outcome = {
            let Some(panel) = self.panels.get(&id) else {
                return Outcome::default();
            };
            let band = LiveBand::strip(panel, &self.theme, &self.keymap);
            let mut cx = LayoutCx::new();
            let layout = band.layout(
                Constraints::tight(bmux_tui::geometry::Size::new(body.width, body.height)),
                &mut cx,
            );
            let mut events = EventCx::with_clip(&layout, body);
            events.with_transform(0, 0, i32::from(body.x), i64::from(body.y), body, |cx| {
                band.event(event, &layout, cx)
            })
        };
        let rows = self.transcript_rows(id);
        let Some(panel) = self.panels.get_mut(&id) else {
            return Outcome::default();
        };
        let handled = panel.drain_dock(rows, self.now);
        let redraw = handled.redraw || outcome != EventOutcome::Ignored;
        self.run_effects(id, handled.effects, redraw)
    }

    fn paint_hints(&self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        if viewport.height < 3 || self.composer_strip_rect(viewport).is_some() {
            return;
        }
        let key = |id: &str| self.keymap.key(PLANE_SCOPE, id).unwrap_or("-").to_owned();
        let mut spans = Vec::new();
        for (id, label) in [
            ("atlas.plane.snap", "open"),
            ("atlas.plane.parent", "out"),
            ("atlas.plane.fit", "fit all"),
            ("atlas.plane.search", "search"),
            ("atlas.plane.settings", "view"),
        ] {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", self.theme.muted));
            }
            spans.push(Span::styled(key(id), self.theme.prompt));
            spans.push(Span::styled(format!(" {label}"), self.theme.muted));
        }
        spans.push(Span::styled(
            format!("   {}  {:.0}%", self.world.view_name(), self.zoom_percent()),
            self.theme.muted,
        ));
        if let Some(notice) = &self.notice {
            spans.push(Span::styled(format!("  {notice}"), self.theme.attention));
        }
        cx.write_line(
            LocalRect::new(
                i32::from(viewport.x) + 1,
                i64::from(viewport.bottom()) - 1,
                viewport.width.saturating_sub(2),
                1,
            ),
            &Line::from_spans(spans),
        );
    }

    /// The zoom in the selected (else anchor) panel's cells, as a percentage.
    fn zoom_percent(&self) -> f64 {
        let zoom = self
            .selected
            .as_ref()
            .and_then(|node| self.item_of(node))
            .and_then(|id| self.entries.get(&id))
            .map_or_else(|| self.plane.camera().zoom, |entry| entry.zoom);
        zoom * 100.0
    }

    /// An animation frame fired at `now`: step the camera and the morphs. Returns when the
    /// next one is due.
    pub fn frame(&mut self, now: Instant) -> Outcome {
        self.now = now;
        let camera = self.controller.frame(&mut self.plane, now);
        let morphing = self.snap.advance(now);
        let scrolling = self.auto_scroll(now);
        let moving = (morphing || scrolling || self.plane.is_animating() || self.fading())
            .then(|| now + FRAME);
        Outcome {
            redraw: true,
            quit: false,
            next_frame: [camera, moving].into_iter().flatten().min(),
        }
    }

    /// Whether the camera is animating, a controller frame is scheduled or a crossfade runs
    /// (panel morphs and selection auto-scroll are not counted).
    #[must_use]
    pub fn animating(&self) -> bool {
        self.plane.is_animating() || self.controller.frame_scheduled() || self.fading()
    }

    /// Whether a crossfade is running (it needs frames until it ends).
    #[must_use]
    pub fn fading(&self) -> bool {
        !self.fades.is_empty()
    }

    /// A periodic tick at `now` (spinners, retries and refreshes).
    pub const fn tick(&mut self, now: Instant) -> Outcome {
        self.now = now;
        Outcome::REDRAW
    }

    fn kick(&mut self) -> Option<Instant> {
        let camera = self.controller.kick(&self.plane, self.now);
        let morphing = self.snap.advance(self.now) || self.plane.is_animating();
        [camera, morphing.then(|| self.now + FRAME)]
            .into_iter()
            .flatten()
            .min()
    }

    // ---------------------------------------------------------------------------------------
    // Snap and navigation

    /// Fly to `node`, morph it to the viewport and lock there; select it. A node the world has
    /// not numbered ([`crate::world::Ids`]) is ignored.
    pub fn snap_to(&mut self, node: &NodeId) -> Outcome {
        let Some(id) = self.world.ids.get(node) else {
            return Outcome::default();
        };
        self.select(node);
        let bounds = self.natural_bounds(node);
        if !self.snap.snap(
            &mut self.stack,
            &mut self.plane,
            FrameId(id),
            bounds,
            self.viewport,
            self.now,
        ) {
            self.pending_snap = Some(node.clone());
            return Outcome::REDRAW;
        }
        self.fitted_zone = false;
        Outcome::animate(self.kick())
    }

    fn select(&mut self, node: &NodeId) {
        if self.selected.as_ref() == Some(node) {
            return;
        }
        let previous = self.selected.replace(node.clone());
        if let Some(session) = node.session_id() {
            self.ensure_panel(session);
            let _ = self.live.focus(self.item_of(node));
        }
        if let Some(previous) = previous.and_then(|node| node.session_id()) {
            let panel = self.world.ids.panel(previous);
            self.drop_panel(panel);
        }
        // The selected panel's window is the pageable live follow; any other is condensed.
        if let Some(panel) = self.live_follow.take()
            && self.followed.contains(&panel)
            && let Some(session) = self.world.ids.session(panel)
        {
            self.host.unfollow(panel);
            self.follow(panel, session, false);
        }
        if let Some(session) = node.session_id() {
            let panel = self.world.ids.panel(session);
            if self.followed.contains(&panel) {
                self.host.unfollow(panel);
                self.follow(panel, session, true);
                self.live_follow = Some(panel);
            }
        }
    }

    /// Esc: snap the parent of the snapped (else selected) panel; at the top, frame its zone,
    /// then the whole world.
    pub fn zoom_to_parent(&mut self) -> Outcome {
        let from = self.snapped().cloned().or_else(|| self.selected.clone());
        let parent = from.as_ref().and_then(|node| {
            let id = self.world.ids.get(node)?;
            let parent = self.stack.frame(FrameId(id))?.parent?;
            if parent.0 == ROOT {
                return None;
            }
            self.world.ids.node(parent.0).cloned()
        });
        if let Some(parent) = parent {
            return self.snap_to(&parent);
        }
        self.snap.release(&mut self.plane, self.now);
        let zone = from
            .as_ref()
            .and_then(|node| Some((node.clone(), self.zone_rect(node)?)));
        let scope = match zone {
            Some((node, rect)) if !self.fitted_zone => {
                self.fitted_zone = true;
                self.plane.frame(WorldBounds::union_of([rect]));
                FramingScope::Zone(node)
            }
            _ => {
                self.fitted_zone = false;
                self.fit_all();
                FramingScope::All
            }
        };
        self.framing = Some(Framing {
            scope,
            target: self.plane.target(),
        });
        Outcome::animate(self.kick())
    }

    /// The anchor-space rectangle of the innermost zone containing `node`.
    fn zone_rect(&self, node: &NodeId) -> Option<WorldRect> {
        let id = self.world.ids.get(node)?;
        let rect = self
            .stack
            .rect_in_anchor(FrameId(id), &self.natural_bounds(node))?;
        let (cx, cy) = rect.center();
        self.zones
            .iter()
            .filter(|zone| {
                cx >= zone.rect.x
                    && cx <= zone.rect.right()
                    && cy >= zone.rect.y
                    && cy <= zone.rect.bottom()
            })
            .max_by_key(|zone| zone.key.depth())
            .map(|zone| zone.rect)
    }

    fn fit_all(&mut self) {
        if let Some(rect) = self.root_rect() {
            self.plane.frame(WorldBounds::union_of([rect]));
        }
    }

    /// The whole world's extent in the anchor's coordinates.
    fn root_rect(&self) -> Option<WorldRect> {
        self.stack
            .rect_in_anchor(FrameId(ROOT), &self.world.root_bounds())
    }

    /// Select the spatial neighbour of the selection toward `heading`.
    fn navigate(&mut self, heading: Heading) -> Outcome {
        let from = self
            .selected
            .as_ref()
            .and_then(|node| self.item_of(node))
            .filter(|id| self.index.contains(*id));
        let next = self.controller.move_selection(
            &self.plane,
            &self.index,
            from,
            heading,
            &BTreeSet::new(),
        );
        let Some(next) = next else {
            return Outcome::default();
        };
        let Some(node) = self.entries.get(&next).map(|entry| entry.node.clone()) else {
            return Outcome::default();
        };
        if self.snap.snapped().is_some() {
            return self.snap_to(&node);
        }
        self.select(&node);
        let frame = self
            .controller
            .reveal(&mut self.plane, &self.index, next, self.now);
        Outcome::animate(frame)
    }

    /// After a manual zoom in: snap magnetically onto the panel whose fill zoom the camera
    /// is heading close to.
    fn magnetize(&mut self, at: Option<(f64, f64)>) -> Option<Outcome> {
        let settings = self.world.view().settings.snap;
        if !settings.magnetism || self.snap.snapped().is_some() {
            return None;
        }
        let target = self.plane.target();
        let center = self.plane.center();
        let (sx, sy) = at.unwrap_or(center);
        let (wx, wy) = (
            target.x + (sx - center.0) / target.zoom,
            target.y + (sy - center.1) / target.zoom,
        );
        let candidate = self
            .entries
            .values()
            .filter(|entry| {
                entry.node.is_session()
                    && wx >= entry.rect.x
                    && wx <= entry.rect.right()
                    && wy >= entry.rect.y
                    && wy <= entry.rect.bottom()
            })
            .min_by(|a, b| a.rect.width.total_cmp(&b.rect.width))?;
        let view = self.window.iter().find(|view| view.id == candidate.frame)?;
        let bounds = self.natural_bounds(&candidate.node);
        let shaped = view
            .to_anchor
            .apply_rect(&viewport_shaped(bounds, self.viewport));
        let fill = self.plane.fill_camera(&shaped).zoom;
        let distance = (target.zoom / fill).ln().abs();
        if distance > settings.magnet_threshold {
            return None;
        }
        let node = candidate.node.clone();
        Some(self.snap_to(&node))
    }

    // ---------------------------------------------------------------------------------------
    // Input

    /// Handle one terminal event at `now`.
    pub fn handle_event(&mut self, event: &Event, now: Instant) -> Outcome {
        self.now = now;
        let outcome = match event {
            Event::Key(stroke) => self.key(*stroke, event),
            Event::Paste(_) => self.type_into_selection(event),
            Event::Mouse(mouse) => self.pointer(mouse, event),
            Event::Resize(_) => Outcome::REDRAW,
            _ => Outcome::default(),
        };
        self.after_input(outcome)
    }

    fn key(&mut self, stroke: KeyStroke, event: &Event) -> Outcome {
        if self.overlay.is_some() {
            return self.overlay_key(stroke, event);
        }
        if stroke.key == KeyCode::Escape && self.editor.cancel().is_some() {
            self.preview = None;
            self.editing = false;
            return Outcome::REDRAW;
        }
        if let Some(action) = self.keymap.action(PLANE_SCOPE, stroke) {
            let printable = matches!(stroke.key, KeyCode::Char(_))
                && !stroke.modifiers.alt
                && !stroke.modifiers.ctrl;
            let panel = self.selected_panel();
            let composing = panel.is_some_and(|panel| !panel.composer_text().is_empty());
            let dock = panel.is_some_and(|panel| panel.scope() == DOCK_SCOPE);
            let dock_owns = dock && action == Action::Parent;
            if (!printable || !composing) && !dock_owns {
                return self.plane_action(action);
            }
        }
        self.type_into_selection(event)
    }

    fn selected_panel(&self) -> Option<&SessionPanel> {
        let session = self.selected.as_ref()?.session_id()?;
        self.panels.get(&self.panel_of(session)?)
    }

    fn plane_action(&mut self, action: Action) -> Outcome {
        let now = self.now;
        match action {
            Action::Quit => Outcome {
                quit: true,
                ..Outcome::default()
            },
            Action::Navigate(heading) => self.navigate(heading),
            Action::ZoomIn | Action::ZoomOut => {
                self.snap.release(&mut self.plane, now);
                let selected = self.selected.as_ref().and_then(|node| self.item_of(node));
                let response = if action == Action::ZoomIn {
                    self.controller
                        .zoom_in(&mut self.plane, &self.index, selected, now)
                } else {
                    self.controller
                        .zoom_out(&mut self.plane, &self.index, selected, now)
                };
                if action == Action::ZoomIn
                    && let Some(outcome) = self.magnetize(None)
                {
                    return outcome;
                }
                Outcome::animate(response.next_frame.or_else(|| self.kick()))
            }
            Action::FitAll => {
                self.snap.release(&mut self.plane, now);
                self.fit_all();
                Outcome::animate(self.kick())
            }
            Action::Snap => self
                .selected
                .clone()
                .map_or_else(Outcome::default, |node| self.snap_to(&node)),
            Action::Parent => self.zoom_to_parent(),
            Action::Search => {
                self.overlay = Some(Overlay::search());
                self.refresh_search();
                Outcome::REDRAW
            }
            Action::Settings => {
                let mut overlay = Overlay::settings();
                if let Overlay::Settings(settings) = &mut overlay {
                    settings.describe(&self.world);
                }
                self.overlay = Some(overlay);
                Outcome::REDRAW
            }
            Action::Copy => {
                if self.copy_selection() || self.copy_composer_selection() {
                    Outcome::REDRAW
                } else {
                    Outcome::default()
                }
            }
            Action::CopyItem => {
                if self.copy_item() {
                    Outcome::REDRAW
                } else {
                    Outcome::default()
                }
            }
            _ => Outcome::default(),
        }
    }

    /// Keys and pastes go to the selected session's composer (or its dock).
    fn type_into_selection(&mut self, event: &Event) -> Outcome {
        let Some(session) = self.selected.as_ref().and_then(NodeId::session_id) else {
            if let Event::Key(stroke) = event
                && self.keymap.action(PANEL_SCOPE, *stroke) == Some(Action::Quit)
            {
                return Outcome {
                    quit: true,
                    ..Outcome::default()
                };
            }
            return Outcome::default();
        };
        let id = self.ensure_panel(session);
        let rows = self.transcript_rows(id);
        let Some(panel) = self.panels.get_mut(&id) else {
            return Outcome::default();
        };
        let handled = panel.handle_input(event, &self.keymap, rows, self.now);
        self.run_effects(id, handled.effects, handled.redraw)
    }

    fn pointer(&mut self, mouse: &MouseEvent, event: &Event) -> Outcome {
        let left = matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Drag(MouseButton::Left)
                | MouseEventKind::Up(MouseButton::Left)
        );
        if self.overlay.is_none() && !self.editing && !self.controller.is_pressed() && left {
            let down = matches!(mouse.kind, MouseEventKind::Down(_));
            match self.selection.handle_mouse(&self.scene, *mouse) {
                SelectionOutcome::Armed => {
                    if down {
                        self.armed = Some(*mouse);
                        self.begin_text_selection(mouse.position);
                    }
                    return Outcome::default();
                }
                SelectionOutcome::Changed { auto_scroll } => {
                    self.extend_text_selection(mouse.position, auto_scroll.as_ref(), false);
                    if auto_scroll.is_some() {
                        return Outcome::animate(Some(self.now));
                    }
                    return Outcome::REDRAW;
                }
                SelectionOutcome::Completed => {
                    self.armed = None;
                    self.extend_text_selection(mouse.position, None, false);
                    if let Some(selection) = self.text_selection.as_mut() {
                        selection.dragging = None;
                        selection.scroll = 0;
                    }
                    self.copy_selection();
                    return Outcome::REDRAW;
                }
                SelectionOutcome::Click => {
                    self.text_selection = None;
                    // Not a drag: the press and this release act as an ordinary click.
                    if let Some(down) = self.armed.take() {
                        let pressed = self.pointer_plain(&down, &Event::Mouse(down));
                        return pressed.merge(self.pointer_plain(mouse, event));
                    }
                }
                SelectionOutcome::Cleared => {
                    self.text_selection = None;
                    let outcome = self.pointer_plain(mouse, event);
                    return outcome.merge(Outcome::REDRAW);
                }
                SelectionOutcome::Ignored | SelectionOutcome::Invalidated => {
                    // A press that starts no selection clears the one shown.
                    if down && self.text_selection.take().is_some() {
                        let _ = self.selection.clear();
                        let outcome = self.pointer_plain(mouse, event);
                        return outcome.merge(Outcome::REDRAW);
                    }
                }
            }
        }
        self.pointer_plain(mouse, event)
    }

    /// Start a transcript selection at `point` (where a press armed one).
    fn begin_text_selection(&mut self, point: Point) {
        self.text_selection = None;
        let Some(scope) = self
            .scene
            .initiation_scope(point)
            .map(|scope| scope.id.clone())
        else {
            return;
        };
        let Some(panel) = transcript_panel(&scope) else {
            return;
        };
        let Some(endpoint) = self.scene.endpoint_at_granularity(
            &scope,
            point,
            SelectionAffinity::Before,
            self.selection.granularity(),
        ) else {
            return;
        };
        let anchor =
            LogicalSelectionEndpoint::new(endpoint.content_id.as_str().to_owned(), endpoint.offset);
        self.text_selection = Some(TextSelection {
            panel,
            scope,
            logical: LogicalSelection::collapsed(anchor),
            dragging: Some(point),
            scroll: 0,
            scrolled: None,
        });
    }

    /// Move the selection's end to `point` (resolved in this frame's scene); `auto_scroll`
    /// is the edge scroll the drag asks for (`keep_scroll` leaves the current one).
    fn extend_text_selection(
        &mut self,
        point: Point,
        auto_scroll: Option<&SelectionAutoScrollRequest>,
        keep_scroll: bool,
    ) {
        let Some(selection) = self.text_selection.as_ref() else {
            return;
        };
        let granularity = self.selection.granularity();
        let resolve = |affinity| {
            self.scene
                .endpoint_at_granularity(&selection.scope, point, affinity, granularity)
                .map(|endpoint| {
                    LogicalSelectionEndpoint::new(
                        endpoint.content_id.as_str().to_owned(),
                        endpoint.offset,
                    )
                })
        };
        let focus = self.panels.get(&selection.panel).and_then(|panel| {
            let order = TranscriptOrder::of(panel);
            let before = resolve(SelectionAffinity::Before)?;
            let probe = LogicalSelection::new(selection.logical.anchor().clone(), before.clone());
            // Past the anchor the end takes the boundary after the cell under the pointer.
            if probe.is_reversed(&order) == Some(false) {
                resolve(SelectionAffinity::After).or(Some(before))
            } else {
                Some(before)
            }
        });
        let Some(selection) = self.text_selection.as_mut() else {
            return;
        };
        if let Some(focus) = focus {
            selection.logical.set_focus(focus);
        }
        selection.dragging = Some(point);
        if !keep_scroll {
            selection.scroll = auto_scroll.map_or(0, auto_scroll_rows);
        }
    }

    /// Scroll the transcript a drag rests at the edge of (once per [`AUTO_SCROLL_EVERY`]);
    /// returns whether it keeps scrolling.
    fn auto_scroll(&mut self, now: Instant) -> bool {
        let Some(selection) = self.text_selection.as_mut() else {
            return false;
        };
        if selection.dragging.is_none() || selection.scroll == 0 {
            return false;
        }
        if selection
            .scrolled
            .is_some_and(|last| now.saturating_duration_since(last) < AUTO_SCROLL_EVERY)
        {
            return true;
        }
        selection.scrolled = Some(now);
        let rows = selection.scroll;
        let Some(panel) = self.panels.get_mut(&selection.panel) else {
            return false;
        };
        let viewport = panel
            .transcript
            .list
            .borrow()
            .resolved()
            .map_or(1, |resolved| resolved.viewport_height);
        let _ = panel.transcript.list.get_mut().scroll_by(rows, viewport);
        true
    }

    /// The screen rectangles the selection covers in this frame's scene.
    fn selection_highlights(&self) -> Vec<Rect> {
        let Some(selection) = self.text_selection.as_ref() else {
            return Vec::new();
        };
        let Some(panel) = self.panels.get(&selection.panel) else {
            return Vec::new();
        };
        let mut scene = SelectionScene::default();
        for scope in self.scene.scopes() {
            if scope.id == selection.scope {
                scene.push_scope(scope.clone());
            }
        }
        for fragment in self.scene.fragments() {
            if fragment.scope_id == selection.scope {
                scene.push_fragment(fragment.clone());
            }
        }
        let order = TranscriptOrder::of(panel);
        selection
            .logical
            .highlights(&scene, |content| Some(content.as_str().to_owned()), &order)
    }

    /// Copy the whole transcript item the selection ends in, else the last one shown in the
    /// selected panel with text (a message, or a tool's output); returns whether it copied.
    fn copy_item(&mut self) -> bool {
        let from_selection = self.text_selection.as_ref().and_then(|selection| {
            let item = selection.logical.focus().key.rsplit_once('#')?.0.to_owned();
            Some((selection.panel, Some(item)))
        });
        let Some((id, item)) = from_selection.or_else(|| {
            self.selected
                .as_ref()
                .and_then(|node| self.world.ids.get(node))
                .map(|id| (PanelId(id), None))
        }) else {
            return false;
        };
        let Some(panel) = self.panels.get_mut(&id) else {
            return false;
        };
        let Some(snapshot) = panel.snapshot.as_ref() else {
            return false;
        };
        let items = &snapshot.transcript.items;
        let text = if let Some(item) = item {
            items
                .iter()
                .find(|candidate| candidate.id.get() == item)
                .and_then(crate::copy::item_text)
        } else {
            let shown = panel
                .transcript
                .list
                .borrow()
                .resolved()
                .map(bmux_tui_components::virtual_list::ResolvedPosition::rows);
            items
                .iter()
                .rev()
                .filter(|item| {
                    shown.as_ref().is_none_or(|shown| {
                        panel
                            .transcript
                            .item_rows(item.id.get())
                            .is_some_and(|rows| rows.start < shown.end && shown.start < rows.end)
                    })
                })
                .find_map(crate::copy::item_text)
        };
        let Some(text) = text else {
            return false;
        };
        panel.notice = Some(format!("copied {} characters", text.chars().count()));
        self.host.copy(text);
        true
    }

    /// Copy the transcript selection, if any, to the clipboard; returns whether it copied. Rows
    /// scrolled out of view since they were selected are copied too.
    fn copy_selection(&mut self) -> bool {
        let Some(selection) = self.text_selection.as_ref() else {
            return false;
        };
        if selection.logical.is_collapsed() {
            return false;
        }
        let Some(panel) = self.panels.get_mut(&selection.panel) else {
            return false;
        };
        let order = TranscriptOrder::of(panel);
        let mut text = String::new();
        {
            let texts = panel.transcript.selectable.borrow();
            let mut fragments = selection
                .logical
                .fragments(texts.iter().map(|(key, text)| (key, text.len())), &order);
            fragments.sort_by(|left, right| {
                order
                    .compare_items(&left.key, &right.key)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut previous: Option<&str> = None;
            for fragment in &fragments {
                let Some(part) = texts
                    .get(&fragment.key)
                    .and_then(|source| source.get(fragment.source_range.clone()))
                else {
                    continue;
                };
                if previous.is_some_and(|previous| previous != fragment.key) {
                    text.push('\n');
                }
                text.push_str(part);
                previous = Some(fragment.key.as_str());
            }
        }
        if text.is_empty() {
            return false;
        }
        panel.notice = Some(format!("copied {} characters", text.chars().count()));
        self.host.copy(text);
        true
    }

    /// Copy the selected panel's composer selection, if any; returns whether it copied.
    fn copy_composer_selection(&mut self) -> bool {
        let Some(id) = self
            .selected
            .as_ref()
            .and_then(|node| self.world.ids.get(node))
            .map(PanelId)
        else {
            return false;
        };
        let Some(panel) = self.panels.get_mut(&id) else {
            return false;
        };
        let Some(text) = panel
            .composer
            .borrow()
            .buffer()
            .selected_text()
            .filter(|text| !text.is_empty())
        else {
            return false;
        };
        panel.notice = Some(format!("copied {} characters", text.chars().count()));
        self.host.copy(text);
        true
    }

    #[allow(clippy::too_many_lines)]
    fn pointer_plain(&mut self, mouse: &MouseEvent, event: &Event) -> Outcome {
        let now = self.now;
        if self.overlay.is_some() {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.overlay = None;
                return Outcome::REDRAW;
            }
            return Outcome::default();
        }
        if let Some((strip, panel)) = self.composer_strip_rect(self.viewport)
            && strip.contains(mouse.position)
        {
            return self.strip_pointer(event, strip, panel);
        }
        let wheel = matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        );
        if wheel
            && !mouse.modifiers.ctrl
            && !mouse.modifiers.shift
            && let Some(outcome) = self.scroll_transcript(mouse)
        {
            return outcome;
        }
        if !self.editing && !self.controller.is_pressed() && !wheel {
            let routed = {
                let board = board(
                    &self.entries,
                    &self.world,
                    &self.panels,
                    &self.visuals,
                    &self.theme,
                    &self.keymap,
                    self.motion(),
                );
                let live = &mut self.live;
                self.painted
                    .as_ref()
                    .map(|painted| live.route(event, &board, painted))
            };
            if let Some(routing) = routed
                && let Some(item) = routing.item
            {
                let mut redraw = routing.needs_redraw();
                let rows = self.transcript_rows(PanelId(item.0));
                let effects = if let Some(panel) = self.panels.get_mut(&PanelId(item.0)) {
                    redraw |= panel.transcript.drain_pressed();
                    let handled = panel.drain_dock(rows, self.now);
                    redraw |= handled.redraw;
                    handled.effects
                } else {
                    Vec::new()
                };
                if !effects.is_empty() {
                    let outcome = self.run_effects(PanelId(item.0), effects, true);
                    if let Some(node) = self.entries.get(&item).map(|e| e.node.clone()) {
                        self.select(&node);
                    }
                    return outcome;
                }
                if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                    // A drag in the composer selects its text; the release copies it.
                    redraw |= self.copy_composer_selection();
                }
                if routing.consumed() {
                    if matches!(mouse.kind, MouseEventKind::Down(_))
                        && let Some(node) = self.entries.get(&item).map(|e| e.node.clone())
                    {
                        self.select(&node);
                    }
                    return Outcome::REDRAW;
                }
                if redraw {
                    return Outcome::REDRAW;
                }
            }
        }
        let selected = self.selected.as_ref().and_then(|node| self.item_of(node));
        let expanded = self
            .painted
            .as_ref()
            .map_or_default(|painted| painted.expanded.clone());
        let context = PlaneInputContext::new(&self.index)
            .expanded(&expanded)
            .selected(selected);
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            let grab = if self.plane.is_lock_engaged() {
                None
            } else {
                self.grabs_edit(mouse.position, &context)
            };
            self.editing = grab.is_some();
            // A title row drags the panel; its edge is a resize handle only at the corners.
            if let Some(resize) = self.editor.config.resize.as_mut() {
                resize.edges = grab != Some(Grab::Title);
            }
        }
        let mut next = None;
        let mut edit = None;
        let outcome = if self.editing {
            let response = self.editor.handle_mouse(
                mouse,
                &mut self.plane,
                &mut self.controller,
                &context,
                now,
            );
            if matches!(mouse.kind, MouseEventKind::Up(_)) {
                self.editing = false;
            }
            match response {
                EditResponse::Edit(outcome) => {
                    edit = Some(outcome);
                    PlaneOutcome::Redraw
                }
                EditResponse::Plane(response) => {
                    next = response.next_frame;
                    response.outcome
                }
            }
        } else {
            let response = self
                .controller
                .handle_mouse(mouse, &mut self.plane, &context, now);
            next = response.next_frame;
            response.outcome
        };
        if let Some(edit) = edit {
            self.edited(edit);
        }
        let mut result = Outcome::animate(next);
        result.redraw = outcome.needs_redraw();
        match outcome {
            PlaneOutcome::Click { item, .. } => {
                if let Some(node) = self.entries.get(&item).map(|entry| entry.node.clone()) {
                    if self.world.view().settings.snap.single_click_snaps {
                        return self.snap_to(&node);
                    }
                    self.select(&node);
                    result.redraw = true;
                }
            }
            PlaneOutcome::Activate(item) => {
                if let Some(node) = self.entries.get(&item).map(|entry| entry.node.clone()) {
                    return self.snap_to(&node);
                }
            }
            _ => {}
        }
        if wheel
            && mouse.kind == MouseEventKind::ScrollUp
            && let Some(outcome) = self.magnetize(Some((
                f64::from(mouse.position.x) + 0.5,
                f64::from(mouse.position.y) + 0.5,
            )))
        {
            return outcome;
        }
        // A manual pan or zoom released the lock: the snapped panel eases back.
        if self.snap.snapped().is_some() && self.plane.locked().is_none() {
            self.snap.release(&mut self.plane, now);
            result = result.merge(Outcome::animate(self.kick()));
        }
        result
    }

    /// The authoring gesture a left press at `point` starts: dragging a panel by its title
    /// row, or resizing the hovered panel from a corner or edge handle.
    fn grabs_edit(&self, point: Point, context: &PlaneInputContext<'_>) -> Option<Grab> {
        let handle = self
            .controller
            .hover()
            .and_then(|hovered| self.editor.handles(&self.plane, context, hovered))
            .and_then(|handles| handles.handle_at(point));
        if handle.is_some_and(bmux_tui_components::plane::ResizeHandle::is_corner) {
            return Some(Grab::Handle);
        }
        let title = self
            .plane
            .item_at(&self.index, point.x, point.y)
            .and_then(|item| self.entries.get(&item))
            .filter(|entry| entry.band >= DetailBand::Label)
            .is_some_and(|entry| {
                let (_, top) = self.plane.to_screen(entry.rect.x, entry.rect.y);
                let row = f64::from(point.y);
                row >= top.floor() && row <= top.ceil()
            });
        if title {
            return Some(Grab::Title);
        }
        handle.map(|_| Grab::Handle)
    }

    /// A wheel notch over a panel drawing a transcript scrolls it.
    fn scroll_transcript(&mut self, mouse: &MouseEvent) -> Option<Outcome> {
        let item = self
            .plane
            .item_at(&self.index, mouse.position.x, mouse.position.y)?;
        let entry = self.entries.get(&item)?;
        if !matches!(entry.band, DetailBand::Live | DetailBand::Condensed) {
            return None;
        }
        let panel = self.panels.get_mut(&PanelId(item.0))?;
        panel.snapshot.as_ref()?;
        let rows = panel
            .transcript
            .list
            .borrow()
            .resolved()
            .map_or(1, |resolved| resolved.viewport_height);
        let delta = if mouse.kind == MouseEventKind::ScrollUp {
            panel.paging_failed = false;
            -WHEEL_ROWS
        } else {
            WHEEL_ROWS
        };
        let _ = panel.transcript.list.get_mut().scroll_by(delta, rows);
        if mouse.kind == MouseEventKind::ScrollUp
            && entry.band == DetailBand::Live
            && self.live_follow != Some(panel.id)
        {
            panel.refuse_older();
        }
        Some(Outcome::REDRAW)
    }

    /// An authoring gesture: previews while dragging, pins and sizes when dropped.
    fn edited(&mut self, edit: EditOutcome) {
        match edit {
            EditOutcome::Moving { item, x, y } => {
                if let Some(entry) = self.entries.get(&item) {
                    self.preview = Some((
                        item,
                        WorldRect::new(x, y, entry.rect.width, entry.rect.height),
                    ));
                }
            }
            EditOutcome::Resizing { item, rect, .. } => self.preview = Some((item, rect)),
            EditOutcome::Moved { item, x, y } => {
                self.preview = None;
                if let Some(entry) = self.entries.get(&item).cloned() {
                    let rect = WorldRect::new(x, y, entry.rect.width, entry.rect.height);
                    self.commit_edit(&entry, rect, false);
                }
            }
            EditOutcome::Resized { item, rect } => {
                self.preview = None;
                if let Some(entry) = self.entries.get(&item).cloned() {
                    self.commit_edit(&entry, rect, true);
                }
            }
            EditOutcome::Cancelled => self.preview = None,
            EditOutcome::Connecting { .. } | EditOutcome::Connected { .. } => {}
        }
    }

    /// Pin `entry`'s node at `rect` (anchor coordinates) in its containing frame, and store
    /// its size when `resized`. Resizing an inline child only stores its size. Saved with the
    /// active view.
    fn commit_edit(&mut self, entry: &Entry, rect: WorldRect, resized: bool) {
        let Some(parent) = self.stack.frame(entry.frame).and_then(|frame| frame.parent) else {
            return;
        };
        let Some(map) = self.stack.between(self.stack.anchor(), parent) else {
            return;
        };
        let local = map.apply_rect(&rect);
        let policy = self.world.view().settings.child_placement;
        let frame = if parent.0 == ROOT {
            AtlasFrame::Root
        } else {
            match self.world.ids.node(parent.0) {
                Some(node) => AtlasFrame::Node(node.clone()),
                None => return,
            }
        };
        let inline = parent.0 != ROOT && policy == ChildPlacementPolicy::InlineAtSpawn;
        let node = entry.node.clone();
        let view = self.world.view_mut();
        if resized {
            view.set_size(
                node.clone(),
                policy,
                Some(ModelSize::new(local.width, local.height)),
            );
        }
        if !(inline && resized) {
            view.set_pin(PinnedPlacement {
                node,
                policy,
                frame,
                position: ModelPoint::new(local.x, local.y),
            });
        }
        self.save_views();
    }

    fn save_views(&mut self) {
        if let Some(path) = &self.state_path
            && let Err(error) = bcode_atlas::persistence::save_view_state(path, &self.world.views)
        {
            self.notice = Some(format!("view not saved: {error}"));
        }
    }

    /// Rows of `id`'s transcript viewport, from its last layout.
    fn transcript_rows(&self, id: PanelId) -> u64 {
        self.panels
            .get(&id)
            .and_then(|panel| panel.transcript.list.borrow().resolved())
            .map_or_else(
                || u64::from(self.plane.viewport().height),
                |resolved| resolved.viewport_height,
            )
    }

    fn run_effects(&self, id: PanelId, effects: Vec<Effect>, redraw: bool) -> Outcome {
        let mut outcome = Outcome {
            redraw,
            ..Outcome::default()
        };
        for effect in effects {
            match effect {
                Effect::Quit => outcome.quit = true,
                Effect::Dispatch(dispatch) => self.host.dispatch(id, *dispatch),
                Effect::Feed(command) => self.host.feed(id, command),
            }
        }
        outcome
    }

    fn after_input(&mut self, outcome: Outcome) -> Outcome {
        outcome.merge(self.request_pages())
    }

    /// The frame painted last reached the terminal at `now`: its requests can be decided after
    /// [`crate::panel::DOCK_GUARD`], and it may show the top of the loaded history.
    pub fn frame_committed(&mut self, now: Instant) -> Outcome {
        self.now = now;
        for panel in self.panels.values_mut() {
            panel.frame_committed(now);
        }
        self.request_pages()
    }

    /// Ask for an older page when the reader of the selected panel nears the top of the loaded
    /// history (only its live follow can page). Call after each committed frame too: a resize or
    /// a short window can reveal the top without input.
    pub fn request_pages(&mut self) -> Outcome {
        let effect = self.live_follow.and_then(|id| {
            let effect = self.panels.get_mut(&id)?.wants_older()?;
            Some((id, effect))
        });
        effect.map_or_else(Outcome::default, |(id, effect)| {
            self.run_effects(id, vec![effect], true)
        })
    }

    // ---------------------------------------------------------------------------------------
    // Overlays

    fn overlay_key(&mut self, stroke: KeyStroke, event: &Event) -> Outcome {
        let Some(overlay) = self.overlay.as_mut() else {
            return Outcome::default();
        };
        match overlay {
            Overlay::Search(search) => match stroke.key {
                KeyCode::Escape => self.overlay = None,
                KeyCode::Up => search.cursor = search.cursor.saturating_sub(1),
                KeyCode::Down => {
                    search.cursor = (search.cursor + 1).min(search.hits.len().saturating_sub(1));
                }
                KeyCode::Enter => {
                    let hit = search.hits.get(search.cursor).map(|hit| hit.node.clone());
                    self.overlay = None;
                    if let Some(node) = hit {
                        return self.fly_to_hit(&node);
                    }
                }
                _ => {
                    if search.edit(event) {
                        self.search_daemon();
                        self.refresh_search();
                    }
                }
            },
            Overlay::Settings(settings) => match stroke.key {
                KeyCode::Escape => self.overlay = None,
                KeyCode::Up => settings.cursor = settings.cursor.saturating_sub(1),
                KeyCode::Down => {
                    settings.cursor = (settings.cursor + 1).min(Setting::ALL.len() - 1);
                }
                KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                    let setting = Setting::ALL[settings.cursor];
                    self.apply_setting(setting, true);
                }
                KeyCode::Left => {
                    let setting = Setting::ALL[settings.cursor];
                    self.apply_setting(setting, false);
                }
                _ => {}
            },
        }
        if let Some(Overlay::Settings(settings)) = self.overlay.as_mut() {
            settings.describe(&self.world);
        }
        Outcome::REDRAW
    }

    /// Ask the daemon's catalog for every session matching the search query (a bounded,
    /// read-only page); loaded sessions are matched locally meanwhile.
    fn search_daemon(&mut self) {
        let Some(Overlay::Search(search)) = self.overlay.as_mut() else {
            return;
        };
        let text = search.query().trim().to_owned();
        self.search_serial += 1;
        search.error = None;
        search.searching = !text.is_empty();
        if text.is_empty() {
            search.found.clear();
            return;
        }
        let scope = self.world.coordinator.config().scope.clone();
        self.host
            .search_sessions(self.search_serial, scope, text, SEARCH_LIMIT);
    }

    /// The summary of `session` the plane or a search lookup knows.
    fn known_summary(&self, session: SessionId) -> Option<&SessionSummary> {
        self.world
            .graph
            .session(session)
            .map(|node| &node.summary)
            .or_else(|| match self.lookups.get(&session) {
                Some(Lookup::Found(summary)) => Some(summary),
                _ => None,
            })
    }

    /// `session`'s known ancestors, nearest first (at most [`MAX_ANCESTRY`]), and the first
    /// ancestor that is not known yet.
    fn ancestors(&self, session: SessionId) -> (Vec<&SessionSummary>, Option<SessionId>) {
        let mut chain: Vec<&SessionSummary> = Vec::new();
        let mut next = self
            .known_summary(session)
            .and_then(|summary| summary.parent_id);
        while let Some(parent) = next {
            if chain.len() == MAX_ANCESTRY || chain.iter().any(|known| known.id == parent) {
                break;
            }
            let Some(summary) = self.known_summary(parent) else {
                return (chain, Some(parent));
            };
            chain.push(summary);
            next = summary.parent_id;
        }
        (chain, None)
    }

    /// Look `session` up unless it is known, already asked for, failed, or too many lookups
    /// run.
    fn resolve(&mut self, session: SessionId) {
        if self.known_summary(session).is_some() || self.lookups.contains_key(&session) {
            return;
        }
        let pending = self
            .lookups
            .values()
            .filter(|lookup| matches!(lookup, Lookup::Pending))
            .count();
        if pending >= MAX_RESOLVING {
            return;
        }
        if self.lookups.len() >= MAX_LOOKUPS {
            self.lookups
                .retain(|_, lookup| matches!(lookup, Lookup::Pending));
        }
        self.lookups.insert(session, Lookup::Pending);
        self.host.resolve_session(session);
    }

    fn search_hit(&self, summary: &SessionSummary) -> SearchHit {
        let title = summary
            .title()
            .map_or_else(|| short_id(&summary.id.to_string()), str::to_owned);
        let (chain, missing) = self.ancestors(summary.id);
        let mut ancestry: Vec<String> = chain
            .iter()
            .rev()
            .map(|ancestor| {
                ancestor
                    .title()
                    .map_or_else(|| short_id(&ancestor.id.to_string()), str::to_owned)
            })
            .collect();
        if missing.is_some() {
            ancestry.insert(0, "…".to_owned());
        }
        SearchHit {
            node: NodeId::Session(summary.id),
            title,
            detail: summary.working_directory.display().to_string(),
            ancestry,
            updated: summary.updated_at_ms,
        }
    }

    /// Rebuild the search hits: loaded sessions matching the query, and whatever the daemon
    /// found, newest first, each with its ancestry (looked up as needed).
    fn refresh_search(&mut self) {
        let Some(Overlay::Search(search)) = self.overlay.as_ref() else {
            return;
        };
        let query = search.query().to_lowercase();
        let matches = |summary: &SessionSummary| {
            let title = summary.title().unwrap_or_default();
            let haystack = format!(
                "{title} {} {}",
                summary.working_directory.display(),
                summary.id
            )
            .to_lowercase();
            query.is_empty() || haystack.contains(&query)
        };
        let mut found: BTreeMap<SessionId, &SessionSummary> = self
            .world
            .graph
            .sessions()
            .filter(|node| {
                self.world
                    .layout
                    .nodes
                    .contains_key(&NodeId::Session(node.id()))
            })
            .map(|node| &node.summary)
            .filter(|summary| matches(summary))
            .map(|summary| (summary.id, summary))
            .collect();
        for summary in &search.found {
            if matches(summary) {
                found.entry(summary.id).or_insert(summary);
            }
        }
        let mut summaries: Vec<&SessionSummary> = found.into_values().collect();
        summaries.sort_by_key(|summary| (std::cmp::Reverse(summary.updated_at_ms), summary.id));
        summaries.truncate(SHOWN_HITS);
        let hits: Vec<SearchHit> = summaries
            .iter()
            .map(|summary| self.search_hit(summary))
            .collect();
        let missing: Vec<SessionId> = summaries
            .iter()
            .filter_map(|summary| self.ancestors(summary.id).1)
            .collect();
        for session in missing {
            self.resolve(session);
        }
        if let Some(Overlay::Search(search)) = self.overlay.as_mut() {
            search.cursor = search.cursor.min(hits.len().saturating_sub(1));
            search.hits = hits;
        }
    }

    /// Fly to a search hit: at once when it is laid out; otherwise once its ancestors are
    /// known, by adding them (outermost first) and it to the plane as directly read
    /// summaries, which leaves catalog and child paging alone.
    fn fly_to_hit(&mut self, node: &NodeId) -> Outcome {
        if self.world.layout.nodes.contains_key(node) {
            return self.snap_to(node);
        }
        let NodeId::Session(session) = node else {
            return Outcome::default();
        };
        let session = *session;
        let Some(target) = self.known_summary(session).cloned() else {
            self.notice = Some("that session is no longer known".to_owned());
            return Outcome::REDRAW;
        };
        let (chain, missing) = self.ancestors(session);
        if let Some(missing) = missing {
            if matches!(self.lookups.get(&missing), Some(Lookup::Failed)) {
                self.awaiting = None;
                self.notice = Some("could not read that session's parent".to_owned());
                return Outcome::REDRAW;
            }
            self.awaiting = Some(session);
            self.resolve(missing);
            return Outcome::REDRAW;
        }
        let ancestors: Vec<SessionSummary> = chain
            .iter()
            .rev()
            .filter(|summary| self.world.graph.session(summary.id).is_none())
            .map(|summary| (*summary).clone())
            .collect();
        self.awaiting = None;
        for summary in ancestors.into_iter().chain(std::iter::once(target)) {
            self.world.apply(WorldUpdate::Known(Box::new(summary)));
        }
        self.selected = Some(node.clone());
        self.pending_fly = Some(node.clone());
        Outcome::REDRAW
    }

    fn search_answered(&mut self, serial: u64, result: Result<Vec<SessionSummary>, String>) {
        if serial != self.search_serial {
            return;
        }
        let Some(Overlay::Search(search)) = self.overlay.as_mut() else {
            return;
        };
        search.searching = false;
        match result {
            Ok(mut summaries) => {
                summaries.truncate(SEARCH_LIMIT);
                search.found.clone_from(&summaries);
                search.error = None;
                if self.lookups.len() + summaries.len() > MAX_LOOKUPS {
                    self.lookups
                        .retain(|_, lookup| matches!(lookup, Lookup::Pending));
                }
                for summary in summaries {
                    self.lookups
                        .insert(summary.id, Lookup::Found(Box::new(summary)));
                }
            }
            Err(error) => {
                search.found.clear();
                search.error = Some(error);
            }
        }
        self.refresh_search();
    }

    fn resolved(&mut self, session: SessionId, result: Result<Box<SessionSummary>, String>) {
        if !self.lookups.contains_key(&session) {
            return;
        }
        let lookup = result.map_or(Lookup::Failed, |summary| {
            if summary.id == session {
                Lookup::Found(summary)
            } else {
                Lookup::Failed
            }
        });
        self.lookups.insert(session, lookup);
        self.refresh_search();
        if let Some(target) = self.awaiting {
            let _ = self.fly_to_hit(&NodeId::Session(target));
        }
    }

    fn apply_setting(&mut self, setting: Setting, forward: bool) {
        let presets: Vec<(String, bcode_atlas_models::ViewSettings)> = self
            .world
            .plugins
            .view_presets()
            .into_iter()
            .map(|(_, preset)| (preset.label.clone(), preset.settings.clone()))
            .collect();
        if setting.apply(&mut self.world, forward, &presets) {
            self.world.rearrange();
            self.world.slots.clear();
            self.snap.release(&mut self.plane, self.now);
            for panel in self.panels.values_mut() {
                panel.transcript.set_reserved(BTreeMap::new());
            }
        }
        self.save_views();
    }

    // ---------------------------------------------------------------------------------------
    // Messages

    /// Handle one message from the client runtime.
    pub fn handle_message(&mut self, message: AppMessage) -> Outcome {
        match message {
            AppMessage::Feed { panel, update } => {
                let effects = self.feed_update(panel, update);
                let outcome = self.run_effects(panel, effects, true);
                self.after_input(outcome)
            }
            AppMessage::Copied(copied) => {
                if !matches!(copied, crate::copy::Copied::Clipboard { .. }) {
                    self.notice = Some(copied.notice());
                }
                Outcome::REDRAW
            }
            AppMessage::SearchResults { serial, result } => {
                self.search_answered(serial, result);
                Outcome::REDRAW
            }
            AppMessage::Resolved { session, result } => {
                self.resolved(session, result);
                Outcome::REDRAW
            }
            AppMessage::Settled {
                panel,
                label,
                request,
                error,
            } => {
                if let Some(state) = self.panels.get_mut(&panel) {
                    state.action_settled(label, request.as_deref(), error);
                }
                Outcome::REDRAW
            }
            AppMessage::Completion(completion) => {
                let step = self.world.coordinator.complete(*completion, self.now_ms());
                self.apply_step(step);
                Outcome::REDRAW
            }
            AppMessage::Plugin(completion) => {
                let now_ms = self.now_ms();
                // Groupings and provider descriptions place sessions; decorations do not
                // (node changes move the graph's own structure revision).
                if matches!(
                    completion.task,
                    PluginTask::Describe { .. } | PluginTask::Group { .. }
                ) {
                    self.world.invalidate_layout();
                }
                self.world
                    .plugins
                    .complete(*completion, now_ms, &mut self.world.graph);
                let graph = &self.world.graph;
                self.visuals
                    .retain(|node| graph.plugin_node(node).is_some());
                Outcome::REDRAW
            }
            AppMessage::PluginNotifications(snapshot) => {
                // Providers may have come or gone, and with them groupers.
                self.world.invalidate_layout();
                self.world
                    .plugins
                    .apply_notifications(&snapshot, &mut self.world.graph);
                let graph = &self.world.graph;
                self.visuals
                    .retain(|node| graph.plugin_node(node).is_some());
                Outcome::REDRAW
            }
            AppMessage::PluginNotificationsLost => {
                self.world.plugins.notifications_lost();
                Outcome::REDRAW
            }
            AppMessage::Visual {
                node,
                revision,
                result,
            } => {
                let changed = self.visuals.complete(&node, revision, result);
                Outcome {
                    redraw: changed,
                    ..Outcome::default()
                }
            }
        }
    }

    fn feed_update(&mut self, panel: PanelId, update: FeedUpdate) -> Vec<Effect> {
        let now_ms = self.now_ms();
        let session = self.world.ids.session(panel);
        match update {
            FeedUpdate::Snapshot(snapshot) => {
                let first = self
                    .panels
                    .get(&panel)
                    .is_some_and(|state| state.snapshot.is_none());
                if first && let Some(session) = session {
                    let step = self.world.coordinator.complete(
                        Completion::WindowOpened {
                            session,
                            result: Ok(()),
                        },
                        now_ms,
                    );
                    self.apply_step(step);
                }
                self.panels
                    .get_mut(&panel)
                    .map_or_else(Vec::new, |state| state.apply_snapshot(snapshot))
            }
            FeedUpdate::Draft(draft) => {
                if let Some(state) = self.panels.get_mut(&panel)
                    && state.composer_text().is_empty()
                {
                    state.set_composer_text(&draft);
                }
                Vec::new()
            }
            FeedUpdate::PageSettled { error } => {
                if let Some(state) = self.panels.get_mut(&panel) {
                    state.page_settled(error);
                }
                Vec::new()
            }
            FeedUpdate::Failed { message } => {
                if let Some(session) = session {
                    let step = self.world.coordinator.complete(
                        Completion::WindowOpened {
                            session,
                            result: Err(bcode_atlas::source::SourceError::failed(
                                "feed",
                                message.clone(),
                            )),
                        },
                        now_ms,
                    );
                    self.apply_step(step);
                }
                self.followed.remove(&panel);
                if self.live_follow == Some(panel) {
                    self.live_follow = None;
                }
                if let Some(state) = self.panels.get_mut(&panel) {
                    state.failed = Some(message);
                    state.feed_changed();
                }
                Vec::new()
            }
            FeedUpdate::Children(children) => {
                if let Some(parent) = session {
                    for (child, anchor) in children {
                        self.world.apply(WorldUpdate::ChildSpawned {
                            parent,
                            child: None,
                            child_id: child,
                            anchor: Some(anchor),
                        });
                    }
                }
                Vec::new()
            }
            FeedUpdate::Dormant(dormant) => {
                if let Some(state) = self.panels.get_mut(&panel) {
                    state.dormant = dormant;
                }
                Vec::new()
            }
        }
    }

    fn apply_step(&mut self, step: bcode_atlas::coordinator::Step) {
        for update in step.updates {
            self.world.apply(update);
        }
        self.route_commands(step.commands);
    }
}
