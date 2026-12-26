//! Plugin-owned wording of delegation queue dispatch notifications.
//!
//! When the host dispatcher starts a queued delegation task, finds that one cannot start (its
//! dependency failed or was cancelled, or starting it failed), or defers one for a transient
//! reason (its worktree's filesystem is below the free-space floor, or the provider account cannot
//! be passed to a child right now), it asks the plugin that
//! enqueued the task to word a notification for the session that owns the queue. The plugin
//! decides whether to notify and words the message; the host drops it unless it is
//! [bounded](ComposeResponse::is_bounded), attributes it to that plugin, and delivers it to the
//! queue's session only, at most once per task attempt and event (a deferral at most once per
//! episode of the same cause).
//!
//! The contract (`dispatch-notifier/v1`, [`contract`]) is declared beside the child outcome
//! notifier, whose response it shares, in `bpdl/delegation-notifiers.bpdl`.

pub use crate::child_outcome::{ComposeResponse, Notification};

/// Interface identity, operation and endpoint of `dispatch-notifier/v1`.
pub use crate::child_outcome::bpdl::dispatch_notifier as contract;
/// The dispatch event to word for the session that owns the queue.
pub use crate::child_outcome::bpdl::dispatch_notifier::DispatchEvent;
pub use crate::child_outcome::bpdl::dispatch_notifier::DispatchRequest as ComposeRequest;

impl DispatchEvent {
    /// Stable name, used in idempotency keys and presentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Blocked => "blocked",
            Self::Deferred => "deferred",
        }
    }
}
