//! Building run graphs and task trees from committed records, and a definition's static
//! outline.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{
    ClusterKind, DocumentRecord, DocumentScope, EdgeKind, GraphCluster, GraphEdge, GraphNode,
    NodeStatus, PlanDocument, RunGraph, RunId, StepKey, TaskId, TaskRecord, TaskState, TaskTree,
    TaskTreeNode, Workflow, outline_block,
};

/// A definition's static outline, projected by the models crate so every consumer agrees.
pub use bcode_workflow_models::outline;

use crate::steps::{LOOP_KIND, MAP_KIND, SCRIPT_KIND};

fn label(key: &StepKey) -> String {
    let text = key.as_str();
    text.rsplit('/').next().unwrap_or(text).to_owned()
}

fn prefixed(prefix: Option<&StepKey>, key: &str) -> StepKey {
    prefix.map_or_else(
        || StepKey::from(key),
        |prefix| StepKey::from(format!("{prefix}/{key}")),
    )
}

#[derive(Default)]
struct GraphBuilder {
    nodes: Vec<GraphNode>,
    index: BTreeMap<StepKey, usize>,
    edges: BTreeSet<GraphEdge>,
    clusters: BTreeMap<StepKey, GraphCluster>,
    /// Outlined body nodes of `map` and `loop` steps, by the step's key. They stand in for the
    /// elements or iterations until the first one exists.
    templates: BTreeMap<StepKey, BTreeSet<StepKey>>,
    /// Clusters with at least one task.
    live_clusters: BTreeSet<StepKey>,
    /// Planned steps of blocks that ended: they can no longer start.
    ended: BTreeSet<StepKey>,
}

impl GraphBuilder {
    /// Add a node, replacing an earlier one with the same key in place.
    fn push(&mut self, node: GraphNode) {
        if let Some(position) = self.index.get(&node.step_key) {
            self.nodes[*position] = node;
        } else {
            self.index.insert(node.step_key.clone(), self.nodes.len());
            self.nodes.push(node);
        }
    }

    fn node_mut(&mut self, key: &StepKey) -> Option<&mut GraphNode> {
        self.index
            .get(key)
            .copied()
            .map(|position| &mut self.nodes[position])
    }

    fn kind_of(&self, key: &StepKey) -> Option<String> {
        self.index
            .get(key)
            .map(|position| self.nodes[*position].kind.clone())
    }

    fn add_member(&mut self, cluster: &StepKey, kind: ClusterKind, member: &StepKey) {
        let entry = self
            .clusters
            .entry(cluster.clone())
            .or_insert_with(|| GraphCluster {
                key: cluster.clone(),
                kind,
                members: Vec::new(),
                summary: BTreeMap::new(),
            });
        if !entry.members.contains(member) {
            entry.members.push(member.clone());
        }
    }

    /// Planned nodes from an outline, keeping nodes already present.
    fn add_outline(&mut self, outline: RunGraph) {
        for cluster in &outline.clusters {
            if matches!(cluster.kind, ClusterKind::Map | ClusterKind::Loop) {
                let below = format!("{}/", cluster.key);
                let descendants = outline
                    .nodes
                    .iter()
                    .filter(|node| node.step_key.as_str().starts_with(&below))
                    .map(|node| node.step_key.clone());
                self.templates
                    .entry(cluster.key.clone())
                    .or_default()
                    .extend(descendants);
            }
        }
        for node in outline.nodes {
            if !self.index.contains_key(&node.step_key) {
                self.push(node);
            }
        }
        self.edges.extend(outline.edges);
        for cluster in outline.clusters {
            for member in &cluster.members {
                self.add_member(&cluster.key, cluster.kind, member);
            }
        }
    }

    /// Planned nodes, edges and outlined bodies from a block's plan document, which reflects
    /// plan edits.
    fn add_plan(&mut self, plan: &PlanDocument, prefix: Option<&StepKey>, block_ended: bool) {
        self.add_outline(outline_block(&plan.steps, prefix));
        for step in &plan.steps {
            let key = prefixed(prefix, &step.key);
            if block_ended {
                self.ended.insert(key.clone());
            }
            let skipped = plan.skipped.contains(&step.key);
            let task = plan.started.get(&step.key).copied();
            if let Some(node) = self.node_mut(&key) {
                if skipped {
                    node.status = NodeStatus::Skipped;
                }
                node.task = node.task.or(task);
            }
        }
    }

    /// A task's node, its cluster membership and its ownership edge.
    fn add_task(&mut self, task: &TaskRecord, owner: Option<&TaskRecord>) {
        let Some(key) = &task.step_key else {
            return;
        };
        let status = NodeStatus::from_state(&task.state);
        let cluster_kind = owner.and_then(|owner| match owner.kind.as_str() {
            MAP_KIND => Some(ClusterKind::Map),
            LOOP_KIND => Some(ClusterKind::Loop),
            SCRIPT_KIND => Some(ClusterKind::Script),
            _ => None,
        });
        let cluster = cluster_kind
            .and(owner)
            .and_then(|owner| owner.step_key.clone());
        if let (Some(kind), Some(cluster_key)) = (cluster_kind, &cluster) {
            self.add_member(cluster_key, kind, key);
            self.live_clusters.insert(cluster_key.clone());
            self.edges.insert(GraphEdge {
                from: cluster_key.clone(),
                to: key.clone(),
                kind: EdgeKind::Owns,
            });
        }
        let kind = self.kind_of(key).unwrap_or_else(|| task.kind.clone());
        self.push(GraphNode {
            step_key: key.clone(),
            label: label(key),
            kind,
            status,
            task: Some(task.id),
            cluster,
            restarts: task.restarts,
            attempt: task.attempt,
            abort_requested: task.abort_requested,
        });
    }

    /// Drop the outlined bodies of `map` and `loop` steps whose elements or iterations exist.
    fn drop_replaced_templates(&mut self) {
        let mut gone = BTreeSet::new();
        for (cluster, templates) in &self.templates {
            if self.live_clusters.contains(cluster) {
                gone.extend(templates.iter().cloned());
            }
        }
        if gone.is_empty() {
            return;
        }
        self.nodes.retain(|node| !gone.contains(&node.step_key));
        self.index = self
            .nodes
            .iter()
            .enumerate()
            .map(|(position, node)| (node.step_key.clone(), position))
            .collect();
        self.edges
            .retain(|edge| !gone.contains(&edge.from) && !gone.contains(&edge.to));
        self.clusters.retain(|key, _| !gone.contains(key));
        for cluster in self.clusters.values_mut() {
            cluster.members.retain(|member| !gone.contains(member));
        }
    }

    /// Settle what can no longer start: a planned step of a block that ended, and a planned
    /// member of a cluster whose step has finished, are skipped. Nodes are in outline order,
    /// so an owner is settled before its members.
    fn settle_unreachable(&mut self) {
        for position in 0..self.nodes.len() {
            let node = &self.nodes[position];
            if node.status != NodeStatus::Planned {
                continue;
            }
            if self.ended.contains(&node.step_key) {
                self.nodes[position].status = NodeStatus::Skipped;
                continue;
            }
            let owner_final = node
                .cluster
                .as_ref()
                .and_then(|cluster| self.index.get(cluster))
                .is_some_and(|owner| self.nodes[*owner].status.is_final());
            if owner_final {
                self.nodes[position].status = NodeStatus::Skipped;
            }
        }
    }

    fn finish(mut self, run: &RunId, seq: u64) -> RunGraph {
        self.drop_replaced_templates();
        self.settle_unreachable();
        let statuses: BTreeMap<&StepKey, NodeStatus> = self
            .nodes
            .iter()
            .map(|node| (&node.step_key, node.status))
            .collect();
        for cluster in self.clusters.values_mut() {
            cluster.summary.clear();
            for member in &cluster.members {
                if let Some(status) = statuses.get(member) {
                    *cluster
                        .summary
                        .entry(status.as_str().to_owned())
                        .or_default() += 1;
                }
            }
        }
        RunGraph {
            run_id: run.clone(),
            seq,
            nodes: self.nodes,
            edges: self.edges.into_iter().collect(),
            clusters: self.clusters.into_values().collect(),
        }
    }
}

/// Build a run's graph: one node per step, keyed by step key.
///
/// Equivalent to [`run_graph_with_definition`] without the definition: steps appear once the
/// block holding them has started.
#[must_use]
pub fn run_graph(
    run: &RunId,
    seq: u64,
    tasks: &[TaskRecord],
    documents: &[DocumentRecord],
) -> RunGraph {
    run_graph_with_definition(run, seq, tasks, documents, None)
}

/// Build a run's graph: the static outline of what has not started, merged with live task
/// nodes, keyed by step key, so a live graph shows the whole plan from the start instead of
/// growing from nothing.
///
/// * Each started block contributes its plan document, as plan edits left it: its steps
///   (`planned`, or `skipped` once skipped) and the outlined bodies of its `map` and `loop`
///   steps and the declared children of its `script` steps.
/// * Before the root block has started, `definition`'s outline stands in for its plan.
/// * A task replaces the planned node with its step key. A `map` or `loop` produces a cluster
///   of its element or iteration nodes; its outlined body, keyed `<step>/<body step>`, stands
///   in for them until the first exists. A script's declared children are keyed as the
///   script keys its calls, so they turn live in place, and the script's other calls join
///   its cluster.
/// * A planned step of a block that ended, by finishing, failing or being aborted early, and
///   a planned member of a cluster whose step has finished, can no longer start and are
///   `skipped`.
#[must_use]
pub fn run_graph_with_definition(
    run: &RunId,
    seq: u64,
    tasks: &[TaskRecord],
    documents: &[DocumentRecord],
    definition: Option<&Workflow>,
) -> RunGraph {
    let by_id: BTreeMap<TaskId, &TaskRecord> = tasks.iter().map(|task| (task.id, task)).collect();
    let mut builder = GraphBuilder::default();
    let mut root_planned = false;
    for document in documents {
        let DocumentScope::Task { task } = document.scope else {
            continue;
        };
        if document.kind != PlanDocument::KIND {
            continue;
        }
        if let Ok(plan) = serde_json::from_value::<PlanDocument>(document.value.clone()) {
            let block = by_id.get(&task);
            let prefix = block.and_then(|block| block.step_key.as_ref());
            root_planned |= prefix.is_none();
            builder.add_plan(&plan, prefix, block.is_some_and(|block| ended(block)));
        }
    }
    if !root_planned && let Some(definition) = definition {
        let outline = outline(definition);
        if tasks.iter().any(|task| task.owner.is_none() && ended(task)) {
            builder.ended.extend(
                outline
                    .nodes
                    .iter()
                    .filter(|node| node.cluster.is_none())
                    .map(|node| node.step_key.clone()),
            );
        }
        builder.add_outline(outline);
    }
    for task in tasks {
        let owner = task.owner.and_then(|owner| by_id.get(&owner).copied());
        builder.add_task(task, owner);
    }
    builder.finish(run, seq)
}

/// Whether a block can no longer start steps: it is terminal, or holding its outcome while
/// owned work drains.
const fn ended(block: &TaskRecord) -> bool {
    matches!(
        block.state,
        TaskState::Terminal { .. } | TaskState::Completing { .. }
    )
}

fn tree_node(
    task: &TaskRecord,
    children: &BTreeMap<Option<TaskId>, Vec<&TaskRecord>>,
) -> TaskTreeNode {
    TaskTreeNode {
        task: task.id,
        kind: task.kind.clone(),
        step_key: task.step_key.clone(),
        status: NodeStatus::from_state(&task.state),
        abort_requested: task.abort_requested,
        children: children
            .get(&Some(task.id))
            .map(|owned| {
                owned
                    .iter()
                    .map(|child| tree_node(child, children))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Build a run's ownership tree.
#[must_use]
pub fn task_tree(run: &RunId, seq: u64, tasks: &[TaskRecord]) -> TaskTree {
    let mut children: BTreeMap<Option<TaskId>, Vec<&TaskRecord>> = BTreeMap::new();
    for task in tasks {
        children.entry(task.owner).or_default().push(task);
    }
    let root = children
        .get(&None)
        .and_then(|roots| roots.first())
        .map(|root| tree_node(root, &children));
    TaskTree {
        run_id: run.clone(),
        seq,
        root,
    }
}
