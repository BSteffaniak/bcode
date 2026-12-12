//! Building run graphs and task trees from committed records, and a definition's static
//! outline.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{
    ClusterKind, DocumentRecord, DocumentScope, EdgeKind, GraphCluster, GraphEdge, GraphNode,
    NodeStatus, PlanDocument, RunGraph, RunId, StepKey, TaskId, TaskRecord, TaskTree, TaskTreeNode,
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
        || StepKey::new(key),
        |prefix| StepKey::new(format!("{prefix}/{key}")),
    )
}

#[derive(Default)]
struct GraphBuilder {
    nodes: Vec<GraphNode>,
    index: BTreeMap<StepKey, usize>,
    edges: BTreeSet<GraphEdge>,
    clusters: BTreeMap<StepKey, GraphCluster>,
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

    fn kind_of(&self, key: &StepKey) -> Option<String> {
        self.index
            .get(key)
            .map(|position| self.nodes[*position].kind.clone())
    }

    /// Planned nodes and `needs` edges from a block's plan document.
    fn add_plan(&mut self, plan: &PlanDocument, prefix: Option<&StepKey>) {
        for step in &plan.steps {
            let key = prefixed(prefix, &step.key);
            self.push(GraphNode {
                step_key: key.clone(),
                label: step.key.clone(),
                kind: step.kind.name().to_owned(),
                status: if plan.skipped.contains(&step.key) {
                    NodeStatus::Skipped
                } else {
                    NodeStatus::Planned
                },
                task: plan.started.get(&step.key).copied(),
                cluster: None,
                restarts: 0,
                attempt: 0,
                abort_requested: false,
            });
            for need in &step.needs {
                self.edges.insert(GraphEdge {
                    from: prefixed(prefix, need),
                    to: key.clone(),
                    kind: EdgeKind::Needs,
                });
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
            let entry = self
                .clusters
                .entry(cluster_key.clone())
                .or_insert_with(|| GraphCluster {
                    key: cluster_key.clone(),
                    kind,
                    members: Vec::new(),
                    summary: BTreeMap::new(),
                });
            entry.members.push(key.clone());
            *entry.summary.entry(status).or_default() += 1;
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
}

/// Build a run's graph: one node per step, keyed by step key.
///
/// Planned steps that have not started appear as `planned`, or `skipped` once skipped. A `map`
/// or `loop` produces a cluster of its element or iteration nodes.
#[must_use]
pub fn run_graph(
    run: &RunId,
    seq: u64,
    tasks: &[TaskRecord],
    documents: &[DocumentRecord],
) -> RunGraph {
    let by_id: BTreeMap<TaskId, &TaskRecord> = tasks.iter().map(|task| (task.id, task)).collect();
    let mut builder = GraphBuilder::default();
    for document in documents {
        let DocumentScope::Task { task } = document.scope else {
            continue;
        };
        if document.kind != PlanDocument::KIND {
            continue;
        }
        if let Ok(plan) = serde_json::from_value::<PlanDocument>(document.value.clone()) {
            let prefix = by_id.get(&task).and_then(|block| block.step_key.as_ref());
            builder.add_plan(&plan, prefix);
        }
    }
    for task in tasks {
        let owner = task.owner.and_then(|owner| by_id.get(&owner).copied());
        builder.add_task(task, owner);
    }
    RunGraph {
        run_id: run.clone(),
        seq,
        nodes: builder.nodes,
        edges: builder.edges.into_iter().collect(),
        clusters: builder.clusters.into_values().collect(),
    }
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
