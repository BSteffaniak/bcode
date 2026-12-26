//! The graph plane shared by the outline preview, the live run view and the editor.
//!
//! A [`GraphView`] holds a run graph ([`GraphModel`]), arranges it with a
//! [`bmux_arrange::Arranger`] (so a growing graph keeps its existing nodes in place, and pinned
//! nodes stay where they were dropped), converts the arrangement into an
//! [`ArrangedPlane`], and eases nodes to their new places with [`ItemTransitions`]. The
//! selection is kept by step key and its screen position is anchored across every relayout.
//!
//! # One geometry
//!
//! Painting writes back what it drew: the plane index as drawn at that frame (moving items
//! included), the overview and the widened items. Pointer hit tests, keyboard navigation and
//! the editor's ports all read that retained geometry, so input agrees with the last frame on
//! screen. A relayout replaces the index with the new arrangement until the next paint.

mod input;
mod model;
mod paint;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use bcode_workflow_models::{NodeStatus, RunGraph, StepKey};
use bmux_arrange::{Arranger, InputKey};
use bmux_tui_components::plane::{
    ActivityClock, ArrangedPlane, ExpandedItem, Heading, ItemId, ItemTransitions, Lineage,
    OverviewLayout, PlaneController, PlaneIndex, PlaneInputConfig, PlaneInputContext, PlaneScratch,
    PlaneState, TransitionConfig,
};

pub use input::PlaneEvent;
pub use model::{GraphModel, NODE_SIZE};
pub use paint::PlanePaintRequest;

/// Clusters larger than this start folded the first time they appear.
pub const AUTO_FOLD_MEMBERS: usize = 12;

/// What is selected on a plane.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Selection {
    /// A node, by step key.
    Node(StepKey),
    /// A folded cluster, by its producing step's key.
    Cluster(StepKey),
}

impl Selection {
    /// The step key the selection names.
    #[must_use]
    pub const fn key(&self) -> &StepKey {
        match self {
            Self::Node(key) | Self::Cluster(key) => key,
        }
    }
}

/// Whether motion is reduced (every change applies at once).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Motion {
    /// Eased moves and pulsing status.
    #[default]
    Full,
    /// No animation.
    Reduced,
}

/// One plane's state. See the [module docs](self).
#[derive(Debug)]
pub struct GraphView {
    model: GraphModel,
    ids: BTreeMap<StepKey, ItemId>,
    next_id: u64,
    arranger: Arranger<StepKey, StepKey>,
    plane: Option<ArrangedPlane<StepKey, StepKey>>,
    input_key: Option<InputKey>,
    folded: BTreeSet<StepKey>,
    seen_clusters: BTreeSet<StepKey>,
    selected: Option<Selection>,
    /// Dim everything outside the selection's lineage.
    pub trace: bool,
    /// The camera.
    pub state: PlaneState,
    /// Pointer gestures and the hovered item.
    pub controller: PlaneController,
    transitions: ItemTransitions,
    activity: ActivityClock,
    running_since: BTreeMap<StepKey, Instant>,
    lineage: Lineage,
    /// The index input hit tests: as last drawn (layout write-back), or as arranged by a
    /// relayout since.
    drawn: PlaneIndex,
    /// The widened items as last drawn (layout write-back).
    pub expanded: Vec<ExpandedItem>,
    /// The overview as last drawn (layout write-back).
    pub overview: Option<OverviewLayout>,
    /// Paint buffers reused frame after frame.
    pub scratch: PlaneScratch,
    needs_framing: bool,
}

impl Default for GraphView {
    fn default() -> Self {
        Self::new(Motion::Full)
    }
}

impl GraphView {
    /// An empty plane with `motion`.
    #[must_use]
    pub fn new(motion: Motion) -> Self {
        let (transitions, activity) = match motion {
            Motion::Full => (TransitionConfig::DEFAULT, ActivityClock::DEFAULT),
            Motion::Reduced => (TransitionConfig::REDUCED, ActivityClock::REDUCED),
        };
        Self {
            model: GraphModel::default(),
            ids: BTreeMap::new(),
            next_id: 1,
            arranger: Arranger::new(),
            plane: None,
            input_key: None,
            folded: BTreeSet::new(),
            seen_clusters: BTreeSet::new(),
            selected: None,
            trace: false,
            state: PlaneState::default(),
            controller: PlaneController::new(PlaneInputConfig::DEFAULT),
            transitions: ItemTransitions::new(transitions),
            activity,
            running_since: BTreeMap::new(),
            lineage: Lineage::default(),
            drawn: PlaneIndex::default(),
            expanded: Vec::new(),
            overview: None,
            scratch: PlaneScratch::default(),
            needs_framing: true,
        }
    }

    /// The graph shown.
    #[must_use]
    pub const fn model(&self) -> &GraphModel {
        &self.model
    }

    /// The arranged plane, once a graph was arranged, even one without nodes.
    #[must_use]
    pub const fn plane(&self) -> Option<&ArrangedPlane<StepKey, StepKey>> {
        self.plane.as_ref()
    }

    /// The index as last drawn, or as arranged by a relayout since.
    #[must_use]
    pub const fn drawn(&self) -> &PlaneIndex {
        &self.drawn
    }

    /// The selection's lineage.
    #[must_use]
    pub const fn lineage(&self) -> &Lineage {
        &self.lineage
    }

    /// The folded clusters.
    #[must_use]
    pub const fn folded(&self) -> &BTreeSet<StepKey> {
        &self.folded
    }

    /// The pinned nodes and where.
    #[must_use]
    pub const fn pins(&self) -> &BTreeMap<StepKey, (f64, f64)> {
        self.arranger.pins()
    }

    /// The stable plane id of step `key`, assigned on first sight and not reused until
    /// [`Self::clear`].
    pub fn item_id(&mut self, key: &StepKey) -> ItemId {
        if let Some(id) = self.ids.get(key) {
            return *id;
        }
        let id = ItemId(self.next_id);
        self.next_id += 1;
        self.ids.insert(key.clone(), id);
        id
    }

    /// Show `graph` at `now`: rearrange when its layout input changed (keeping existing nodes
    /// in place and the selection where it is on screen) and ease nodes to their places.
    /// Returns whether `graph` differs from the one shown. Marks made by [`Self::set_blocked`]
    /// are dropped.
    pub fn set_graph(&mut self, graph: RunGraph, now: Instant) -> bool {
        let changed = self.model.graph.as_ref() != Some(&graph);
        self.model = GraphModel::new(graph);
        for key in self.model.cluster_keys() {
            if self.seen_clusters.insert(key.clone())
                && self
                    .model
                    .cluster(key)
                    .is_some_and(|c| c.members.len() > AUTO_FOLD_MEMBERS)
            {
                self.folded.insert(key.clone());
            }
        }
        self.track_activity(now);
        self.relayout(now);
        changed
    }

    /// Mark the steps blocked on a person (see [`GraphModel::set_blocked`]). Returns whether
    /// anything changed.
    pub fn set_blocked(
        &mut self,
        blocked: BTreeMap<StepKey, bcode_workflow_ui_models::PersonWait>,
    ) -> bool {
        self.model.set_blocked(blocked)
    }

    /// Clear the plane (another run or definition is about to be shown).
    pub fn clear(&mut self) {
        *self = Self::new(if self.activity.period.is_zero() {
            Motion::Reduced
        } else {
            Motion::Full
        });
    }

    fn track_activity(&mut self, now: Instant) {
        let running: BTreeSet<StepKey> = self
            .model
            .nodes()
            .filter(|node| matches!(node.status, NodeStatus::Running | NodeStatus::Completing))
            .map(|node| node.step_key.clone())
            .collect();
        self.running_since.retain(|key, _| running.contains(key));
        for key in running {
            self.running_since.entry(key).or_insert(now);
        }
    }

    /// Since when this view has shown step `key` running, for its pulse.
    #[must_use]
    pub fn running_since(&self, key: &StepKey) -> Option<Instant> {
        self.running_since.get(key).copied()
    }

    /// The activity clock nodes pulse with.
    #[must_use]
    pub const fn activity(&self) -> ActivityClock {
        self.activity
    }

    /// The transitions nodes move with.
    #[must_use]
    pub const fn transitions(&self) -> &ItemTransitions {
        &self.transitions
    }

    /// Arrange the current graph again when its layout input changed.
    pub fn relayout(&mut self, now: Instant) {
        let input = self.model.input(&self.folded);
        let key = input.key();
        if self.input_key == Some(key) && self.plane.is_some() {
            self.update_lineage();
            return;
        }
        self.input_key = Some(key);
        let anchor = self
            .selected_item()
            .zip(self.plane.as_ref())
            .and_then(|(item, plane)| plane.anchor(&self.state, item));
        for item in &input.items {
            self.item_id(&item.id);
        }
        let ids = &self.ids;
        let arrangement = self.arranger.arrange(&input);
        let mut plane = ArrangedPlane::from_arrangement(arrangement, |id| {
            ids.get(id).copied().unwrap_or(ItemId(0))
        });
        plane.zone_config.bridge_gap = input.options.layer_gap;
        self.transitions.retarget(now, &plane.index);
        if let Some(anchor) = anchor {
            // The anchored item may now be drawn as a fold, or not at all.
            let item = self.selected.as_ref().and_then(|s| self.item_in(&plane, s));
            if let Some(item) = item {
                plane.restore_anchor(
                    &mut self.state,
                    bmux_tui_components::plane::PlaneAnchor { item, ..anchor },
                );
            }
        }
        self.drawn = plane.index.clone();
        self.plane = Some(plane);
        self.update_lineage();
    }

    fn item_in(
        &self,
        plane: &ArrangedPlane<StepKey, StepKey>,
        selection: &Selection,
    ) -> Option<ItemId> {
        match selection {
            Selection::Node(key) => plane.item_of(key),
            Selection::Cluster(key) => self
                .model
                .cluster(key)
                .and_then(|cluster| cluster.members.iter().find_map(|m| plane.item_of(m))),
        }
    }

    fn update_lineage(&mut self) {
        let item = self.selected_item();
        self.lineage = self
            .plane
            .as_ref()
            .map_or_default(|plane| plane.lineage(item));
    }

    /// The selection.
    #[must_use]
    pub const fn selection(&self) -> Option<&Selection> {
        self.selected.as_ref()
    }

    /// The plane item drawn for the selection.
    #[must_use]
    pub fn selected_item(&self) -> Option<ItemId> {
        let plane = self.plane.as_ref()?;
        self.item_in(plane, self.selected.as_ref()?)
    }

    /// What plane item `item` stands for: a folded cluster or a node.
    #[must_use]
    pub fn selection_of(&self, item: ItemId) -> Option<Selection> {
        let plane = self.plane.as_ref()?;
        if let Some(fold) = plane.fold(item) {
            return fold.zone.last().cloned().map(Selection::Cluster);
        }
        plane
            .placement(item)
            .map(|placement| Selection::Node(placement.id.clone()))
    }

    /// Select `selection` (or nothing).
    pub fn select(&mut self, selection: Option<Selection>) {
        self.selected = selection;
        self.update_lineage();
    }

    /// Select what plane item `item` stands for and reveal it.
    pub fn select_item(&mut self, item: ItemId, now: Instant) {
        self.select(self.selection_of(item));
        if self.plane.is_some() {
            let _ = self
                .controller
                .reveal(&mut self.state, &self.drawn, item, now);
        }
    }

    /// Select the first node when nothing is selected.
    pub fn ensure_selection(&mut self) {
        if self.selected.is_some() {
            return;
        }
        let first = self
            .model
            .nodes()
            .find(|node| {
                self.plane
                    .as_ref()
                    .and_then(|p| p.item_of(&node.step_key))
                    .is_some()
            })
            .map(|node| Selection::Node(node.step_key.clone()));
        self.select(first);
    }

    /// Fold or unfold cluster `key` at `now`; returns whether the graph has that cluster.
    pub fn toggle_fold(&mut self, key: &StepKey, now: Instant) -> bool {
        if self.model.cluster(key).is_none() {
            return false;
        }
        if self.folded.remove(key) {
            if self.selected == Some(Selection::Cluster(key.clone())) {
                let first = self
                    .model
                    .cluster(key)
                    .and_then(|c| c.members.first().cloned());
                self.selected = first.map(Selection::Node);
            }
        } else {
            self.folded.insert(key.clone());
            let inside = self.selected.as_ref().is_some_and(|s| {
                let selected = s.key();
                selected == key || self.model.zone_path(selected).contains(key)
            });
            if inside || matches!(&self.selected, Some(Selection::Node(k)) if k == key) {
                self.selected = Some(Selection::Cluster(key.clone()));
            }
        }
        self.relayout(now);
        true
    }

    /// The cluster to fold or unfold for the selection: a selected fold, a selected
    /// cluster-producing step, or the cluster a selected node is in.
    #[must_use]
    pub fn fold_target(&self) -> Option<StepKey> {
        match self.selected.as_ref()? {
            Selection::Cluster(key) => Some(key.clone()),
            Selection::Node(key) => {
                if self.model.cluster(key).is_some() {
                    Some(key.clone())
                } else {
                    self.model.node(key).and_then(|node| node.cluster.clone())
                }
            }
        }
    }

    /// Pin step `key`'s top-left corner at world `(x, y)` and arrange again.
    pub fn pin(&mut self, key: StepKey, x: f64, y: f64, now: Instant) {
        self.arranger.pin(key, x, y);
        self.input_key = None;
        self.relayout(now);
    }

    /// Let the layout place step `key` again; returns whether it was pinned.
    pub fn unpin(&mut self, key: &StepKey, now: Instant) -> bool {
        let pinned = self.arranger.unpin(key).is_some();
        if pinned {
            self.input_key = None;
            self.relayout(now);
        }
        pinned
    }

    /// Restore pins (an editor reopening a definition it pinned before).
    pub fn restore_pins(&mut self, pins: &BTreeMap<StepKey, (f64, f64)>, now: Instant) {
        for (key, (x, y)) in pins {
            self.arranger.pin(key.clone(), *x, *y);
        }
        self.input_key = None;
        self.relayout(now);
    }

    /// The input context for pointer events: the drawn index, overview and widened items.
    #[must_use]
    pub fn input_context(&self) -> PlaneInputContext<'_> {
        PlaneInputContext::new(&self.drawn)
            .overview(self.overview.as_ref())
            .selected(self.selected_item())
            .expanded(&self.expanded)
    }

    /// Move the selection toward `heading` over the drawn geometry; returns whether it moved.
    pub fn move_selection(&mut self, heading: Heading, now: Instant) -> bool {
        let selected = self.selected_item();
        let linked: BTreeSet<ItemId> = match heading {
            Heading::Left | Heading::Up => self.lineage.upstream.clone(),
            Heading::Right | Heading::Down => self.lineage.downstream.clone(),
        };
        let next =
            self.controller
                .move_selection(&self.state, &self.drawn, selected, heading, &linked);
        match next {
            Some(item) if Some(item) != selected => {
                self.select_item(item, now);
                true
            }
            _ => false,
        }
    }

    /// Frame the whole graph on the next paint.
    pub const fn request_framing(&mut self) {
        self.needs_framing = true;
    }

    /// Whether the next paint frames the graph (and clears the request).
    pub const fn take_framing(&mut self) -> bool {
        std::mem::replace(&mut self.needs_framing, false)
    }

    /// Whether nodes pulse: the graph has a running node (on screen or not) and motion is not
    /// reduced.
    #[must_use]
    pub fn pulsing(&self) -> bool {
        !self.running_since.is_empty() && !self.activity.period.is_zero()
    }

    /// Advance motion to `now` and return when the next frame is due: while the camera
    /// eases, while nodes move, and while running nodes pulse.
    pub fn advance(&mut self, now: Instant) -> Option<Instant> {
        let interval = self.controller.config.frame_interval;
        let camera = self.state.advance(now, interval);
        let motion = self.transitions.advance(now, interval);
        let pulse = if self.pulsing() {
            self.activity.next_frame(now, interval)
        } else {
            None
        };
        [camera, motion, pulse].into_iter().flatten().min()
    }

    /// The interval between animation frames.
    #[must_use]
    pub const fn frame_interval(&self) -> Duration {
        self.controller.config.frame_interval
    }

    pub(crate) fn write_back(
        &mut self,
        drawn: PlaneIndex,
        expanded: Vec<ExpandedItem>,
        overview: Option<OverviewLayout>,
    ) {
        self.drawn = drawn;
        self.expanded = expanded;
        self.overview = overview;
    }
}
