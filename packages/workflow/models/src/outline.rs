//! A definition's static outline: the run graph a run of it starts from.
//!
//! This is a pure transform of an owned [`Workflow`] into a [`RunGraph`], with no I/O, so every
//! consumer (the engine's catalog discovery, previews and editors) projects outlines the same
//! way. A top-level step is keyed by its own key, and a step inside a `map` or `loop` body, or
//! declared by a `script`, by `<owner>/<key>`. In the engine's live projection, outlined body
//! steps stand in until elements (`<owner>[<index>]`) or iterations (`<owner>#<iteration>`)
//! exist.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Body, ClusterKind, EdgeKind, GraphCluster, GraphEdge, GraphNode, NodeStatus, RunGraph, RunId,
    ScriptOutline, Step, StepKey, StepKind, Workflow,
};

/// Build a definition's static outline: the graph a run of it starts from.
///
/// No task exists yet. Every step is a `planned` node keyed by its step path; `needs` become
/// edges; a `map` or `loop` is a cluster whose body steps are keyed under it
/// (`<step>/<body step>`) and owned by it. A `script` step that declares an outline is a cluster
/// of its declared children, keyed `<step>/<child key>`. The graph has an empty run id and
/// sequence number 0.
#[must_use]
pub fn outline(workflow: &Workflow) -> RunGraph {
    outline_block(&workflow.steps, None)
}

/// Outline the steps of one block whose steps are keyed under `prefix`: the graph a block task
/// at `prefix` starts from, projected as [`outline`] projects a definition's top-level steps.
///
/// The engine uses it to keep the unstarted parts of a live run visible: a block's plan
/// document (as plan edits left it) and the bodies of `map` and `loop` steps that have not
/// created their elements yet.
#[must_use]
pub fn outline_block(steps: &[Step], prefix: Option<&StepKey>) -> RunGraph {
    let mut outline = Outline::default();
    outline.block(steps, prefix, None);
    RunGraph {
        run_id: RunId::from(""),
        seq: 0,
        nodes: outline.nodes,
        edges: outline.edges.into_iter().collect(),
        clusters: outline.clusters.into_values().collect(),
    }
}

fn prefixed(prefix: Option<&StepKey>, key: &str) -> StepKey {
    prefix.map_or_else(
        || StepKey::from(key),
        |prefix| StepKey::from(format!("{prefix}/{key}")),
    )
}

const fn planned(
    step_key: StepKey,
    label: String,
    kind: String,
    cluster: Option<StepKey>,
) -> GraphNode {
    GraphNode {
        step_key,
        label,
        kind,
        status: NodeStatus::Planned,
        task: None,
        cluster,
        restarts: 0,
        attempt: 0,
        abort_requested: false,
    }
}

#[derive(Default)]
struct Outline {
    nodes: Vec<GraphNode>,
    index: BTreeMap<StepKey, usize>,
    edges: BTreeSet<GraphEdge>,
    clusters: BTreeMap<StepKey, GraphCluster>,
}

impl Outline {
    /// Add a node, replacing an earlier one with the same key in place.
    fn push(&mut self, node: GraphNode) {
        if let Some(position) = self.index.get(&node.step_key) {
            self.nodes[*position] = node;
        } else {
            self.index.insert(node.step_key.clone(), self.nodes.len());
            self.nodes.push(node);
        }
    }

    fn edge(&mut self, from: StepKey, to: StepKey, kind: EdgeKind) {
        self.edges.insert(GraphEdge { from, to, kind });
    }

    fn block(&mut self, steps: &[Step], prefix: Option<&StepKey>, cluster: Option<&StepKey>) {
        for step in steps {
            let key = prefixed(prefix, &step.key);
            self.step(step, key.clone(), cluster);
            for need in &step.needs {
                self.edge(prefixed(prefix, need), key.clone(), EdgeKind::Needs);
            }
        }
    }

    fn step(&mut self, step: &Step, key: StepKey, cluster: Option<&StepKey>) {
        let kind = match &step.kind {
            StepKind::Plugin(plugin) => plugin.task_kind(),
            other => other.name().to_owned(),
        };
        self.push(planned(
            key.clone(),
            step.key.clone(),
            kind,
            cluster.cloned(),
        ));
        if let Some(cluster) = cluster {
            self.edge(cluster.clone(), key.clone(), EdgeKind::Owns);
        }
        let (body, cluster_kind) = match &step.kind {
            StepKind::Map(map) => (&map.body, ClusterKind::Map),
            StepKind::Loop(looped) => (&looped.body, ClusterKind::Loop),
            StepKind::Script(script) => {
                if let Some(declared) = &script.outline {
                    self.script(declared, key);
                }
                return;
            }
            _ => return,
        };
        let before = self.nodes.len();
        match body {
            Body::Step(inner) => {
                let inner_key = prefixed(Some(&key), &inner.key);
                self.step(inner, inner_key, Some(&key));
            }
            Body::Block(block) => self.block(&block.steps, Some(&key), Some(&key)),
        }
        let members: Vec<StepKey> = self.nodes[before..]
            .iter()
            .filter(|node| node.cluster.as_ref() == Some(&key))
            .map(|node| node.step_key.clone())
            .collect();
        self.cluster(key, cluster_kind, members);
    }

    /// A script's declared children as a cluster under its node, keyed as the script keys them.
    fn script(&mut self, declared: &ScriptOutline, key: StepKey) {
        let mut members = Vec::with_capacity(declared.steps.len());
        for step in &declared.steps {
            let child = prefixed(Some(&key), &step.key);
            let label = step.label.clone().unwrap_or_else(|| step.key.clone());
            self.push(planned(
                child.clone(),
                label,
                step.kind.clone(),
                Some(key.clone()),
            ));
            self.edge(key.clone(), child.clone(), EdgeKind::Owns);
            for need in &step.needs {
                self.edge(prefixed(Some(&key), need), child.clone(), EdgeKind::Needs);
            }
            members.push(child);
        }
        self.cluster(key, ClusterKind::Script, members);
    }

    fn cluster(&mut self, key: StepKey, kind: ClusterKind, members: Vec<StepKey>) {
        let count = members.len() as u64;
        self.clusters.insert(
            key.clone(),
            GraphCluster {
                key,
                kind,
                members,
                summary: BTreeMap::from([(NodeStatus::Planned.as_str().to_owned(), count)]),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::{Block, Expr, JoinPolicy, MapStep, OutlineStep, PluginStep, ScriptStep, SleepStep};

    use super::*;

    fn sleep(key: &str) -> Step {
        Step::new(key.into(), StepKind::Sleep(SleepStep::default()))
    }

    fn edge(from: &str, to: &str, kind: EdgeKind) -> GraphEdge {
        GraphEdge {
            from: StepKey::from(from),
            to: StepKey::from(to),
            kind,
        }
    }

    #[test]
    fn outlines_steps_needs_and_map_clusters() {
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
        assert_eq!(graph.clusters[0].kind, ClusterKind::Map);
        assert_eq!(graph.clusters[0].members.len(), 2);
        assert_eq!(graph.clusters[0].summary["planned"], 2);
        let needs = graph
            .edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Needs)
            .count();
        assert_eq!(needs, 2);
        assert!(graph.edges.contains(&edge("fan", "fan/a", EdgeKind::Owns)));
        assert!(graph.edges.contains(&edge("fan", "fan/b", EdgeKind::Owns)));
        assert!(
            graph
                .edges
                .contains(&edge("fan/a", "fan/b", EdgeKind::Needs))
        );
    }

    #[test]
    fn a_plugin_step_is_outlined_with_its_task_kind() {
        let workflow = Workflow::new(
            "plugin",
            vec![Step::new(
                "exec".into(),
                StepKind::Plugin(PluginStep {
                    plugin: "shell".into(),
                    op: "exec".into(),
                    version: 1,
                    config: serde_json::Value::Null,
                }),
            )],
        );
        let graph = outline(&workflow);
        assert_eq!(graph.nodes[0].kind, "shell.exec");
    }

    #[test]
    fn a_script_outline_becomes_a_script_cluster_of_its_declared_children() {
        let mut script = ScriptStep::new("js", "review.workflow.js");
        script.outline = Some(ScriptOutline {
            steps: vec![
                OutlineStep {
                    key: "inspect".into(),
                    kind: "agent".into(),
                    needs: Vec::new(),
                    label: Some("Inspect".into()),
                },
                OutlineStep {
                    key: "report".into(),
                    kind: "step".into(),
                    needs: vec!["inspect".into()],
                    label: None,
                },
            ],
        });
        let workflow = Workflow::new(
            "review",
            vec![Step::new("review".into(), StepKind::Script(script))],
        );
        let graph = outline(&workflow);
        let nodes: Vec<(&str, &str, &str)> = graph
            .nodes
            .iter()
            .map(|n| (n.step_key.as_str(), n.label.as_str(), n.kind.as_str()))
            .collect();
        assert_eq!(
            nodes,
            [
                ("review", "review", "script"),
                ("review/inspect", "Inspect", "agent"),
                ("review/report", "report", "step"),
            ]
        );
        assert_eq!(graph.clusters.len(), 1);
        assert_eq!(graph.clusters[0].kind, ClusterKind::Script);
        assert_eq!(graph.clusters[0].members.len(), 2);
        assert_eq!(graph.clusters[0].summary["planned"], 2);
        assert!(
            graph
                .edges
                .contains(&edge("review", "review/inspect", EdgeKind::Owns))
        );
        assert!(
            graph
                .edges
                .contains(&edge("review/inspect", "review/report", EdgeKind::Needs))
        );
    }
}
