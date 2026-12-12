//! Renderer-neutral projections of a run: a graph keyed by step and a task tree.
//!
//! Both are derived from committed records at a known sequence number, so a renderer can show
//! exactly what the commit line holds and advance as new commits arrive.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{RunId, StepKey, TaskId, TaskOutcome, TaskState};

/// A node's displayed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// In the plan; no task yet.
    Planned,
    /// The step's guard was false.
    Skipped,
    /// Waiting to be reserved.
    Pending,
    /// Running.
    Running,
    /// Parked on other tasks.
    Waiting,
    /// Parked on time or signals.
    Sleeping,
    /// Outcome held while owned work drains.
    Completing,
    /// Completed.
    Completed,
    /// Failed.
    Failed,
    /// Aborted.
    Aborted,
    /// Orphaned.
    Orphaned,
    /// Faulted.
    Faulted,
}

impl NodeStatus {
    /// The status shown for a task state.
    #[must_use]
    pub const fn from_state(state: &TaskState) -> Self {
        match state {
            TaskState::Pending { .. } => Self::Pending,
            TaskState::Running { .. } => Self::Running,
            TaskState::Waiting { .. } => Self::Waiting,
            TaskState::Sleeping { .. } => Self::Sleeping,
            TaskState::Completing { .. } => Self::Completing,
            TaskState::Terminal { outcome } => Self::from_outcome(outcome),
        }
    }

    /// The status shown for a terminal outcome.
    #[must_use]
    pub const fn from_outcome(outcome: &TaskOutcome) -> Self {
        match outcome {
            TaskOutcome::Completed { .. } => Self::Completed,
            TaskOutcome::Failed { .. } => Self::Failed,
            TaskOutcome::Aborted { .. } => Self::Aborted,
            TaskOutcome::Orphaned { .. } => Self::Orphaned,
            TaskOutcome::Faulted { .. } => Self::Faulted,
        }
    }

    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Skipped => "skipped",
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Sleeping => "sleeping",
            Self::Completing => "completing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Orphaned => "orphaned",
            Self::Faulted => "faulted",
        }
    }

    /// Whether the node has finished.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(
            self,
            Self::Skipped
                | Self::Completed
                | Self::Failed
                | Self::Aborted
                | Self::Orphaned
                | Self::Faulted
        )
    }
}

/// One node of a run graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    /// Stable identity across commits and runs of the same definition.
    pub step_key: StepKey,
    /// Short label, the step's local key.
    pub label: String,
    /// The step or task kind.
    pub kind: String,
    /// Displayed status.
    pub status: NodeStatus,
    /// The task executing the step, once created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    /// The cluster the node belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<StepKey>,
    /// Times a crash cut the task off without progress since.
    #[serde(default)]
    pub restarts: u32,
    /// Retries used.
    #[serde(default)]
    pub attempt: u32,
    /// An abort was requested.
    #[serde(default)]
    pub abort_requested: bool,
}

/// Why an edge exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// The target needs the source's output.
    Needs,
    /// The source task owns the target task.
    Owns,
}

/// A directed edge between two nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GraphEdge {
    /// The source node.
    pub from: StepKey,
    /// The target node.
    pub to: StepKey,
    /// Why the edge exists.
    pub kind: EdgeKind,
}

/// What produced a cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterKind {
    /// A `map` fan-out.
    Map,
    /// A `loop`'s iterations.
    Loop,
    /// The children a script created or declares.
    Script,
}

impl ClusterKind {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Loop => "loop",
            Self::Script => "script",
        }
    }
}

/// A foldable group of nodes produced by a `map`, `loop` or `script`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphCluster {
    /// The producing step's node.
    pub key: StepKey,
    /// What produced it.
    pub kind: ClusterKind,
    /// Member nodes in creation order.
    pub members: Vec<StepKey>,
    /// Member count per status, for a folded summary.
    pub summary: BTreeMap<NodeStatus, u64>,
}

/// A run graph at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunGraph {
    /// The run.
    pub run_id: RunId,
    /// The commit the graph reflects.
    pub seq: u64,
    /// Nodes in a stable order: planned order, then creation order.
    pub nodes: Vec<GraphNode>,
    /// Edges.
    pub edges: Vec<GraphEdge>,
    /// Clusters.
    pub clusters: Vec<GraphCluster>,
}

/// One task in a task tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTreeNode {
    /// The task.
    pub task: TaskId,
    /// Its kind.
    pub kind: String,
    /// Its step, if it executes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_key: Option<StepKey>,
    /// Displayed status.
    pub status: NodeStatus,
    /// An abort was requested.
    #[serde(default)]
    pub abort_requested: bool,
    /// Owned tasks in creation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

/// A run's ownership tree at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTree {
    /// The run.
    pub run_id: RunId,
    /// The commit the tree reflects.
    pub seq: u64,
    /// The root task, once admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<TaskTreeNode>,
}
