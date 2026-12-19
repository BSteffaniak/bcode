//! Renderer-neutral projections of a run: a graph keyed by step and a task tree.
//!
//! Both are derived from committed records at a known sequence number, so a renderer can show
//! exactly what the commit line holds and advance as new commits arrive.

use crate::{ClusterKind, GraphCluster, GraphEdge, NodeStatus, TaskOutcome, TaskState};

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

impl PartialOrd for GraphEdge {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Edges order by their endpoints, then their kind, so a graph lists them deterministically.
impl Ord for GraphEdge {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.from, &self.to, self.kind).cmp(&(&other.from, &other.to, other.kind))
    }
}

impl NodeStatus {
    /// Every status, in declaration order.
    pub const ALL: [Self; 12] = [
        Self::Planned,
        Self::Skipped,
        Self::Pending,
        Self::Running,
        Self::Waiting,
        Self::Sleeping,
        Self::Completing,
        Self::Completed,
        Self::Failed,
        Self::Aborted,
        Self::Orphaned,
        Self::Faulted,
    ];

    /// The status whose stable name is `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == name)
    }
}

impl GraphCluster {
    /// Member counts by status, in status order; the summary keys statuses by their names.
    pub fn counts(&self) -> impl Iterator<Item = (NodeStatus, u64)> + '_ {
        let mut counts: Vec<(NodeStatus, u64)> = self
            .summary
            .iter()
            .filter_map(|(name, count)| Some((NodeStatus::parse(name)?, *count)))
            .collect();
        counts.sort_by_key(|(status, _)| *status);
        counts.into_iter()
    }
}
