//! A run graph as an arrangement input: items keyed by step, zones from clusters, folds.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{GraphCluster, GraphNode, RunGraph, StepKey};
use bcode_workflow_ui_models::PersonWait;
use bmux_arrange::{Input, Item, Options, Size};

/// A node's size in world cells: wide enough for a short name and status, tall enough for a
/// card with three interior rows.
pub const NODE_SIZE: Size = Size::new(24.0, 5.0);

/// Deepest cluster nesting followed when building zone paths (a guard against cyclic
/// cluster membership in malformed graphs).
const MAX_ZONE_DEPTH: usize = 16;

/// A run graph indexed for layout and painting.
#[derive(Debug, Clone, Default)]
pub struct GraphModel {
    /// The graph as received.
    pub graph: Option<RunGraph>,
    /// Node positions in [`RunGraph::nodes`] by step key.
    by_key: BTreeMap<StepKey, usize>,
    /// Clusters by their producing step's key.
    clusters: BTreeMap<StepKey, GraphCluster>,
    /// Steps blocked on a person, and what for (a run's [`TaskDetail::waiting_on`]).
    ///
    /// [`TaskDetail::waiting_on`]: bcode_workflow_ui_models::TaskDetail::waiting_on
    blocked: BTreeMap<StepKey, PersonWait>,
}

impl GraphModel {
    /// Index `graph`.
    #[must_use]
    pub fn new(graph: RunGraph) -> Self {
        let by_key = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (node.step_key.clone(), position))
            .collect();
        let clusters = graph
            .clusters
            .iter()
            .map(|cluster| (cluster.key.clone(), cluster.clone()))
            .collect();
        Self {
            graph: Some(graph),
            by_key,
            clusters,
            blocked: BTreeMap::new(),
        }
    }

    /// Mark the steps in `blocked` as blocked on a person; every other step is not. Returns
    /// whether anything changed.
    pub fn set_blocked(&mut self, blocked: BTreeMap<StepKey, PersonWait>) -> bool {
        let changed = self.blocked != blocked;
        self.blocked = blocked;
        changed
    }

    /// What step `key` is blocked on a person for, if it is.
    #[must_use]
    pub fn blocked(&self, key: &StepKey) -> Option<PersonWait> {
        self.blocked.get(key).copied()
    }

    /// The node keyed `key`.
    #[must_use]
    pub fn node(&self, key: &StepKey) -> Option<&GraphNode> {
        let graph = self.graph.as_ref()?;
        self.by_key.get(key).and_then(|p| graph.nodes.get(*p))
    }

    /// Every node, in the graph's stable order.
    pub fn nodes(&self) -> impl Iterator<Item = &GraphNode> {
        self.graph.iter().flat_map(|graph| graph.nodes.iter())
    }

    /// The cluster produced by step `key`.
    #[must_use]
    pub fn cluster(&self, key: &StepKey) -> Option<&GraphCluster> {
        self.clusters.get(key)
    }

    /// Every cluster key.
    pub fn cluster_keys(&self) -> impl Iterator<Item = &StepKey> {
        self.clusters.keys()
    }

    /// The step that owns `key` by its key's prefix (`fan[0]` owns `fan[0]/check`), when the
    /// graph has it.
    #[must_use]
    pub fn parent(&self, key: &StepKey) -> Option<StepKey> {
        let (parent, _) = key.as_str().rsplit_once('/')?;
        let parent = StepKey::from(parent);
        self.by_key.contains_key(&parent).then_some(parent)
    }

    /// The zones `key` sits in, outermost first: its cluster's zones and the cluster itself,
    /// or (for a step inside a cluster member's body) its owning step's zones.
    #[must_use]
    pub fn zone_path(&self, key: &StepKey) -> Vec<StepKey> {
        let mut current = key.clone();
        for _ in 0..MAX_ZONE_DEPTH {
            if let Some(cluster) = self.node(&current).and_then(|node| node.cluster.clone()) {
                let mut path = self.zone_path_bounded(&cluster, MAX_ZONE_DEPTH);
                path.push(cluster);
                return path;
            }
            match self.parent(&current) {
                Some(parent) => current = parent,
                None => return Vec::new(),
            }
        }
        Vec::new()
    }

    fn zone_path_bounded(&self, key: &StepKey, depth: usize) -> Vec<StepKey> {
        if depth == 0 {
            return Vec::new();
        }
        let mut current = key.clone();
        for _ in 0..MAX_ZONE_DEPTH {
            if let Some(cluster) = self.node(&current).and_then(|node| node.cluster.clone()) {
                if &cluster == key {
                    return Vec::new();
                }
                let mut path = self.zone_path_bounded(&cluster, depth - 1);
                path.push(cluster);
                return path;
            }
            match self.parent(&current) {
                Some(parent) => current = parent,
                None => return Vec::new(),
            }
        }
        Vec::new()
    }

    /// The zone path a folded cluster `key` collapses: its own zones, then itself.
    #[must_use]
    pub fn cluster_zone(&self, key: &StepKey) -> Vec<StepKey> {
        let mut path = self.zone_path(key);
        path.push(key.clone());
        path
    }

    /// The arrangement input: every node at [`NODE_SIZE`] in its zones, sorted by graph
    /// order, every edge as a link (plus one from the owning step to each body step no edge
    /// leads to), and `folded` clusters (those the graph has) folded.
    #[must_use]
    pub fn input(&self, folded: &BTreeSet<StepKey>) -> Input<StepKey, StepKey, usize> {
        let mut input = Input {
            options: Options::default(),
            ..Input::default()
        };
        let Some(graph) = &self.graph else {
            return input;
        };
        for (order, node) in graph.nodes.iter().enumerate() {
            input.items.push(
                Item::new(node.step_key.clone(), NODE_SIZE.width, NODE_SIZE.height)
                    .in_zones(self.zone_path(&node.step_key))
                    .sorted_by(order),
            );
        }
        for edge in &graph.edges {
            input.links.push((edge.from.clone(), edge.to.clone()));
        }
        // A body step that nothing links to hangs off the step that owns it.
        for node in &graph.nodes {
            let linked = graph.edges.iter().any(|edge| edge.to == node.step_key);
            if !linked && let Some(parent) = self.parent(&node.step_key) {
                input.links.push((parent, node.step_key.clone()));
            }
        }
        for key in folded {
            if self.clusters.contains_key(key) {
                let zone = self.cluster_zone(key);
                input.fold_sizes.insert(zone.clone(), NODE_SIZE);
                input.folded.insert(zone);
            }
        }
        input
    }
}
