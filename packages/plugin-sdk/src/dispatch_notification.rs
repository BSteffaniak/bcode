//! Plugin-owned wording of delegation queue dispatch notifications.
//!
//! When the host dispatcher starts a queued delegation task, finds that one cannot start (its
//! dependency failed or was cancelled, or starting it failed), or defers one for a transient
//! reason (its worktree's filesystem is below the free-space floor), it asks the plugin that
//! enqueued the task to word a notification for the session that owns the queue. The plugin
//! decides whether to notify and words the message; the host bounds it, attributes it to that
//! plugin, and delivers it to the queue's session only, at most once per task attempt and event
//! (a deferral at most once per low-space episode).
use bcode_session_models::SessionId;
use bcode_session_models::delegation_queue::NativeQueueTaskView;
use serde::{Deserialize, Serialize};

pub use crate::child_outcome::{ComposeResponse, Notification};

/// Interface the enqueuing plugin offers to word its queue's dispatch notifications.
pub const INTERFACE_ID: &str = "bcode.dispatch-notifier/v1";
/// Compose one notification from a [`ComposeRequest`]; answers a [`ComposeResponse`].
pub const OP_COMPOSE: &str = "compose";

/// What the dispatcher did with the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchEvent {
    /// The task started as its child session.
    Started,
    /// The task will not start until someone acts; the task's `reason` says why.
    Blocked,
    /// The task stays queued but cannot start for now, for a reason that can clear without
    /// changing the queue (the filesystem for its worktree is low on space); the task's
    /// `reason` says why. Dispatch waits and retries at its next trigger.
    Deferred,
}

impl DispatchEvent {
    /// Stable name, used in idempotency keys.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Blocked => "blocked",
            Self::Deferred => "deferred",
        }
    }
}

/// Host-verified facts about one dispatch event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeRequest {
    /// Session that owns the queue and receives the notification.
    pub session_id: SessionId,
    /// What happened.
    pub event: DispatchEvent,
    /// The task after the event.
    pub task: NativeQueueTaskView,
    /// Tasks still queued.
    pub queued: u32,
    /// The queue's target concurrency.
    pub target_concurrency: u32,
    /// How full the receiving session's lanes are, when it keeps a work queue or an outcome
    /// ledger and the host could read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<bcode_session_models::delegation::NativeLaneFacts>,
}
