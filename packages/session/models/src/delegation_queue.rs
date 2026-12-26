//! Delegation work queue contracts.
//!
//! A coordinator session may enqueue delegation tasks instead of delegating each one directly.
//! The queue is durable state of that (parent) session: every change appends one canonical
//! `delegation_queue_changed` event holding the whole bounded queue, so the current queue is the
//! latest such event and is read without replaying history. The event that enqueues tasks also
//! carries their delegation requests; later snapshots refer to that event by sequence instead of
//! repeating the requests.
//!
//! The host dispatcher starts queued tasks through the same admission, limits, worktree creation
//! and spawn path as a direct delegation. Each task's identity is the child session it starts.
//! The event uses the [`crate::DELEGATION_QUEUE`] storage feature.

use serde::{Deserialize, Serialize};

use crate::SessionId;
use crate::delegation::{
    MAX_DELEGATION_DETAIL_BYTES, NativeDelegateRequest, NativeDelegationLimits, identity,
};

/// Current [`DelegationQueue`] version.
pub const DELEGATION_QUEUE_VERSION: u32 = 1;
/// Most tasks one enqueue request may add.
pub const MAX_ENQUEUE_BATCH: usize = 32;
/// Most queued or blocked tasks a queue holds.
pub const MAX_QUEUE_OPEN_TASKS: usize = 64;
/// Most tasks a queue retains, including started and cancelled ones; the oldest finished tasks
/// that no open task depends on are dropped first.
pub const MAX_QUEUE_RETAINED_TASKS: usize = 128;
/// Most dependencies of one task.
pub const MAX_QUEUE_DEPENDENCIES: usize = 16;
/// Most ledger item references of one task.
pub const MAX_QUEUE_LEDGER_REFS: usize = 8;
/// Largest absolute task priority.
pub const MAX_QUEUE_PRIORITY: i32 = 1000;
/// Largest total prompt text of one enqueue request, in bytes.
pub const MAX_ENQUEUE_PROMPT_BYTES: usize = 1024 * 1024;
/// Largest stored reason a task is blocked, in bytes.
pub const MAX_QUEUE_REASON_BYTES: usize = MAX_DELEGATION_DETAIL_BYTES;
/// Default target concurrency when the plugin supplies none.
pub const DEFAULT_QUEUE_CONCURRENCY: u32 = 4;

/// Where a queued task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationTaskState {
    /// Waiting for a free lane and its dependencies.
    Queued,
    /// Will not start until someone acts: a dependency failed or was cancelled, or starting it
    /// failed (for example the parent's execution context was unavailable).
    Blocked,
    /// Started as its child session.
    Started,
    /// Cancelled before it started.
    Cancelled,
}

impl DelegationTaskState {
    /// Stable name, used in idempotency keys and presentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Blocked => "blocked",
            Self::Started => "started",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether the task may still start (queued or blocked).
    #[must_use]
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Blocked)
    }
}

/// One task of a [`DelegationQueue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationQueueTask {
    /// Task identity: the child session the task starts.
    pub task_id: SessionId,
    /// Optional coordinator-chosen key, unique within the queue, named by `depends_on`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Child title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Higher starts first; equal priorities start in enqueue order.
    #[serde(default)]
    pub priority: i32,
    /// Enqueue order.
    pub order: u64,
    /// Keys of tasks whose children must settle first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Opaque references to outcome ledger items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_refs: Vec<String>,
    /// Plugin whose tool invocation enqueued the task; it words the task's notifications and is
    /// recorded as the child's delegating plugin.
    pub producer_plugin_id: String,
    /// Current state.
    pub state: DelegationTaskState,
    /// Host-authored reason a task is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Times the task returned to the queue after being blocked.
    #[serde(default)]
    pub attempt: u32,
    /// Canonical sequence of the event that carries the task's request; absent while it is the
    /// event holding this snapshot. Started and cancelled tasks drop it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sequence: Option<u64>,
}

/// A session's delegation queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationQueue {
    /// Queue schema; see [`DELEGATION_QUEUE_VERSION`].
    pub version: u32,
    /// Most children of the session the dispatcher keeps running.
    pub target_concurrency: u32,
    /// Whether dispatch is paused.
    #[serde(default)]
    pub paused: bool,
    /// Next enqueue order.
    pub next_order: u64,
    /// Retained tasks.
    #[serde(default)]
    pub tasks: Vec<DelegationQueueTask>,
}

impl DelegationQueue {
    /// An empty queue with `target_concurrency`.
    #[must_use]
    pub const fn new(target_concurrency: u32) -> Self {
        Self {
            version: DELEGATION_QUEUE_VERSION,
            target_concurrency,
            paused: false,
            next_order: 0,
            tasks: Vec::new(),
        }
    }

    /// Validate the queue's shape and bounds.
    ///
    /// # Errors
    ///
    /// * Unknown versions, a zero target, too many tasks, or duplicate task identities or keys.
    /// * Invalid task identities, keys, priorities, titles, dependencies, references or reasons.
    ///
    /// # Panics
    ///
    /// As [`validate_task_fields`].
    pub fn validate(&self) -> Result<(), String> {
        if self.version != DELEGATION_QUEUE_VERSION {
            return Err("unsupported delegation queue version".into());
        }
        if self.target_concurrency == 0 {
            return Err("target concurrency must be positive".into());
        }
        if self.tasks.len() > MAX_QUEUE_RETAINED_TASKS
            || self
                .tasks
                .iter()
                .filter(|task| task.state.is_open())
                .count()
                > MAX_QUEUE_OPEN_TASKS
        {
            return Err("the queue holds too many tasks".into());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut keys = std::collections::BTreeSet::new();
        for task in &self.tasks {
            if !ids.insert(task.task_id) {
                return Err("duplicate queued task".into());
            }
            if let Some(key) = &task.key
                && !keys.insert(key.as_str())
            {
                return Err("duplicate task key".into());
            }
            validate_task_fields(
                task.key.as_deref(),
                task.priority,
                &task.depends_on,
                &task.ledger_refs,
            )?;
            identity(&task.producer_plugin_id, "producer_plugin_id")?;
            if let Some(title) = &task.title {
                identity(title, "title")?;
            }
            if task
                .reason
                .as_ref()
                .is_some_and(|reason| reason.len() > MAX_QUEUE_REASON_BYTES)
            {
                return Err("task reason exceeds its bound".into());
            }
        }
        Ok(())
    }
}

/// Validate the coordinator-supplied fields of one task.
///
/// # Errors
///
/// * Invalid keys, out-of-range priorities, too many or invalid dependencies or references.
///
/// # Panics
///
/// A priority of `i32::MIN` panics when overflow checks are enabled; without them it is
/// accepted despite being out of range.
pub fn validate_task_fields(
    key: Option<&str>,
    priority: i32,
    depends_on: &[String],
    ledger_refs: &[String],
) -> Result<(), String> {
    if let Some(key) = key {
        identity(key, "key")?;
    }
    if priority.abs() > MAX_QUEUE_PRIORITY {
        return Err(format!(
            "priority must be between -{MAX_QUEUE_PRIORITY} and {MAX_QUEUE_PRIORITY}"
        ));
    }
    if depends_on.len() > MAX_QUEUE_DEPENDENCIES {
        return Err(format!(
            "a task may depend on at most {MAX_QUEUE_DEPENDENCIES} tasks"
        ));
    }
    for dependency in depends_on {
        identity(dependency, "depends_on key")?;
    }
    if ledger_refs.len() > MAX_QUEUE_LEDGER_REFS {
        return Err(format!(
            "a task may reference at most {MAX_QUEUE_LEDGER_REFS} ledger items"
        ));
    }
    for reference in ledger_refs {
        identity(reference, "ledger reference")?;
    }
    Ok(())
}

/// The delegation request of one task, carried by the event that enqueued it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationQueuedRequest {
    /// Task identity.
    pub task_id: SessionId,
    /// The `harness.delegate` request the dispatcher starts.
    pub request: NativeDelegateRequest,
}

/// One task to enqueue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEnqueueTask {
    /// The delegation to start; its `child_id` is the task identity. `cancel_with_turn` is not
    /// accepted: queued work outlives the turn that enqueued it.
    pub request: NativeDelegateRequest,
    /// Optional key, unique within the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Higher starts first.
    #[serde(default)]
    pub priority: i32,
    /// Keys of tasks (already queued or earlier in this request) whose children must settle
    /// first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Opaque references to outcome ledger items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_refs: Vec<String>,
}

/// Enqueue tasks in the calling session's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEnqueueRequest {
    /// Tasks, at most [`MAX_ENQUEUE_BATCH`].
    pub tasks: Vec<NativeEnqueueTask>,
    /// Target concurrency of a queue this request creates.
    #[serde(default = "default_concurrency")]
    pub default_concurrency: u32,
}

const fn default_concurrency() -> u32 {
    DEFAULT_QUEUE_CONCURRENCY
}

impl NativeEnqueueRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Empty or oversized batches, oversized total prompt text, a zero default concurrency.
    /// * Invalid requests or task fields, `cancel_with_turn`, duplicate identities or keys.
    ///
    /// # Panics
    ///
    /// As [`validate_task_fields`].
    pub fn validate(&self) -> Result<(), String> {
        if self.tasks.is_empty() || self.tasks.len() > MAX_ENQUEUE_BATCH {
            return Err(format!("enqueue between 1 and {MAX_ENQUEUE_BATCH} tasks"));
        }
        if self.default_concurrency == 0 {
            return Err("default concurrency must be positive".into());
        }
        let total: usize = self
            .tasks
            .iter()
            .map(|task| task.request.prompt.len())
            .sum();
        if total > MAX_ENQUEUE_PROMPT_BYTES {
            return Err(format!(
                "the prompts of one enqueue request may total at most {MAX_ENQUEUE_PROMPT_BYTES} bytes"
            ));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut keys = std::collections::BTreeSet::new();
        for (index, task) in self.tasks.iter().enumerate() {
            let at = |reason: String| format!("tasks[{index}]: {reason}");
            task.request.validate().map_err(at)?;
            if task.request.cancel_with_turn {
                return Err(at(
                    "queued tasks cannot use cancel_with_turn: they outlive the enqueuing turn"
                        .into(),
                ));
            }
            validate_task_fields(
                task.key.as_deref(),
                task.priority,
                &task.depends_on,
                &task.ledger_refs,
            )
            .map_err(at)?;
            if !ids.insert(task.request.child_id) {
                return Err(at("duplicate task in one enqueue request".into()));
            }
            if let Some(key) = &task.key
                && !keys.insert(key.as_str())
            {
                return Err(at(format!(
                    "duplicate task key {key} in one enqueue request"
                )));
            }
        }
        Ok(())
    }
}

/// Read the calling session's queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeQueueRequest {
    /// Limits the plugin enforces, for the reported headroom.
    #[serde(default)]
    pub limits: NativeDelegationLimits,
}

/// What to do with the named tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeDequeueAction {
    /// Cancel queued or blocked tasks.
    Cancel,
    /// Set the priority of queued or blocked tasks; a blocked task returns to the queue.
    Reprioritize,
}

/// Cancel or reprioritize tasks of the calling session's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeDequeueRequest {
    /// Task identities or keys, at most [`MAX_ENQUEUE_BATCH`].
    pub tasks: Vec<String>,
    /// What to do.
    pub action: NativeDequeueAction,
    /// New priority; required to reprioritize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
}

impl NativeDequeueRequest {
    /// Validate the request's shape.
    ///
    /// # Errors
    ///
    /// * Empty or oversized batches, invalid references.
    /// * A reprioritization without a priority or with an out-of-range one, or a cancellation
    ///   with one.
    ///
    /// # Panics
    ///
    /// As [`validate_task_fields`].
    pub fn validate(&self) -> Result<(), String> {
        if self.tasks.is_empty() || self.tasks.len() > MAX_ENQUEUE_BATCH {
            return Err(format!("name between 1 and {MAX_ENQUEUE_BATCH} tasks"));
        }
        for task in &self.tasks {
            identity(task, "task")?;
        }
        match (self.action, self.priority) {
            (NativeDequeueAction::Reprioritize, Some(priority)) => {
                validate_task_fields(None, priority, &[], &[])
            }
            (NativeDequeueAction::Reprioritize, None) => {
                Err("reprioritize requires a priority".into())
            }
            (NativeDequeueAction::Cancel, Some(_)) => Err("cancel takes no priority".into()),
            (NativeDequeueAction::Cancel, None) => Ok(()),
        }
    }
}

/// Set the calling session's target concurrency, or pause or resume dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeDispatchRequest {
    /// New target, between one and `limits.max_active_children`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_concurrency: Option<u32>,
    /// Pause (`true`) or resume (`false`) dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// Limits the plugin enforces; the target is bounded by `max_active_children`.
    #[serde(default)]
    pub limits: NativeDelegationLimits,
    /// Target concurrency of a queue this request creates.
    #[serde(default = "default_concurrency")]
    pub default_concurrency: u32,
}

/// One task as the queue tools present it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeQueueTaskView {
    /// Task identity; the child session it starts.
    pub task_id: SessionId,
    /// Coordinator-chosen key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Child title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Priority.
    pub priority: i32,
    /// State.
    pub state: DelegationTaskState,
    /// The child session, once started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<SessionId>,
    /// Dependencies by key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Ledger item references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_refs: Vec<String>,
    /// Why the task is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<&DelegationQueueTask> for NativeQueueTaskView {
    fn from(task: &DelegationQueueTask) -> Self {
        Self {
            task_id: task.task_id,
            key: task.key.clone(),
            title: task.title.clone(),
            priority: task.priority,
            state: task.state,
            child_session_id: (task.state == DelegationTaskState::Started).then_some(task.task_id),
            depends_on: task.depends_on.clone(),
            ledger_refs: task.ledger_refs.clone(),
            reason: task.reason.clone(),
        }
    }
}

/// A task a dequeue request left unchanged, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDequeueSkipped {
    /// The reference as given.
    pub task: String,
    /// Why it was left unchanged.
    pub reason: String,
}

/// The calling session's queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeQueueResponse {
    /// Most children the dispatcher keeps running.
    pub target_concurrency: u32,
    /// Whether dispatch is paused.
    pub paused: bool,
    /// Active direct children (running, queued or waiting), counted up to the limit.
    pub active_children: u32,
    /// Retained tasks in dispatch order: open tasks first (by priority, then enqueue order),
    /// then finished tasks, most recent first.
    pub tasks: Vec<NativeQueueTaskView>,
    /// Tasks this request added (enqueue) or left unchanged as already queued.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enqueued: Vec<SessionId>,
    /// Tasks a dequeue request left unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<NativeDequeueSkipped>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::SessionDelegationPermissions;

    fn request(prompt: &str) -> NativeDelegateRequest {
        NativeDelegateRequest {
            child_id: SessionId::new(),
            title: None,
            prompt: prompt.into(),
            agent: None,
            model: None,
            working_directory: None,
            worktree: false,
            create_worktree: None,
            permissions: SessionDelegationPermissions::Inherit,
            cancel_with_turn: false,
            notify_parent: true,
            limits: NativeDelegationLimits::default(),
        }
    }

    fn task(prompt: &str) -> NativeEnqueueTask {
        NativeEnqueueTask {
            request: request(prompt),
            key: None,
            priority: 0,
            depends_on: Vec::new(),
            ledger_refs: Vec::new(),
        }
    }

    #[test]
    fn enqueue_requests_are_bounded() {
        let valid = NativeEnqueueRequest {
            tasks: vec![task("a"), task("b")],
            default_concurrency: 2,
        };
        assert!(valid.validate().is_ok());
        let mut cancel = valid.clone();
        cancel.tasks[0].request.cancel_with_turn = true;
        assert!(cancel.validate().is_err());
        let mut duplicate_key = valid.clone();
        duplicate_key.tasks[0].key = Some("k".into());
        duplicate_key.tasks[1].key = Some("k".into());
        assert!(duplicate_key.validate().is_err());
        let mut priority = valid.clone();
        priority.tasks[0].priority = MAX_QUEUE_PRIORITY + 1;
        assert!(priority.validate().is_err());
        let mut refs = valid;
        refs.tasks[0].ledger_refs = vec!["r".into(); MAX_QUEUE_LEDGER_REFS + 1];
        assert!(refs.validate().is_err());
        let many = NativeEnqueueRequest {
            tasks: (0..=MAX_ENQUEUE_BATCH).map(|_| task("t")).collect(),
            default_concurrency: 1,
        };
        assert!(many.validate().is_err());
        let large = NativeEnqueueRequest {
            tasks: (0..8).map(|_| task(&"p".repeat(200 * 1024))).collect(),
            default_concurrency: 1,
        };
        assert!(large.validate().is_err());
    }

    #[test]
    fn dequeue_actions_need_a_priority_only_to_reprioritize() {
        let request: NativeDequeueRequest = serde_json::from_value(
            serde_json::json!({"tasks":["a"], "action":"reprioritize", "priority": 5}),
        )
        .unwrap();
        assert_eq!(request.action, NativeDequeueAction::Reprioritize);
        assert_eq!(request.priority, Some(5));
        assert!(request.validate().is_ok());
        let cancel: NativeDequeueRequest =
            serde_json::from_value(serde_json::json!({"tasks":["a"], "action":"cancel"})).unwrap();
        assert_eq!(cancel.action, NativeDequeueAction::Cancel);
        assert!(cancel.validate().is_ok());
        let missing: NativeDequeueRequest =
            serde_json::from_value(serde_json::json!({"tasks":["a"], "action":"reprioritize"}))
                .unwrap();
        assert!(missing.validate().is_err());
    }

    #[test]
    fn queues_validate_their_bounds_and_round_trip() {
        let mut queue = DelegationQueue::new(2);
        queue.tasks.push(DelegationQueueTask {
            task_id: SessionId::new(),
            key: Some("a".into()),
            title: None,
            priority: 1,
            order: 0,
            depends_on: Vec::new(),
            ledger_refs: vec!["outcome-1".into()],
            producer_plugin_id: "bcode.harness".into(),
            state: DelegationTaskState::Queued,
            reason: None,
            attempt: 0,
            request_sequence: None,
        });
        assert!(queue.validate().is_ok());
        let value = serde_json::to_value(&queue).unwrap();
        assert!(value["tasks"][0].get("request_sequence").is_none());
        assert_eq!(
            serde_json::from_value::<DelegationQueue>(value).unwrap(),
            queue
        );
        let mut duplicate = queue.clone();
        duplicate.tasks.push(DelegationQueueTask {
            task_id: SessionId::new(),
            ..queue.tasks[0].clone()
        });
        assert!(duplicate.validate().is_err());
        let mut zero = queue;
        zero.target_concurrency = 0;
        assert!(zero.validate().is_err());
    }
}
