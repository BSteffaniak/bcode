//! What an execution starts from and what it records for its commit.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{JoinPolicy, TaskError, TaskId, TaskOutcome, Timestamp};
use serde_json::{Value, json};

use super::{CLAIM_MEMO, LogLine, SCOPE_FINGERPRINT};
use crate::script::ScriptLimits;
use crate::script::call::SpawnRequest;

/// A run document as the snapshot holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentView {
    pub revision: u64,
    pub kind: String,
    pub version: u32,
    pub value: Value,
}

/// The committed state an execution starts from.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub input: Value,
    pub params: Value,
    pub limits: ScriptLimits,
    pub now: Timestamp,
    pub memos: BTreeMap<String, Value>,
    /// Owned children and their outcomes once terminal.
    pub children: BTreeMap<TaskId, Option<TaskOutcome>>,
    pub documents: BTreeMap<String, DocumentView>,
    pub kinds: BTreeSet<String>,
}

/// Where a child handle points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// A child committed by an earlier execution.
    Task(TaskId),
    /// A child this execution creates: an index into [`Execution::spawned`].
    New(usize),
}

/// A child this execution creates.
#[derive(Debug, Clone)]
pub struct NewChild {
    pub key: String,
    pub fingerprint: String,
    pub request: SpawnRequest,
    /// A losing `wf.any` member, never created.
    pub skipped: bool,
}

/// A wait the execution ended on.
#[derive(Debug, Clone)]
pub struct PendingAwait {
    pub targets: Vec<Target>,
    pub policy: JoinPolicy,
}

/// A document write.
#[derive(Debug, Clone)]
pub struct DocumentSet {
    pub base: Option<DocumentView>,
    pub value: Value,
}

/// Everything an execution recorded, for the task to commit.
#[derive(Debug, Default)]
pub struct Execution {
    pub spawned: Vec<NewChild>,
    /// Claim memos for scopes this execution opened first.
    pub scope_claims: Vec<String>,
    pub memos: Vec<(String, Value)>,
    pub awaits: Vec<PendingAwait>,
    pub aborts: BTreeSet<TaskId>,
    pub documents: BTreeMap<String, DocumentSet>,
    pub logs: Vec<LogLine>,
    pub fatal: Option<TaskError>,
}

impl Execution {
    /// The claim memo name for `key`.
    pub fn claim_name(key: &str) -> String {
        format!("{CLAIM_MEMO}{key}")
    }

    /// The claim memo value for a created child.
    pub fn claim(task: Option<TaskId>, fingerprint: &str) -> Value {
        json!({ "task": task, "fingerprint": fingerprint })
    }

    /// The claim memo value for a scope.
    pub fn scope_claim() -> Value {
        json!({ "task": null, "fingerprint": SCOPE_FINGERPRINT })
    }
}
