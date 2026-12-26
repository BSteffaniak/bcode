//! The per-run commit line and the records a commit carries.
//!
//! A run's commits form a strictly ordered sequence `(run_id, seq)`. Everything visible about a
//! run is committed first; projections are derived from these records in the same transaction.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{OutputRecord, OutputRef, SignalState, Step, TaskId, Timestamp};

impl SignalState {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Consumed => "consumed",
            Self::Expired => "expired",
        }
    }
}

impl OutputRecord {
    /// A lineage reference to this record.
    #[must_use]
    pub fn reference(&self) -> OutputRef {
        OutputRef {
            definition: self.definition.name.clone(),
            step_key: self.step_key.clone(),
            partition_key: self.partition_key.clone(),
            content_hash: self.content_hash.clone(),
        }
    }
}

/// The `bcode.plan` document of a block task: its current steps and which have started.
///
/// Plan edits change `steps` only for keys absent from `started` and `skipped`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanDocument {
    /// The block's steps, in plan order.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// The block's output expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_from: Option<crate::Expr>,
    /// Started steps and the tasks executing them.
    #[serde(default)]
    pub started: std::collections::BTreeMap<String, TaskId>,
    /// Steps skipped because their guard was false or a dependency was skipped.
    #[serde(default)]
    pub skipped: std::collections::BTreeSet<String>,
}

impl PlanDocument {
    /// The document kind.
    pub const KIND: &'static str = "bcode.plan";

    /// Whether the step with `key` has started or been skipped.
    #[must_use]
    pub fn is_settled_or_started(&self, key: &str) -> bool {
        self.started.contains_key(key) || self.skipped.contains(key)
    }
}

/// A trigger binding's durable cursor. Its identity is the binding, not the deployment.
///
/// The cursor is where the binding's trigger resumes after a restart. It advances in the same
/// transaction that admits the run for an event, so an event is never lost and never admitted
/// twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerCursor {
    /// The binding's identity, as [`BindingId`](crate::BindingId) renders it.
    pub binding: String,
    /// Trigger-owned cursor value.
    pub cursor: Value,
    /// When it last advanced.
    pub updated_at: Timestamp,
    /// Advances made so far. Each advance must carry the stored revision plus one.
    #[serde(default)]
    pub revision: u64,
    /// The latest event that advanced it, if any did. An advance without an event keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<String>,
}

impl crate::PlanOp {
    /// Add `step` to the plan.
    #[must_use]
    pub fn add_step(step: &Step) -> Self {
        Self::AddStep {
            step: step_json(step),
        }
    }

    /// Replace the plan's step with `step`'s key by `step`.
    #[must_use]
    pub fn replace_step(step: &Step) -> Self {
        Self::ReplaceStep {
            step: step_json(step),
        }
    }
}

/// A step as a plan edit carries it: the canonical definition model's JSON.
fn step_json(step: &Step) -> Value {
    serde_json::to_value(step).unwrap_or(Value::Null)
}
