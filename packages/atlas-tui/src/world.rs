//! The renderer side of the Atlas core: the world graph, view state, layout, residency plan
//! and data coordination, and their mapping onto the BMUX plane's frames and items.
//!
//! Identities: every node gets a small stable number ([`Ids`]) used as its plane item, its
//! frame in the [`FrameStack`] and (for sessions) its [`PanelId`]. The root frame is
//! [`ROOT`]. Numbers are never reused within a run, so a node's plane identity never changes.

use std::collections::{BTreeMap, BTreeSet};

use bcode_atlas::coordinator::{Command, Coordinator, CoordinatorConfig};
use bcode_atlas::graph::{GraphLimits, WorldGraph, WorldUpdate};
use bcode_atlas::grouping::zone_label;
use bcode_atlas::layout::{Layout, LayoutConfig, LayoutEngine, LayoutInput};
use bcode_atlas::planner::{
    CameraVelocity, CameraView, PlanNode, PlannerInput, ResidencyBudgets, TierPlan, plan,
};
use bcode_atlas::plugins::{AtlasPlugins, PluginLimits};
use bcode_atlas::source::SourceCapabilities;
use bcode_atlas_models::{
    AtlasViewState, DataTier, DetailBand, FrameId as AtlasFrame, NamedView, NodeId, Rect, Size,
    ZoneKey,
};
use bcode_session_models::{SessionDiscoveryScope, SessionId};
use bmux_tui::geometry::Rect as ScreenRect;
use bmux_tui_components::plane::{
    Frame, FrameId, FrameStack, FrameView, PlaneCamera, PlaneState, WorldBounds, WorldRect,
    WorldTransform,
};

use crate::panel::PanelId;

/// The plane number of the root frame (zones and top-level panels).
pub const ROOT: u64 = 0;

/// The name of the view used when the state names none.
pub const DEFAULT_VIEW: &str = "All sessions";

/// Stable plane numbers of nodes.
#[derive(Debug, Default)]
pub struct Ids {
    by_node: BTreeMap<NodeId, u64>,
    by_id: BTreeMap<u64, NodeId>,
    next: u64,
}

impl Ids {
    /// The number of `node`, assigning the next one on first sight.
    pub fn id(&mut self, node: &NodeId) -> u64 {
        if let Some(id) = self.by_node.get(node) {
            return *id;
        }
        self.next += 1;
        let id = self.next;
        self.by_node.insert(node.clone(), id);
        self.by_id.insert(id, node.clone());
        id
    }

    /// The number of `node`, when it has one.
    #[must_use]
    pub fn get(&self, node: &NodeId) -> Option<u64> {
        self.by_node.get(node).copied()
    }

    /// The node numbered `id`.
    #[must_use]
    pub fn node(&self, id: u64) -> Option<&NodeId> {
        self.by_id.get(&id)
    }

    /// The panel of `session`.
    pub fn panel(&mut self, session: SessionId) -> PanelId {
        PanelId(self.id(&NodeId::Session(session)))
    }

    /// The session of `panel`.
    #[must_use]
    pub fn session(&self, panel: PanelId) -> Option<SessionId> {
        self.node(panel.0).and_then(NodeId::session_id)
    }
}

/// Convert a models rectangle to a plane rectangle.
#[must_use]
pub const fn world_rect(rect: Rect) -> WorldRect {
    WorldRect::new(rect.x, rect.y, rect.width, rect.height)
}

/// Convert a plane rectangle to a models rectangle.
#[must_use]
pub const fn model_rect(rect: WorldRect) -> Rect {
    Rect::new(rect.x, rect.y, rect.width, rect.height)
}

/// A zone drawn this frame, in anchor coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawnZone {
    /// The zone.
    pub key: ZoneKey,
    /// Its label.
    pub label: String,
    /// Its rectangle in anchor coordinates.
    pub rect: WorldRect,
    /// Top-level nodes (panels and plugin nodes) centred within it, those of nested zones
    /// included.
    pub count: usize,
    /// Index of its outermost zone among the outermost zones (its hue).
    pub outer: usize,
}

/// A zone of the current layout, in root-frame coordinates (computed once per layout).
#[derive(Debug, Clone, PartialEq)]
struct LaidOutZone {
    key: ZoneKey,
    label: String,
    rect: Rect,
    count: usize,
    outer: usize,
}

/// Work counters: how often the expensive steps ran and how much they touched. Regression
/// checks bound these rather than wall-clock time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkStats {
    /// Layout passes.
    pub relayouts: u64,
    /// Nodes placed by the last layout.
    pub laid_out_nodes: usize,
    /// Passes that placed only the children of parents whose measured slots changed.
    pub child_placements: u64,
    /// Frame syncs into the frame stack (one per layout).
    pub frame_syncs: u64,
    /// Planning passes.
    pub plans: u64,
    /// Nodes the last planning pass considered.
    pub planned_nodes: usize,
    /// Most nodes any planning pass considered.
    pub max_planned_nodes: usize,
    /// Nodes the last plan keeps (wanted, granted or warm).
    pub plan_size: usize,
}

/// What [`World::relayout`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relayout {
    /// Nothing.
    None,
    /// The whole layout.
    Full,
    /// Only these children's placements in their parents.
    Children(Vec<NodeId>),
}

/// The world and its plan.
pub struct World {
    /// Sessions known so far.
    pub graph: WorldGraph,
    engine: LayoutEngine,
    /// The current layout.
    pub layout: Layout,
    /// Persisted view state (named views, pins and sizes).
    pub views: AtlasViewState,
    /// Plugin contributions.
    pub plugins: AtlasPlugins,
    /// Data coordination.
    pub coordinator: Coordinator,
    /// The last residency plan.
    pub plan: TierPlan,
    /// Inline child slots measured from parents' transcripts, in parent panel cells, keyed by
    /// (parent, child).
    pub slots: BTreeMap<(SessionId, SessionId), Rect>,
    /// Plane numbers.
    pub ids: Ids,
    laid_out: Option<(u64, u64)>,
    view_revision: u64,
    frames: BTreeSet<u64>,
    zones: Vec<LaidOutZone>,
    /// Parents whose children's slots changed since the last layout.
    renest: BTreeSet<SessionId>,
    /// Work counters.
    pub stats: WorkStats,
}

impl World {
    /// A world showing `scope`, with persisted `views`, over a source of `capabilities`.
    #[must_use]
    pub fn new(
        views: AtlasViewState,
        scope: SessionDiscoveryScope,
        capabilities: SourceCapabilities,
    ) -> Self {
        Self::with_budgets(views, scope, capabilities, ResidencyBudgets::default())
    }

    /// [`Self::new`] with residency `budgets` (for example raised to what the daemon granted).
    #[must_use]
    pub fn with_budgets(
        views: AtlasViewState,
        scope: SessionDiscoveryScope,
        capabilities: SourceCapabilities,
        budgets: ResidencyBudgets,
    ) -> Self {
        let mut config = CoordinatorConfig::new(scope);
        config.budgets = budgets;
        let mut views = views;
        if views.active_view.is_none() {
            views.active_view = Some(DEFAULT_VIEW.to_owned());
        }
        let key = views.active_view.clone().unwrap_or_default();
        let _ = views.view_mut(&key);
        Self {
            graph: WorldGraph::new(GraphLimits::default()),
            engine: LayoutEngine::new(LayoutConfig::default()),
            layout: Layout::default(),
            views,
            plugins: AtlasPlugins::new(PluginLimits::default()),
            coordinator: Coordinator::new(config, capabilities),
            plan: TierPlan::default(),
            slots: BTreeMap::new(),
            ids: Ids::default(),
            laid_out: None,
            view_revision: 0,
            frames: BTreeSet::new(),
            zones: Vec::new(),
            renest: BTreeSet::new(),
            stats: WorkStats::default(),
        }
    }

    /// The active view's name.
    #[must_use]
    pub fn view_name(&self) -> &str {
        self.views.active_view.as_deref().unwrap_or(DEFAULT_VIEW)
    }

    /// The active view.
    #[must_use]
    pub fn view(&self) -> &NamedView {
        static FALLBACK: std::sync::OnceLock<NamedView> = std::sync::OnceLock::new();
        self.views
            .active()
            .unwrap_or_else(|| FALLBACK.get_or_init(|| NamedView::new(DEFAULT_VIEW)))
    }

    /// The active view, to change it; the next layout applies the change.
    pub fn view_mut(&mut self) -> &mut NamedView {
        self.view_revision += 1;
        let key = self.view_name().to_owned();
        self.views.view_mut(&key)
    }

    /// Switch to the view `name`, created with `settings` (else the current settings) when
    /// it does not exist yet.
    pub fn switch_view(&mut self, name: &str, settings: Option<bcode_atlas_models::ViewSettings>) {
        if !self.views.views.contains_key(name) {
            let settings = settings.unwrap_or_else(|| self.view().settings.clone());
            let view = self.views.view_mut(name);
            view.settings = settings;
        }
        self.views.active_view = Some(name.to_owned());
        self.view_revision += 1;
        self.engine.reset();
    }

    /// Forget remembered arrangement so the next layout compacts (after a grouping or
    /// placement change).
    pub fn rearrange(&mut self) {
        self.engine.reset();
        self.view_revision += 1;
    }

    /// The layout configuration.
    #[must_use]
    pub const fn layout_config(&self) -> &LayoutConfig {
        self.engine.config()
    }

    /// The inline slot height of `child` in parent cells.
    #[must_use]
    pub fn inline_slot_height(&self, child: SessionId) -> f64 {
        self.engine.inline_slot_height(self.view(), child)
    }

    /// Lay out again on the next frame (for example after plugin groupings changed).
    pub const fn invalidate_layout(&mut self) {
        self.view_revision += 1;
    }

    /// Apply one update to the graph.
    pub fn apply(&mut self, update: WorldUpdate) {
        let _ = self.graph.apply(update);
    }

    /// Replace the measured inline slots; returns whether any changed.
    ///
    /// A slot that moved by no more than its parent's `tolerance` (in parent cells; half a
    /// screen cell at the zoom it was measured at) keeps its previous rectangle: measurements
    /// are quantized to screen cells, so smaller differences are noise that would only lay
    /// the children out again. Parents whose slots changed have their children placed again
    /// on the next [`Self::relayout`], without a whole layout pass.
    pub fn set_slots(
        &mut self,
        mut slots: BTreeMap<(SessionId, SessionId), Rect>,
        tolerance: &dyn Fn(SessionId) -> f64,
    ) -> bool {
        let mut changed = BTreeSet::new();
        for (key, rect) in &mut slots {
            let tolerance = tolerance(key.0).max(0.01);
            match self.slots.get(key) {
                Some(old)
                    if (old.x - rect.x).abs() <= tolerance
                        && (old.y - rect.y).abs() <= tolerance
                        && (old.width - rect.width).abs() <= tolerance
                        && (old.height - rect.height).abs() <= tolerance =>
                {
                    *rect = *old;
                }
                _ => {
                    changed.insert(key.0);
                }
            }
        }
        changed.extend(
            self.slots
                .keys()
                .filter(|key| !slots.contains_key(key))
                .map(|key| key.0),
        );
        if changed.is_empty() {
            return false;
        }
        self.slots = slots;
        self.renest.extend(changed);
        true
    }

    /// Lay out again when the graph's structure or the view changed, or place the children
    /// of parents whose measured slots changed; returns what changed. `now_ms` is Unix time in
    /// milliseconds, for age filters.
    pub fn relayout(&mut self, now_ms: u64) -> Relayout {
        let key = (self.graph.structure_revision(), self.view_revision);
        if self.laid_out == Some(key) {
            if self.renest.is_empty() {
                return Relayout::None;
            }
            let parents = std::mem::take(&mut self.renest);
            let view = self.view().clone();
            let input = LayoutInput {
                graph: &self.graph,
                view: &view,
                slots: &self.slots,
                plugins: &self.plugins,
                now_ms,
            };
            let mut children = Vec::new();
            for parent in parents {
                children.extend(self.engine.place_children(
                    &input,
                    &NodeId::Session(parent),
                    &mut self.layout,
                ));
            }
            self.stats.child_placements += 1;
            return Relayout::Children(children);
        }
        self.laid_out = Some(key);
        self.renest.clear();
        let view = self
            .views
            .active()
            .cloned()
            .unwrap_or_else(|| NamedView::new(DEFAULT_VIEW));
        let input = LayoutInput {
            graph: &self.graph,
            view: &view,
            slots: &self.slots,
            plugins: &self.plugins,
            now_ms,
        };
        self.layout = self.engine.layout(&input);
        for node in self.layout.nodes.keys() {
            let _ = self.ids.id(node);
        }
        self.zones = self.laid_out_zones();
        self.stats.relayouts += 1;
        self.stats.laid_out_nodes = self.layout.nodes.len();
        Relayout::Full
    }

    /// The extent of the root frame: every zone and top-level node.
    #[must_use]
    pub fn root_bounds(&self) -> WorldRect {
        let mut bounds: Option<Rect> = None;
        for placement in self.layout.nodes.values() {
            if placement.frame == AtlasFrame::Root {
                bounds = Some(bounds.map_or(placement.rect, |b| b.union(placement.rect)));
            }
        }
        bounds.map_or(WorldRect::new(0.0, 0.0, 120.0, 40.0), world_rect)
    }

    /// Bring `stack`'s frames up to the layout (parents first), removing frames that left it.
    /// Returns the transform applied to `state` when the anchor's frame went away.
    pub fn sync_frames(
        &mut self,
        stack: &mut FrameStack,
        state: &mut PlaneState,
    ) -> Option<WorldTransform> {
        self.stats.frame_syncs += 1;
        let _ = stack.set_frame(FrameId(ROOT), Frame::root(self.root_bounds()));
        let mut frames: Vec<(&AtlasFrame, &bcode_atlas::layout::Frame)> = self
            .layout
            .frames
            .iter()
            .filter(|(id, _)| **id != AtlasFrame::Root)
            .collect();
        frames.sort_by_key(|(_, frame)| frame.depth);
        let mut wanted = BTreeSet::new();
        let mut map = None;
        for (id, frame) in frames {
            let AtlasFrame::Node(node) = id else {
                continue;
            };
            let parent = match frame.parent.as_ref() {
                None | Some(AtlasFrame::Root) => ROOT,
                Some(AtlasFrame::Node(parent)) => match self.ids.get(parent) {
                    Some(parent) => parent,
                    None => continue,
                },
            };
            let number = self.ids.id(node);
            let transform = frame.transform;
            if !(transform.scale.is_finite() && transform.scale > 0.0) {
                continue;
            }
            let placement = WorldTransform::new(
                transform.scale,
                transform.translate_x,
                transform.translate_y,
            );
            let bounds = WorldRect::new(0.0, 0.0, frame.natural.width, frame.natural.height);
            if stack.set_frame(
                FrameId(number),
                Frame::nested(FrameId(parent), placement, bounds),
            ) {
                wanted.insert(number);
            }
        }
        let removed: Vec<u64> = self.frames.difference(&wanted).copied().collect();
        for id in removed {
            if stack.frame(FrameId(id)).is_some()
                && let Some(applied) = stack.remove(FrameId(id), state)
            {
                map = Some(applied);
            }
        }
        self.frames = wanted;
        map
    }

    /// Move the frames of `children` (placed again by [`Self::relayout`]) in `stack`.
    pub fn sync_children(&self, stack: &mut FrameStack, children: &[NodeId]) {
        for child in children {
            let Some(frame) = self.layout.frames.get(&AtlasFrame::Node(child.clone())) else {
                continue;
            };
            let parent = match frame.parent.as_ref() {
                None | Some(AtlasFrame::Root) => ROOT,
                Some(AtlasFrame::Node(parent)) => match self.ids.get(parent) {
                    Some(parent) => parent,
                    None => continue,
                },
            };
            let (Some(number), transform) = (self.ids.get(child), frame.transform) else {
                continue;
            };
            if !(transform.scale.is_finite() && transform.scale > 0.0) {
                continue;
            }
            let placement = WorldTransform::new(
                transform.scale,
                transform.translate_x,
                transform.translate_y,
            );
            let bounds = WorldRect::new(0.0, 0.0, frame.natural.width, frame.natural.height);
            let _ = stack.set_frame(
                FrameId(number),
                Frame::nested(FrameId(parent), placement, bounds),
            );
        }
    }

    /// The zones of the current layout with their member counts, in root-frame coordinates.
    /// Members are counted once per layout, sorting member centres by `x` so each zone counts
    /// only the members within its horizontal extent.
    fn laid_out_zones(&self) -> Vec<LaidOutZone> {
        let mut members: Vec<(f64, f64)> = self
            .layout
            .nodes
            .iter()
            .filter(|(node, placement)| {
                placement.frame == AtlasFrame::Root && !matches!(node, NodeId::Zone(_))
            })
            .map(|(_, placement)| {
                let center = placement.rect.center();
                (center.x, center.y)
            })
            .collect();
        members.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut outers: Vec<&String> = Vec::new();
        for node in self.layout.nodes.keys() {
            if let NodeId::Zone(key) = node
                && key.depth() == 1
                && let Some(first) = key.0.first()
                && !outers.contains(&first)
            {
                outers.push(first);
            }
        }
        self.layout
            .nodes
            .iter()
            .filter_map(|(node, placement)| {
                let NodeId::Zone(key) = node else {
                    return None;
                };
                let rect = placement.rect;
                let outer = key
                    .0
                    .first()
                    .and_then(|first| outers.iter().position(|outer| *outer == first))
                    .unwrap_or(0);
                let label = key.leaf().map_or("all", zone_label).to_owned();
                let start = members.partition_point(|(x, _)| *x < rect.x);
                let count = members[start..]
                    .iter()
                    .take_while(|(x, _)| *x <= rect.x + rect.width)
                    .filter(|(x, y)| rect.contains(bcode_atlas_models::Point::new(*x, *y)))
                    .count();
                Some(LaidOutZone {
                    key: key.clone(),
                    label,
                    rect,
                    count,
                    outer,
                })
            })
            .collect()
    }

    /// The zones to draw, in anchor coordinates through `to_anchor` (the root frame's
    /// transform into the anchor), into `out`.
    pub fn zones_into(&self, to_anchor: &WorldTransform, out: &mut Vec<DrawnZone>) {
        out.clear();
        out.extend(self.zones.iter().map(|zone| DrawnZone {
            key: zone.key.clone(),
            label: zone.label.clone(),
            rect: to_anchor.apply_rect(&world_rect(zone.rect)),
            count: zone.count,
            outer: zone.outer,
        }));
    }

    /// The zones to draw, in anchor coordinates through `to_anchor` (the root frame's
    /// transform into the anchor).
    #[must_use]
    pub fn zones(&self, to_anchor: &WorldTransform) -> Vec<DrawnZone> {
        let mut out = Vec::new();
        self.zones_into(to_anchor, &mut out);
        out
    }

    /// The node owning plane frame `frame`.
    #[must_use]
    pub fn frame_node(&self, frame: FrameId) -> Option<&NodeId> {
        self.ids.node(frame.0)
    }

    /// The planner's nodes for the frames in `window` (anchor coordinates, drawn at `zoom`
    /// screen cells per unit), skipping frames in `seen`.
    ///
    /// Nodes too small on screen for any band above `Point` are drawn as points from catalog
    /// data, so they are left out (unless `keep` names them, for the selection): zoomed out
    /// over thousands of sessions, planning follows what is legible rather than the catalog's
    /// size.
    pub fn plan_nodes(
        &self,
        window: &[FrameView],
        zoom: f64,
        keep: Option<&NodeId>,
        resident: &dyn Fn(&NodeId) -> Option<DataTier>,
        seen: &mut BTreeSet<u64>,
        out: &mut Vec<PlanNode>,
    ) {
        // The smallest size any band above `Point` admits, even with hysteresis in its favour.
        let bands = &self.view().settings.bands;
        let slack = 1.0 - bands.hysteresis.clamp(0.0, 0.9);
        let legible = |rect: WorldRect| {
            rect.width * zoom >= bands.label.min_width * slack
                && rect.height * zoom >= bands.label.min_height * slack
        };
        for view in window {
            if view.id.0 == ROOT || seen.contains(&view.id.0) {
                continue;
            }
            let Some(node) = self.ids.node(view.id.0) else {
                continue;
            };
            if keep != Some(node) && !legible(view.rect) {
                continue;
            }
            seen.insert(view.id.0);
            let cached = self.graph.cached_tier(node);
            let cached = resident(node).map_or(cached, |tier| tier.max(cached));
            out.push(PlanNode {
                id: node.clone(),
                rect: model_rect(view.rect),
                local_scale: view.to_anchor.scale,
                cached,
            });
        }
    }

    /// Plan residency for the nodes visible from `drawn` (and the flight `target`) in
    /// `viewport`; returns the commands the coordinator wants.
    #[allow(clippy::too_many_arguments)]
    pub fn replan(
        &mut self,
        nodes: &[PlanNode],
        drawn: PlaneCamera,
        target: Option<PlaneCamera>,
        viewport: ScreenRect,
        selected: Option<&NodeId>,
        now_ms: u64,
    ) -> Vec<Command> {
        let view = |camera: PlaneCamera| CameraView {
            visible: bounds_rect(camera.visible_world(viewport)),
            scale: camera.zoom,
        };
        let settings = self.view().settings.clone();
        let input = PlannerInput {
            drawn: view(drawn),
            target: target.map(view),
            velocity: CameraVelocity::default(),
            lookahead_s: 0.0,
            nodes,
            selected,
            bands: &settings.bands,
            children_band: settings.children_band,
            budgets: self.coordinator.config().budgets,
            previous: Some(&self.plan),
            now_ms,
        };
        self.plan = plan(&input);
        self.stats.plans += 1;
        self.stats.planned_nodes = nodes.len();
        self.stats.max_planned_nodes = self.stats.max_planned_nodes.max(nodes.len());
        self.stats.plan_size = self.plan.nodes.len();
        let protected: Vec<SessionId> = nodes
            .iter()
            .filter_map(|node| node.id.session_id())
            .chain(selected.and_then(NodeId::session_id))
            .collect();
        self.graph.set_protected(protected.iter().copied());
        self.graph.touch(protected);
        let more = self.graph.catalog().next_cursor.is_some();
        self.coordinator
            .reconcile(&self.plan, &self.graph, more, now_ms)
    }

    /// The band `node` is drawn at in the last plan.
    #[must_use]
    pub fn band(&self, node: &NodeId) -> DetailBand {
        self.plan
            .nodes
            .get(node)
            .and_then(|plan| plan.band)
            .unwrap_or(DetailBand::Point)
    }

    /// The natural size of `node`'s panel in its own cells.
    #[must_use]
    pub fn natural(&self, node: &NodeId) -> Size {
        self.layout
            .frames
            .get(&AtlasFrame::Node(node.clone()))
            .map_or_else(|| self.engine.config().panel_size, |frame| frame.natural)
    }
}

/// The models rectangle of plane bounds.
#[must_use]
pub fn bounds_rect(bounds: WorldBounds) -> Rect {
    Rect::new(bounds.min_x, bounds.min_y, bounds.width(), bounds.height())
}
