//! Placement and layout: which frames exist and where every node sits, in world units.
//!
//! The output is a [`Layout`]: one [`Frame`] per coordinate frame (the root frame and one
//! per session or plugin panel) and one [`NodePlacement`] per node, each rectangle expressed in the frame
//! that contains the node. A renderer flattens a window of these frames through their
//! transforms; camera anchoring and re-rooting belong to the renderer and the plane.
//!
//! # Stability
//!
//! Under the inline and gallery policies, auto-arrangement remembers each top-level node's
//! grid slot per zone, so a new node takes the next slot instead of reordering those already
//! placed. Zones sit side by side in the order they were first seen. Positions can still
//! shift: a column, row or zone that changes size moves what follows it (filling further
//! columns widens a zone and moves the zones to its right). Unmeasured nested children are
//! repacked when their number changes, and the external-graph policy is arranged by
//! `bmux_arrange`. Pins and size overrides from the active [`NamedView`] override the
//! arrangement. A full rearrangement that compacts holes happens only on
//! [`LayoutEngine::reset`].

use std::collections::{BTreeMap, BTreeSet};

use bcode_atlas_models::plugin::NodeParent;
use bcode_atlas_models::{
    ChildPlacementPolicy, FrameId, FrameTransform, NamedView, NodeId, PluginNodeKey, Point, Rect,
    Size, ZoneKey,
};
use bcode_session_models::SessionId;

use crate::graph::WorldGraph;
use crate::grouping::{PluginGrouper, passes_filters, zone_for, zone_for_plugin_node};

/// Supplies the slot geometry of inline children from the renderer's transcript layout.
///
/// Under [`ChildPlacementPolicy::InlineAtSpawn`] a child sits in its parent's transcript at the
/// item that spawned it. Only the renderer measures the transcript, so it reports each slot it
/// reserved (in parent panel cells, using the same measured rows it paints and hit-tests).
/// Children without a reported slot use the layout's deterministic fallback.
pub trait ChildSlotProvider {
    /// The slot reserved for `child` in `parent`'s panel, in parent panel cells.
    fn child_slot(&self, parent: SessionId, child: SessionId) -> Option<Rect>;
}

/// A provider that has measured nothing; every child uses the fallback placement.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoMeasuredSlots;

impl ChildSlotProvider for NoMeasuredSlots {
    fn child_slot(&self, _parent: SessionId, _child: SessionId) -> Option<Rect> {
        None
    }
}

impl ChildSlotProvider for BTreeMap<(SessionId, SessionId), Rect> {
    fn child_slot(&self, parent: SessionId, child: SessionId) -> Option<Rect> {
        self.get(&(parent, child)).copied()
    }
}

/// The widest a nested child's inline slot is, in columns per row.
///
/// Renderers make each slot at least `width / INLINE_SLOT_ASPECT` rows tall, and a child in a
/// measured slot takes the slot's shape, so it fills the slot exactly and its own panel stays
/// tall enough to nest further children.
pub const INLINE_SLOT_ASPECT: f64 = 10.0;

/// Fixed dimensions of the arrangement, in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutConfig {
    /// Natural size of a session panel in its own cells.
    pub panel_size: Size,
    /// Natural size of a plugin-contributed node in its own cells.
    pub plugin_node_size: Size,
    /// Gap between neighbouring panels and zones.
    pub gap: f64,
    /// Padding inside a zone.
    pub zone_padding: f64,
    /// Height of a zone's title row.
    pub zone_header: f64,
    /// Grid columns per zone.
    pub columns: usize,
    /// Rows at the top of a panel reserved for its title bar.
    pub panel_header: f64,
    /// Inset of nested content from the panel edges.
    pub panel_inset: f64,
    /// Default inline slot height, in parent cells.
    pub inline_slot_height: f64,
    /// Fraction of the panel body's width taken by the side gallery.
    pub gallery_fraction: f64,
    /// Fraction of the panel body used by the inline fallback region (at the bottom).
    pub inline_fallback_fraction: f64,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            panel_size: Size::new(120.0, 40.0),
            plugin_node_size: Size::new(60.0, 16.0),
            gap: 4.0,
            zone_padding: 4.0,
            zone_header: 3.0,
            columns: 4,
            panel_header: 2.0,
            panel_inset: 1.0,
            inline_slot_height: 10.0,
            gallery_fraction: 0.35,
            inline_fallback_fraction: 0.4,
        }
    }
}

/// Where a node's rectangle came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementSource {
    /// The automatic arrangement.
    Auto,
    /// A pin in the active view.
    Pinned,
    /// A slot the renderer measured in the parent's transcript.
    Measured,
    /// The deterministic fallback for an unmeasured inline child.
    Fallback,
}

/// One placed node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodePlacement {
    /// Frame the rectangle is expressed in.
    pub frame: FrameId,
    /// Rectangle in `frame` units.
    pub rect: Rect,
    /// Where the rectangle came from.
    pub source: PlacementSource,
}

/// A frame and how it relates to its parent.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// Enclosing frame, or `None` for the root frame.
    pub parent: Option<FrameId>,
    /// Maps this frame's local units into the parent frame.
    pub transform: FrameTransform,
    /// Natural size in local units; zero for the root frame.
    pub natural: Size,
    /// Nesting depth below the root frame.
    pub depth: usize,
}

/// A connector between two nodes (external-graph placement).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Connection {
    /// Upstream node (the parent).
    pub from: NodeId,
    /// Downstream node (the child).
    pub to: NodeId,
}

/// Frames and placements for every node in the view.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    /// Every frame, including [`FrameId::Root`].
    pub frames: BTreeMap<FrameId, Frame>,
    /// Every placed node.
    pub nodes: BTreeMap<NodeId, NodePlacement>,
    /// Parent-to-child connectors.
    pub connections: Vec<Connection>,
}

impl Layout {
    /// The transform from `frame` into its ancestor `ancestor`, or `None` when `ancestor` is
    /// not an ancestor of (or equal to) `frame`.
    #[must_use]
    pub fn transform_to_ancestor(
        &self,
        frame: &FrameId,
        ancestor: &FrameId,
    ) -> Option<FrameTransform> {
        let mut transform = FrameTransform::IDENTITY;
        let mut current = frame.clone();
        loop {
            if &current == ancestor {
                return Some(transform);
            }
            let entry = self.frames.get(&current)?;
            transform = entry.transform.then_inner(transform);
            current = entry.parent.clone()?;
        }
    }

    /// `node`'s rectangle expressed in `frame`, which must contain the node's frame.
    #[must_use]
    pub fn rect_in(&self, node: &NodeId, frame: &FrameId) -> Option<Rect> {
        let placement = self.nodes.get(node)?;
        Some(
            self.transform_to_ancestor(&placement.frame, frame)?
                .apply_rect(placement.rect),
        )
    }
}

/// Everything a layout pass reads.
pub struct LayoutInput<'a> {
    /// Resident sessions.
    pub graph: &'a WorldGraph,
    /// The active view (settings, pins and sizes).
    pub view: &'a NamedView,
    /// Measured inline slots.
    pub slots: &'a dyn ChildSlotProvider,
    /// Plugin grouping strategies.
    pub plugins: &'a dyn PluginGrouper,
    /// Current time in Unix milliseconds, for age filters.
    pub now_ms: u64,
}

#[derive(Debug, Clone, Default)]
struct SlotMemory {
    slots: BTreeMap<NodeId, usize>,
    next: usize,
}

impl SlotMemory {
    fn slot(&mut self, node: &NodeId) -> usize {
        if let Some(slot) = self.slots.get(node) {
            return *slot;
        }
        let slot = self.next;
        self.next += 1;
        self.slots.insert(node.clone(), slot);
        slot
    }
}

/// Lays out the plane, remembering earlier arrangements so later passes stay stable.
#[derive(Debug, Default)]
pub struct LayoutEngine {
    config: LayoutConfig,
    memory: BTreeMap<ZoneKey, SlotMemory>,
    zone_order: SlotMemory,
    arrangers: BTreeMap<ZoneKey, bmux_arrange::Arranger<NodeId, String>>,
}

#[derive(Debug, Default)]
struct ZoneTree {
    members: Vec<NodeId>,
    children: BTreeMap<String, Self>,
}

/// Plugin nodes keyed by the session or plugin node they nest inside.
type PluginChildren = BTreeMap<NodeId, Vec<PluginNodeKey>>;

fn plugin_children(input: &LayoutInput<'_>) -> PluginChildren {
    let mut children = PluginChildren::new();
    for (key, node) in input.graph.plugin_nodes() {
        let parent = match &node.parent {
            NodeParent::Zone { .. } => continue,
            NodeParent::Session { session_id } => NodeId::Session(*session_id),
            NodeParent::Node { key: parent } => NodeId::Plugin(PluginNodeKey {
                plugin: key.plugin.clone(),
                key: parent.clone(),
            }),
        };
        children.entry(parent).or_default().push(key.clone());
    }
    children
}

/// A sort key placing members by creation time, then identity.
fn member_order(input: &LayoutInput<'_>, node: &NodeId) -> (u64, NodeId) {
    let created = match node {
        NodeId::Session(id) => input
            .graph
            .session(*id)
            .map_or(u64::MAX, |session| session.summary.created_at_ms),
        NodeId::Plugin(key) => input
            .graph
            .plugin_node(key)
            .and_then(|plugin| match plugin.parent {
                NodeParent::Zone { created_at_ms, .. } => created_at_ms,
                _ => None,
            })
            .unwrap_or(u64::MAX),
        NodeId::Zone(_) => u64::MAX,
    };
    (created, node.clone())
}

impl LayoutEngine {
    /// An engine with the given dimensions.
    #[must_use]
    pub fn new(config: LayoutConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// The configured dimensions.
    #[must_use]
    pub const fn config(&self) -> &LayoutConfig {
        &self.config
    }

    /// Forget remembered slots so the next pass rearranges from scratch.
    pub fn reset(&mut self) {
        self.memory.clear();
        self.zone_order = SlotMemory::default();
        self.arrangers.clear();
    }

    /// The height a renderer should reserve in a parent's transcript for an inline child.
    #[must_use]
    pub fn inline_slot_height(&self, view: &NamedView, child: SessionId) -> f64 {
        view.size(&NodeId::Session(child), ChildPlacementPolicy::InlineAtSpawn)
            .map_or(self.config.inline_slot_height, |size| size.height)
    }

    /// Size of `node`'s panel: its [`Self::natural_size`] when `nested`, otherwise the view's
    /// size override for its child placement policy, if any.
    ///
    /// A measured or pinned slot reshapes a nested session; [`Frame::natural`] has the size
    /// it was laid out at.
    #[must_use]
    pub fn panel_size(&self, view: &NamedView, node: &NodeId, nested: bool) -> Size {
        let policy = view.settings.child_placement;
        let natural = self.natural_size(node);
        if nested {
            natural
        } else {
            view.size(node, policy).unwrap_or(natural)
        }
    }

    /// The configured natural size of `node`'s panel: plugin nodes are smaller than sessions.
    #[must_use]
    pub const fn natural_size(&self, node: &NodeId) -> Size {
        match node {
            NodeId::Plugin(_) => self.config.plugin_node_size,
            NodeId::Session(_) | NodeId::Zone(_) => self.config.panel_size,
        }
    }

    /// Lay out every visible resident node. A session below one the filters hide is not
    /// placed.
    ///
    /// # Panics
    ///
    /// When a session child has a measured or pinned slot and [`LayoutConfig::panel_size`] has
    /// a NaN width, or a width over 40 times its height (taken as at least 1).
    pub fn layout(&mut self, input: &LayoutInput<'_>) -> Layout {
        let mut layout = Layout::default();
        layout.frames.insert(
            FrameId::Root,
            Frame {
                parent: None,
                transform: FrameTransform::IDENTITY,
                natural: Size::default(),
                depth: 0,
            },
        );
        let visible: BTreeSet<SessionId> = input
            .graph
            .sessions()
            .filter(|node| passes_filters(node, &input.view.settings.filters, input.now_ms))
            .map(crate::graph::SessionNode::id)
            .collect();
        let mut tree = ZoneTree::default();
        for root in input.graph.roots() {
            if !visible.contains(&root) {
                continue;
            }
            let Some(node) = input.graph.session(root) else {
                continue;
            };
            let zone = zone_for(&node.summary, &input.view.settings.grouping, input.plugins);
            let mut entry = &mut tree;
            for segment in &zone.0 {
                entry = entry.children.entry(segment.clone()).or_default();
            }
            entry.members.push(NodeId::Session(root));
        }
        for (key, node) in input.graph.plugin_nodes() {
            let NodeParent::Zone {
                working_directory,
                created_at_ms,
            } = &node.parent
            else {
                continue;
            };
            let zone = zone_for_plugin_node(
                working_directory.as_deref(),
                *created_at_ms,
                &input.view.settings.grouping,
            );
            let mut entry = &mut tree;
            for segment in &zone.0 {
                entry = entry.children.entry(segment.clone()).or_default();
            }
            entry.members.push(NodeId::Plugin(key.clone()));
        }
        let mut cursor = Point::new(0.0, 0.0);
        let mut ordered: Vec<(usize, String)> = tree
            .children
            .keys()
            .map(|segment| {
                let key = NodeId::Zone(ZoneKey::root().child(segment.clone()));
                (self.zone_order.slot(&key), segment.clone())
            })
            .collect();
        ordered.sort();
        if !tree.members.is_empty() {
            let size = self.layout_members(
                input,
                &visible,
                &ZoneKey::root(),
                &tree.members,
                cursor,
                &mut layout,
            );
            cursor.x += size.width + self.config.gap;
        }
        for (_, segment) in ordered {
            let zone = ZoneKey::root().child(segment.clone());
            let child = &tree.children[&segment];
            let size = self.layout_zone(input, &visible, &zone, child, cursor, &mut layout);
            cursor.x += size.width + self.config.gap;
        }
        let plugin_children = plugin_children(input);
        let roots: Vec<NodeId> = layout
            .nodes
            .keys()
            .filter(|node| !matches!(node, NodeId::Zone(_)))
            .cloned()
            .collect();
        let mut seen = BTreeSet::new();
        for root in roots {
            self.nest_children(
                input,
                &visible,
                &plugin_children,
                &root,
                &mut layout,
                &mut seen,
            );
        }
        layout.connections.sort();
        layout
    }

    fn layout_zone(
        &mut self,
        input: &LayoutInput<'_>,
        visible: &BTreeSet<SessionId>,
        zone: &ZoneKey,
        tree: &ZoneTree,
        origin: Point,
        layout: &mut Layout,
    ) -> Size {
        let config = self.config;
        let inner = Point::new(
            origin.x + config.zone_padding,
            origin.y + config.zone_padding + config.zone_header,
        );
        let mut cursor = inner;
        let mut height: f64 = 0.0;
        if !tree.members.is_empty() {
            let size = self.layout_members(input, visible, zone, &tree.members, cursor, layout);
            cursor.x += size.width + config.gap;
            height = height.max(size.height);
        }
        let mut ordered: Vec<(usize, String)> = tree
            .children
            .keys()
            .map(|segment| {
                let key = NodeId::Zone(zone.child(segment.clone()));
                (self.zone_order.slot(&key), segment.clone())
            })
            .collect();
        ordered.sort();
        for (_, segment) in ordered {
            let child_zone = zone.child(segment.clone());
            let size = self.layout_zone(
                input,
                visible,
                &child_zone,
                &tree.children[&segment],
                cursor,
                layout,
            );
            cursor.x += size.width + config.gap;
            height = height.max(size.height);
        }
        let width =
            (cursor.x - config.gap - origin.x + config.zone_padding).max(2.0 * config.zone_padding);
        let size = Size::new(
            width,
            height + 2.0f64.mul_add(config.zone_padding, config.zone_header),
        );
        layout.nodes.insert(
            NodeId::Zone(zone.clone()),
            NodePlacement {
                frame: FrameId::Root,
                rect: Rect::from_origin_size(origin, size),
                source: PlacementSource::Auto,
            },
        );
        size
    }

    /// Place a zone's direct members at `origin`; returns the occupied size.
    fn layout_members(
        &mut self,
        input: &LayoutInput<'_>,
        visible: &BTreeSet<SessionId>,
        zone: &ZoneKey,
        members: &[NodeId],
        origin: Point,
        layout: &mut Layout,
    ) -> Size {
        if input.view.settings.child_placement == ChildPlacementPolicy::ExternalGraph {
            return self.arrange_graph(input, visible, zone, members, origin, layout);
        }
        let mut members: Vec<NodeId> = members.to_vec();
        members.sort_by_cached_key(|node| member_order(input, node));
        let policy = input.view.settings.child_placement;
        let columns = self.config.columns.max(1);
        let memory = self.memory.entry(zone.clone()).or_default();
        let mut grid: Vec<(usize, NodeId, Size)> = Vec::new();
        let mut pinned: Vec<(NodeId, Point, Size)> = Vec::new();
        let config = self.config;
        for node in members {
            let natural = match node {
                NodeId::Plugin(_) => config.plugin_node_size,
                NodeId::Session(_) | NodeId::Zone(_) => config.panel_size,
            };
            let size = input.view.size(&node, policy).unwrap_or(natural);
            let slot = memory.slot(&node);
            match input.view.pin(&node, policy) {
                Some(pin) if pin.frame == FrameId::Root => pinned.push((node, pin.position, size)),
                _ => grid.push((slot, node, size)),
            }
        }
        let rows = grid
            .iter()
            .map(|(slot, ..)| slot / columns + 1)
            .max()
            .unwrap_or(0);
        let mut widths = vec![0.0f64; columns];
        let mut heights = vec![0.0f64; rows];
        for (slot, _, size) in &grid {
            widths[slot % columns] = widths[slot % columns].max(size.width);
            heights[slot / columns] = heights[slot / columns].max(size.height);
        }
        let offset = |values: &[f64], index: usize, gap: f64| -> f64 {
            values[..index].iter().map(|value| value + gap).sum()
        };
        let gap = self.config.gap;
        for (slot, node, size) in grid {
            let x = origin.x + offset(&widths, slot % columns, gap);
            let y = origin.y + offset(&heights, slot / columns, gap);
            insert_panel(
                layout,
                node,
                Rect::new(x, y, size.width, size.height),
                PlacementSource::Auto,
            );
        }
        for (node, position, size) in pinned {
            insert_panel(
                layout,
                node,
                Rect::from_origin_size(position, size),
                PlacementSource::Pinned,
            );
        }
        let used_columns = widths.iter().filter(|width| **width > 0.0).count();
        let width: f64 = widths
            .iter()
            .filter(|width| **width > 0.0)
            .map(|w| w + gap)
            .sum::<f64>()
            - if used_columns > 0 { gap } else { 0.0 };
        let height: f64 =
            heights.iter().map(|h| h + gap).sum::<f64>() - if rows > 0 { gap } else { 0.0 };
        Size::new(width.max(0.0), height.max(0.0))
    }

    fn arrange_graph(
        &mut self,
        input: &LayoutInput<'_>,
        visible: &BTreeSet<SessionId>,
        zone: &ZoneKey,
        members: &[NodeId],
        origin: Point,
        layout: &mut Layout,
    ) -> Size {
        let policy = ChildPlacementPolicy::ExternalGraph;
        let mut nodes = Vec::new();
        let mut links = Vec::new();
        let mut pending: Vec<NodeId> = members.to_vec();
        let mut seen = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.clone()) {
                continue;
            }
            if let NodeId::Session(id) = node {
                for child in input.graph.children_of(id) {
                    if visible.contains(&child) {
                        links.push((node.clone(), NodeId::Session(child)));
                        pending.push(NodeId::Session(child));
                    }
                }
            }
            nodes.push(node);
        }
        let arranger = self.arrangers.entry(zone.clone()).or_default();
        let mut input_items = Vec::new();
        let mut wanted_pins = BTreeMap::new();
        let config = self.config;
        for node in nodes {
            let natural = match node {
                NodeId::Plugin(_) => config.plugin_node_size,
                NodeId::Session(_) | NodeId::Zone(_) => config.panel_size,
            };
            let size = input.view.size(&node, policy).unwrap_or(natural);
            if let Some(pin) = input
                .view
                .pin(&node, policy)
                .filter(|pin| pin.frame == FrameId::Root)
            {
                wanted_pins.insert(
                    node.clone(),
                    (pin.position.x - origin.x, pin.position.y - origin.y),
                );
            }
            let order = member_order(input, &node);
            input_items
                .push(bmux_arrange::Item::new(node, size.width, size.height).sorted_by(order));
        }
        let existing: Vec<NodeId> = arranger.pins().keys().cloned().collect();
        for node in existing {
            if !wanted_pins.contains_key(&node) {
                arranger.unpin(&node);
            }
        }
        for (node, (x, y)) in &wanted_pins {
            if arranger.pins().get(node) != Some(&(*x, *y)) {
                arranger.pin(node.clone(), *x, *y);
            }
        }
        let arrangement = arranger.arrange(&bmux_arrange::Input {
            items: input_items,
            links: links.clone(),
            ..bmux_arrange::Input::default()
        });
        for placement in &arrangement.items {
            let source = if wanted_pins.contains_key(&placement.id) {
                PlacementSource::Pinned
            } else {
                PlacementSource::Auto
            };
            insert_panel(
                layout,
                placement.id.clone(),
                Rect::new(
                    origin.x + placement.x,
                    origin.y + placement.y,
                    placement.size.width,
                    placement.size.height,
                ),
                source,
            );
        }
        for (from, to) in links {
            layout.connections.push(Connection { from, to });
        }
        let bounds = arrangement.bounds;
        Size::new(bounds.max_x.max(0.0), bounds.max_y.max(0.0))
    }

    /// The region of a parent panel (in its cells) that holds unmeasured children.
    fn child_region(&self, parent_size: Size, policy: ChildPlacementPolicy) -> Rect {
        let config = self.config;
        let body = Rect::new(
            config.panel_inset,
            config.panel_header,
            2.0f64
                .mul_add(-config.panel_inset, parent_size.width)
                .max(0.0),
            (parent_size.height - config.panel_header - config.panel_inset).max(0.0),
        );
        if policy == ChildPlacementPolicy::SideGallery {
            let width = body.width * config.gallery_fraction.clamp(0.0, 1.0);
            Rect::new(body.right() - width, body.y, width, body.height)
        } else {
            let height = body.height * config.inline_fallback_fraction.clamp(0.0, 1.0);
            Rect::new(body.x, body.bottom() - height, body.width, height)
        }
    }

    fn nest_children(
        &self,
        input: &LayoutInput<'_>,
        visible: &BTreeSet<SessionId>,
        plugin_children: &PluginChildren,
        parent: &NodeId,
        layout: &mut Layout,
        seen: &mut BTreeSet<NodeId>,
    ) {
        if !seen.insert(parent.clone()) {
            return;
        }
        let children = Self::children(input, plugin_children, parent, |child| {
            visible.contains(&child)
        });
        for child in self.place(input, parent, children, layout) {
            self.nest_children(input, visible, plugin_children, &child, layout, seen);
        }
    }

    /// Place `parent`'s direct children again in `layout`, which already holds them, after
    /// only their measured slots changed: the rest of the layout (the parent and every node
    /// outside its subtree) cannot depend on those slots, so this is the same result as a
    /// whole layout pass for a fraction of its work. A child whose natural size changed with
    /// its slot has its own children placed again too. Returns every node placed.
    ///
    /// # Panics
    ///
    /// Under the same conditions as [`Self::layout`].
    pub fn place_children(
        &self,
        input: &LayoutInput<'_>,
        parent: &NodeId,
        layout: &mut Layout,
    ) -> Vec<NodeId> {
        if !layout.nodes.contains_key(parent) {
            return Vec::new();
        }
        let plugin_children = plugin_children(input);
        let parent_frame = FrameId::Node(parent.clone());
        let placed: BTreeSet<SessionId> = layout
            .nodes
            .iter()
            .filter(|(_, placement)| placement.frame == parent_frame)
            .filter_map(|(node, _)| node.session_id())
            .collect();
        let children = Self::children(input, &plugin_children, parent, |child| {
            placed.contains(&child)
        });
        let before: Vec<Option<Size>> = children
            .iter()
            .map(|child| {
                layout
                    .frames
                    .get(&FrameId::Node(child.clone()))
                    .map(|frame| frame.natural)
            })
            .collect();
        let children = self.place(input, parent, children, layout);
        // A slot shapes its child's natural size, which its own children are placed in.
        let mut placed_all = children.clone();
        for (child, before) in children.iter().zip(before) {
            let after = layout
                .frames
                .get(&FrameId::Node(child.clone()))
                .map(|frame| frame.natural);
            if after != before {
                placed_all.extend(self.place_children(input, child, layout));
            }
        }
        placed_all
    }

    /// `parent`'s direct children in placement order: its sessions passing `visible` (unless
    /// children are drawn as an external graph), then its plugin nodes.
    fn children(
        input: &LayoutInput<'_>,
        plugin_children: &PluginChildren,
        parent: &NodeId,
        visible: impl Fn(SessionId) -> bool,
    ) -> Vec<NodeId> {
        let policy = input.view.settings.child_placement;
        let mut children: Vec<NodeId> = Vec::new();
        if let NodeId::Session(session) = parent
            && policy != ChildPlacementPolicy::ExternalGraph
        {
            children.extend(
                input
                    .graph
                    .children_of(*session)
                    .into_iter()
                    .filter(|child| visible(*child))
                    .map(NodeId::Session),
            );
        }
        children.extend(
            plugin_children
                .get(parent)
                .into_iter()
                .flatten()
                .cloned()
                .map(NodeId::Plugin),
        );
        children
    }

    /// Place `children` inside `parent`'s frame (pins, then measured slots, then the
    /// deterministic fallback grid); returns them in order.
    fn place(
        &self,
        input: &LayoutInput<'_>,
        parent: &NodeId,
        children: Vec<NodeId>,
        layout: &mut Layout,
    ) -> Vec<NodeId> {
        if children.is_empty() {
            return children;
        }
        let policy = input.view.settings.child_placement;
        let parent_frame = FrameId::Node(parent.clone());
        let Some(parent_size) = layout.frames.get(&parent_frame).map(|frame| frame.natural) else {
            return Vec::new();
        };
        let config = self.config;
        let measured = |child: &NodeId| match (parent, child) {
            (NodeId::Session(parent), NodeId::Session(child))
                if policy == ChildPlacementPolicy::InlineAtSpawn =>
            {
                input.slots.child_slot(*parent, *child)
            }
            _ => None,
        };
        // Plugin nodes have no transcript, so their children fill the panel body.
        let region = if parent.is_session() {
            self.child_region(parent_size, policy)
        } else {
            self.plugin_body(parent_size)
        };
        let unmeasured: Vec<NodeId> = children
            .iter()
            .filter(|child| measured(child).is_none())
            .cloned()
            .collect();
        let fallback = grid_slots(
            region,
            config.panel_size,
            unmeasured.len(),
            config.panel_inset,
        );
        let mut fallback = unmeasured
            .into_iter()
            .zip(fallback)
            .collect::<BTreeMap<_, _>>();
        let depth = layout
            .frames
            .get(&parent_frame)
            .map_or(0, |frame| frame.depth)
            + 1;
        for child in &children {
            let (slot, source) = match input.view.pin(child, policy) {
                Some(pin) if pin.frame == parent_frame => {
                    let size = input
                        .view
                        .size(child, policy)
                        .unwrap_or_else(|| Size::new(region.width, config.inline_slot_height));
                    (
                        Rect::from_origin_size(pin.position, size),
                        PlacementSource::Pinned,
                    )
                }
                _ => {
                    let fallback_source = if policy == ChildPlacementPolicy::InlineAtSpawn
                        && parent.is_session()
                        && child.is_session()
                    {
                        PlacementSource::Fallback
                    } else {
                        PlacementSource::Auto
                    };
                    measured(child).map_or_else(
                        || (fallback.remove(child).unwrap_or_default(), fallback_source),
                        |slot| (slot, PlacementSource::Measured),
                    )
                }
            };
            // A measured or pinned slot shapes its child; fallback grid slots already have the
            // panel's aspect.
            let natural = if matches!(source, PlacementSource::Measured | PlacementSource::Pinned) {
                self.nested_natural(child, slot)
            } else {
                self.natural_size(child)
            };
            let transform = FrameTransform::fit(natural, slot);
            let fitted = transform.apply_rect(Rect::from_origin_size(Point::default(), natural));
            layout.frames.insert(
                FrameId::Node(child.clone()),
                Frame {
                    parent: Some(parent_frame.clone()),
                    transform,
                    natural,
                    depth,
                },
            );
            layout.nodes.insert(
                child.clone(),
                NodePlacement {
                    frame: parent_frame.clone(),
                    rect: fitted,
                    source,
                },
            );
        }
        children
    }

    /// The natural size of a child nested in `slot`.
    ///
    /// A session child takes the slot's shape at the configured panel width, so it fills its
    /// slot exactly (the parent's placeholder for it is covered, never shown beside it). Its
    /// height is kept between the [`INLINE_SLOT_ASPECT`] shape and four panel heights, so a
    /// degenerate slot cannot give a frame too few rows to nest in or an unbounded extent.
    /// Plugin nodes keep their configured size.
    fn nested_natural(&self, child: &NodeId, slot: Rect) -> Size {
        let natural = self.natural_size(child);
        let usable = slot.width > 0.0 && slot.height > 0.0;
        if !child.is_session() || !usable {
            return natural;
        }
        let height = (natural.width * slot.height / slot.width).clamp(
            natural.width / INLINE_SLOT_ASPECT,
            4.0 * natural.height.max(1.0),
        );
        Size::new(natural.width, height)
    }

    /// The body of a plugin node panel (below its title bar), where its own nodes nest.
    fn plugin_body(&self, size: Size) -> Rect {
        let config = self.config;
        Rect::new(
            config.panel_inset,
            config.panel_header,
            2.0f64.mul_add(-config.panel_inset, size.width).max(0.0),
            (size.height - config.panel_header - config.panel_inset).max(0.0),
        )
    }
}

fn insert_panel(layout: &mut Layout, node: NodeId, rect: Rect, source: PlacementSource) {
    layout.frames.insert(
        FrameId::Node(node.clone()),
        Frame {
            parent: Some(FrameId::Root),
            transform: FrameTransform::new(1.0, rect.x, rect.y),
            natural: rect.size(),
            depth: 1,
        },
    );
    layout.nodes.insert(
        node,
        NodePlacement {
            frame: FrameId::Root,
            rect,
            source,
        },
    );
}

/// `count` equal slots packed into `region` as the grid that shows panels of `natural`
/// aspect largest. Deterministic; slots are row-major.
#[must_use]
pub fn grid_slots(region: Rect, natural: Size, count: usize, gap: f64) -> Vec<Rect> {
    if count == 0 || region.is_empty() || natural.width <= 0.0 || natural.height <= 0.0 {
        return vec![Rect::new(region.x, region.y, 0.0, 0.0); count];
    }
    let mut best: Option<(f64, usize)> = None;
    for columns in 1..=count {
        let rows = count.div_ceil(columns);
        let (cell_width, cell_height) = cell_size(region, columns, rows, gap);
        let scale = (cell_width / natural.width).min(cell_height / natural.height);
        if best.is_none_or(|(best_scale, _)| scale > best_scale) {
            best = Some((scale, columns));
        }
    }
    let columns = best.map_or(1, |(_, columns)| columns);
    let rows = count.div_ceil(columns);
    let (cell_width, cell_height) = cell_size(region, columns, rows, gap);
    (0..count)
        .map(|index| {
            let column = to_f64(index % columns);
            let row = to_f64(index / columns);
            Rect::new(
                column.mul_add(cell_width + gap, region.x),
                row.mul_add(cell_height + gap, region.y),
                cell_width,
                cell_height,
            )
        })
        .collect()
}

fn cell_size(region: Rect, columns: usize, rows: usize, gap: f64) -> (f64, f64) {
    let columns = to_f64(columns);
    let rows = to_f64(rows);
    (
        (gap.mul_add(-(columns - 1.0), region.width) / columns).max(0.0),
        (gap.mul_add(-(rows - 1.0), region.height) / rows).max(0.0),
    )
}

/// Grid indices stay far below 2^52, so the conversion is exact.
#[allow(clippy::cast_precision_loss)]
const fn to_f64(value: usize) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use bcode_atlas_models::{GroupingStrategy, PinnedPlacement};

    use super::*;
    use crate::graph::tests::{catalog_page, summary};
    use crate::graph::{GraphLimits, WorldUpdate};
    use crate::grouping::NoPluginGroupers;

    fn sorted_ids(count: usize) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = (0..count).map(|_| SessionId::new()).collect();
        ids.sort();
        ids
    }

    fn graph_with(sessions: Vec<bcode_session_models::SessionSummary>) -> WorldGraph {
        let mut graph = WorldGraph::new(GraphLimits::default());
        graph.apply(WorldUpdate::CatalogPage {
            page: catalog_page(sessions),
            first: true,
        });
        graph
    }

    fn run(engine: &mut LayoutEngine, graph: &WorldGraph, view: &NamedView) -> Layout {
        engine.layout(&LayoutInput {
            graph,
            view,
            slots: &NoMeasuredSlots,
            plugins: &NoPluginGroupers,
            now_ms: 0,
        })
    }

    #[test]
    fn arrangement_is_stable_as_sessions_arrive() {
        let ids = sorted_ids(6);
        let mut view = NamedView::new("all");
        view.settings.grouping = vec![GroupingStrategy::Project];
        let mut engine = LayoutEngine::new(LayoutConfig::default());
        let first: Vec<_> = ids[..3]
            .iter()
            .enumerate()
            .map(|(i, id)| summary(*id, None, i as u64))
            .collect();
        let graph = graph_with(first.clone());
        let before = run(&mut engine, &graph, &view);
        let mut all = first;
        // Later sessions, including one created *earlier* than existing ones, never move
        // sessions that were already placed.
        all.push(summary(ids[3], None, 10));
        all.push(summary(ids[4], None, 0));
        let mut other = summary(ids[5], None, 11);
        other.working_directory = "/elsewhere".into();
        all.push(other);
        let graph = graph_with(all);
        let after = run(&mut engine, &graph, &view);
        for id in &ids[..3] {
            let node = NodeId::Session(*id);
            assert_eq!(before.nodes[&node].rect, after.nodes[&node].rect);
        }
        let zone = |dir: &str| NodeId::Zone(ZoneKey::root().child(format!("project:{dir}")));
        assert_eq!(
            before.nodes[&zone("/repo")].rect.origin(),
            after.nodes[&zone("/repo")].rect.origin()
        );
        assert!(after.nodes[&zone("/elsewhere")].rect.x > after.nodes[&zone("/repo")].rect.right());
    }

    #[test]
    fn pins_and_sizes_override_auto_arrangement() {
        let ids = sorted_ids(2);
        let graph = graph_with(vec![summary(ids[0], None, 0), summary(ids[1], None, 1)]);
        let mut view = NamedView::new("all");
        view.settings.grouping.clear();
        let node = NodeId::Session(ids[1]);
        view.set_pin(PinnedPlacement {
            node: node.clone(),
            policy: ChildPlacementPolicy::InlineAtSpawn,
            frame: FrameId::Root,
            position: Point::new(-500.0, -200.0),
        });
        view.set_size(
            node.clone(),
            ChildPlacementPolicy::InlineAtSpawn,
            Some(Size::new(60.0, 20.0)),
        );
        let layout = run(&mut LayoutEngine::default_config(), &graph, &view);
        let placement = &layout.nodes[&node];
        assert_eq!(placement.rect, Rect::new(-500.0, -200.0, 60.0, 20.0));
        assert_eq!(placement.source, PlacementSource::Pinned);
        assert_eq!(
            layout.frames[&FrameId::Node(node)].natural,
            Size::new(60.0, 20.0)
        );
    }

    #[test]
    fn inline_children_use_measured_slots_or_a_deterministic_fallback() {
        let ids = sorted_ids(3);
        let parent = ids[0];
        let graph = graph_with(vec![
            summary(parent, None, 0),
            summary(ids[1], Some(parent), 1),
            summary(ids[2], Some(parent), 2),
        ]);
        let view = NamedView::new("all");
        let measured = BTreeMap::from([((parent, ids[1]), Rect::new(2.0, 10.0, 60.0, 10.0))]);
        let mut engine = LayoutEngine::default_config();
        let layout = engine.layout(&LayoutInput {
            graph: &graph,
            view: &view,
            slots: &measured,
            plugins: &NoPluginGroupers,
            now_ms: 0,
        });
        let parent_frame = FrameId::Node(NodeId::Session(parent));
        let child = &layout.nodes[&NodeId::Session(ids[1])];
        assert_eq!(child.frame, parent_frame);
        assert_eq!(child.source, PlacementSource::Measured);
        // The child takes the slot's shape at the panel width (120 by 20 cells) and fills it.
        assert_eq!(child.rect, Rect::new(2.0, 10.0, 60.0, 10.0));
        let natural = layout.frames[&FrameId::Node(NodeId::Session(ids[1]))].natural;
        assert_eq!(natural, Size::new(120.0, 20.0));
        let fallback = &layout.nodes[&NodeId::Session(ids[2])];
        assert_eq!(fallback.source, PlacementSource::Fallback);
        let again = engine.layout(&LayoutInput {
            graph: &graph,
            view: &view,
            slots: &measured,
            plugins: &NoPluginGroupers,
            now_ms: 0,
        });
        assert_eq!(again, layout);
        // The child's frame maps into world space through its parent.
        let child_frame = FrameId::Node(NodeId::Session(ids[1]));
        let world = layout
            .transform_to_ancestor(&child_frame, &FrameId::Root)
            .unwrap();
        let parent_rect = layout.nodes[&NodeId::Session(parent)].rect;
        assert!((world.scale - 0.5).abs() < 1e-12);
        assert!((world.translate_x - (parent_rect.x + 2.0)).abs() < 1e-9);
        assert!(!layout.nodes.contains_key(&NodeId::Zone(ZoneKey::root())));
    }

    #[test]
    fn gallery_and_external_graph_policies() {
        let ids = sorted_ids(3);
        let parent = ids[0];
        let graph = graph_with(vec![
            summary(parent, None, 0),
            summary(ids[1], Some(parent), 1),
            summary(ids[2], Some(parent), 2),
        ]);
        let mut view = NamedView::new("all");
        view.settings.child_placement = ChildPlacementPolicy::SideGallery;
        let layout = run(&mut LayoutEngine::default_config(), &graph, &view);
        let parent_rect = layout.frames[&FrameId::Node(NodeId::Session(parent))].natural;
        for child in &ids[1..] {
            let placement = &layout.nodes[&NodeId::Session(*child)];
            assert_eq!(placement.frame, FrameId::Node(NodeId::Session(parent)));
            assert!(placement.rect.x >= parent_rect.width * 0.6);
        }
        view.settings.child_placement = ChildPlacementPolicy::ExternalGraph;
        let layout = run(&mut LayoutEngine::default_config(), &graph, &view);
        for child in &ids[1..] {
            assert_eq!(layout.nodes[&NodeId::Session(*child)].frame, FrameId::Root);
        }
        assert_eq!(layout.connections.len(), 2);
        let a = layout.nodes[&NodeId::Session(ids[1])].rect;
        let b = layout.nodes[&NodeId::Session(ids[2])].rect;
        assert!(!a.intersects(b));
    }

    #[test]
    fn deep_nesting_round_trips_through_frame_transforms() {
        let ids = sorted_ids(20);
        let mut sessions = vec![summary(ids[0], None, 0)];
        for (depth, pair) in ids.windows(2).enumerate() {
            sessions.push(summary(pair[1], Some(pair[0]), depth as u64 + 1));
        }
        let graph = graph_with(sessions);
        let layout = run(
            &mut LayoutEngine::default_config(),
            &graph,
            &NamedView::new("all"),
        );
        let deepest = FrameId::Node(NodeId::Session(ids[19]));
        assert_eq!(layout.frames[&deepest].depth, 20);
        let to_world = layout
            .transform_to_ancestor(&deepest, &FrameId::Root)
            .unwrap();
        let back = to_world.inverse().unwrap();
        let point = Point::new(37.0, 11.0);
        let round = back.apply_point(to_world.apply_point(point));
        assert!((round.x - point.x).abs() < 1e-6 && (round.y - point.y).abs() < 1e-6);
        // Composing level by level matches the direct chain.
        let mut chained = FrameTransform::IDENTITY;
        for id in ids.iter().rev() {
            let frame = &layout.frames[&FrameId::Node(NodeId::Session(*id))];
            chained = frame.transform.then_inner(chained);
        }
        assert!((chained.scale - to_world.scale).abs() <= 1e-12 * to_world.scale);
    }

    #[test]
    fn grid_slots_fit_the_region() {
        let region = Rect::new(0.0, 0.0, 100.0, 30.0);
        for count in 1..20 {
            let slots = grid_slots(region, Size::new(120.0, 40.0), count, 1.0);
            assert_eq!(slots.len(), count);
            for slot in &slots {
                assert!(slot.right() <= region.right() + 1e-9);
                assert!(slot.bottom() <= region.bottom() + 1e-9);
            }
        }
    }

    impl LayoutEngine {
        fn default_config() -> Self {
            Self::new(LayoutConfig::default())
        }
    }
}
