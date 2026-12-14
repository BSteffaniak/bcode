//! A definition's outline: the run graph it would start as, before any task exists.
//!
//! Step keys follow the engine's projection: a top-level step is keyed by its own key, and a
//! step inside a `map` or `loop` body by `<owner>/<key>`. Each `map` and `loop` becomes a
//! cluster of its body's steps, so the outline folds and unfolds like a live run.

use std::collections::BTreeMap;

use bcode_workflow_models::{
    Body, ClusterKind, EdgeKind, GraphCluster, GraphEdge, GraphNode, NodeStatus, RunGraph, RunId,
    Step, StepKey, StepKind, Workflow,
};

/// The run graph `workflow` starts as: every step planned.
#[must_use]
pub fn outline(workflow: &Workflow) -> RunGraph {
    let mut graph = RunGraph {
        run_id: RunId::new(format!("outline:{}", workflow.name)),
        seq: 0,
        nodes: Vec::new(),
        edges: Vec::new(),
        clusters: Vec::new(),
    };
    add_steps(&mut graph, &workflow.steps, None, None);
    graph.edges.sort();
    graph.edges.dedup();
    graph
}

fn key_in(prefix: Option<&StepKey>, key: &str) -> StepKey {
    prefix.map_or_else(
        || StepKey::new(key),
        |prefix| StepKey::new(format!("{prefix}/{key}")),
    )
}

fn add_steps(
    graph: &mut RunGraph,
    steps: &[Step],
    prefix: Option<&StepKey>,
    cluster: Option<&StepKey>,
) {
    for step in steps {
        let key = key_in(prefix, &step.key);
        graph.nodes.push(GraphNode {
            step_key: key.clone(),
            label: step.key.clone(),
            kind: step.kind.name().to_owned(),
            status: NodeStatus::Planned,
            task: None,
            cluster: cluster.cloned(),
            restarts: 0,
            attempt: 0,
            abort_requested: false,
        });
        if let Some(cluster) = cluster
            && let Some(entry) = graph.clusters.iter_mut().find(|c| &c.key == cluster)
        {
            entry.members.push(key.clone());
            *entry.summary.entry(NodeStatus::Planned).or_default() += 1;
        }
        for need in &step.needs {
            graph.edges.push(GraphEdge {
                from: key_in(prefix, need),
                to: key.clone(),
                kind: EdgeKind::Needs,
            });
        }
        let body = match &step.kind {
            StepKind::Map(map) => Some((ClusterKind::Map, &map.body)),
            StepKind::Loop(repeat) => Some((ClusterKind::Loop, &repeat.body)),
            _ => None,
        };
        if let Some((kind, body)) = body {
            graph.clusters.push(GraphCluster {
                key: key.clone(),
                kind,
                members: Vec::new(),
                summary: BTreeMap::new(),
            });
            let first = graph.nodes.len();
            match body {
                Body::Step(inner) => {
                    add_steps(graph, std::slice::from_ref(inner), Some(&key), Some(&key));
                }
                Body::Block(block) => add_steps(graph, &block.steps, Some(&key), Some(&key)),
            }
            // The cluster's own step owns the body's entry steps.
            let entries: Vec<StepKey> = graph.nodes[first..]
                .iter()
                .filter(|node| node.cluster.as_ref() == Some(&key))
                .filter(|node| {
                    !graph
                        .edges
                        .iter()
                        .any(|edge| edge.to == node.step_key && edge.kind == EdgeKind::Needs)
                })
                .map(|node| node.step_key.clone())
                .collect();
            for entry in entries {
                graph.edges.push(GraphEdge {
                    from: key.clone(),
                    to: entry,
                    kind: EdgeKind::Owns,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bcode_workflow_models::{Block, Expr, JoinPolicy, MapStep, SleepStep};

    use super::*;

    fn sleep(key: &str) -> Step {
        Step::new(key.into(), StepKind::Sleep(SleepStep::default()))
    }

    #[test]
    fn steps_become_planned_nodes_with_need_edges_and_map_clusters() {
        let workflow = Workflow::new(
            "release",
            vec![
                sleep("build"),
                Step::new(
                    "fan".into(),
                    StepKind::Map(MapStep {
                        over: Expr::new("[1, 2]"),
                        body: Body::Block(Block {
                            steps: vec![sleep("check"), sleep("report").with_needs(["check"])],
                            output_from: None,
                        }),
                        join: JoinPolicy::AllSettled,
                        concurrency: None,
                    }),
                )
                .with_needs(["build"]),
            ],
        );
        let graph = outline(&workflow);
        let keys: Vec<&str> = graph.nodes.iter().map(|n| n.step_key.as_str()).collect();
        assert_eq!(keys, ["build", "fan", "fan/check", "fan/report"]);
        assert!(graph.nodes.iter().all(|n| n.status == NodeStatus::Planned));
        assert_eq!(graph.clusters.len(), 1);
        assert_eq!(graph.clusters[0].members.len(), 2);
        assert!(graph.edges.contains(&GraphEdge {
            from: StepKey::new("fan"),
            to: StepKey::new("fan/check"),
            kind: EdgeKind::Owns,
        }));
        assert!(graph.edges.contains(&GraphEdge {
            from: StepKey::new("fan/check"),
            to: StepKey::new("fan/report"),
            kind: EdgeKind::Needs,
        }));
    }
}
