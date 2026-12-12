//! Building run graphs and task trees from committed records.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{
    Body, ClusterKind, DocumentRecord, DocumentScope, EdgeKind, GraphCluster, GraphEdge, GraphNode,
    NodeStatus, PlanDocument, RunGraph, RunId, ScriptOutline, Step, StepKey, StepKind, TaskId,
    TaskRecord, TaskTree, TaskTreeNode, Workflow,
};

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

/// Build a definition's static outline: the graph a run of it starts from.
///
/// No task exists yet. Every step is a `planned` node keyed by its step path; `needs` become edges; a
/// `map` or `loop` is a cluster whose body steps are keyed under it (`<step>/<body step>`) and
/// owned by it. A `script` step that declares an outline is a cluster of its declared children,
/// keyed `<step>/<child key>`.
#[must_use]
pub fn outline(workflow: &Workflow) -> RunGraph {
    let mut builder = GraphBuilder::default();
    outline_block(&mut builder, &workflow.steps, None, None);
    RunGraph {
        run_id: RunId::new(""),
        seq: 0,
        nodes: builder.nodes,
        edges: builder.edges.into_iter().collect(),
        clusters: builder.clusters.into_values().collect(),
    }
}

fn outline_node(builder: &mut GraphBuilder, step: &Step, key: StepKey, cluster: Option<&StepKey>) {
    let kind = match &step.kind {
        StepKind::Plugin(plugin) => plugin.task_kind(),
        other => other.name().to_owned(),
    };
    builder.push(GraphNode {
        step_key: key.clone(),
        label: step.key.clone(),
        kind,
        status: NodeStatus::Planned,
        task: None,
        cluster: cluster.cloned(),
        restarts: 0,
        attempt: 0,
        abort_requested: false,
    });
    if let Some(cluster) = cluster {
        builder.edges.insert(GraphEdge {
            from: cluster.clone(),
            to: key.clone(),
            kind: EdgeKind::Owns,
        });
    }
    let (body, cluster_kind) = match &step.kind {
        StepKind::Map(map) => (&map.body, ClusterKind::Map),
        StepKind::Loop(looped) => (&looped.body, ClusterKind::Loop),
        StepKind::Script(script) => {
            if let Some(declared) = &script.outline {
                outline_script(builder, declared, key);
            }
            return;
        }
        _ => return,
    };
    let before = builder.nodes.len();
    match body {
        Body::Step(inner) => {
            let inner_key = prefixed(Some(&key), &inner.key);
            outline_node(builder, inner, inner_key, Some(&key));
        }
        Body::Block(block) => outline_block(builder, &block.steps, Some(&key), Some(&key)),
    }
    let members: Vec<StepKey> = builder.nodes[before..]
        .iter()
        .filter(|node| node.cluster.as_ref() == Some(&key))
        .map(|node| node.step_key.clone())
        .collect();
    let count = members.len() as u64;
    builder.clusters.insert(
        key.clone(),
        GraphCluster {
            key,
            kind: cluster_kind,
            members,
            summary: BTreeMap::from([(NodeStatus::Planned, count)]),
        },
    );
}

/// A script's declared children as a cluster under its node, keyed as the script keys them.
fn outline_script(builder: &mut GraphBuilder, declared: &ScriptOutline, key: StepKey) {
    let mut members = Vec::with_capacity(declared.steps.len());
    for step in &declared.steps {
        let child = prefixed(Some(&key), &step.key);
        builder.push(GraphNode {
            step_key: child.clone(),
            label: step.label.clone().unwrap_or_else(|| step.key.clone()),
            kind: step.kind.clone(),
            status: NodeStatus::Planned,
            task: None,
            cluster: Some(key.clone()),
            restarts: 0,
            attempt: 0,
            abort_requested: false,
        });
        builder.edges.insert(GraphEdge {
            from: key.clone(),
            to: child.clone(),
            kind: EdgeKind::Owns,
        });
        for need in &step.needs {
            builder.edges.insert(GraphEdge {
                from: prefixed(Some(&key), need),
                to: child.clone(),
                kind: EdgeKind::Needs,
            });
        }
        members.push(child);
    }
    let count = members.len() as u64;
    builder.clusters.insert(
        key.clone(),
        GraphCluster {
            key,
            kind: ClusterKind::Script,
            members,
            summary: BTreeMap::from([(NodeStatus::Planned, count)]),
        },
    );
}

fn outline_block(
    builder: &mut GraphBuilder,
    steps: &[Step],
    prefix: Option<&StepKey>,
    cluster: Option<&StepKey>,
) {
    for step in steps {
        let key = prefixed(prefix, &step.key);
        outline_node(builder, step, key.clone(), cluster);
        for need in &step.needs {
            builder.edges.insert(GraphEdge {
                from: prefixed(prefix, need),
                to: key.clone(),
                kind: EdgeKind::Needs,
            });
        }
    }
}

#[cfg(test)]
mod outline_tests {
    use bcode_workflow_models::{Block, Expr, JoinPolicy, MapStep, SleepStep};

    use super::*;

    #[test]
    fn outlines_steps_needs_and_clusters() {
        let sleep = |key: &str| Step::new(key.into(), StepKind::Sleep(SleepStep::default()));
        let workflow = Workflow::new(
            "outline",
            vec![
                sleep("plan"),
                Step::new(
                    "fan".into(),
                    StepKind::Map(MapStep {
                        over: Expr::new("input.xs"),
                        body: Body::Block(Block {
                            steps: vec![sleep("a"), sleep("b").with_needs(["a"])],
                            output_from: None,
                        }),
                        join: JoinPolicy::AllSettled,
                        concurrency: None,
                    }),
                )
                .with_needs(["plan"]),
            ],
        );
        let graph = outline(&workflow);
        let keys: Vec<&str> = graph
            .nodes
            .iter()
            .map(|node| node.step_key.as_str())
            .collect();
        assert_eq!(keys, ["plan", "fan", "fan/a", "fan/b"]);
        assert!(
            graph
                .nodes
                .iter()
                .all(|node| node.status == NodeStatus::Planned)
        );
        assert_eq!(graph.clusters.len(), 1);
        assert_eq!(graph.clusters[0].members.len(), 2);
        let needs = graph
            .edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Needs)
            .count();
        assert_eq!(needs, 2);
    }
}
