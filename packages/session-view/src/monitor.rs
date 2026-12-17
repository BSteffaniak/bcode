//! Activity-first ordering for loaded sessions. Grouping never replaces the underlying facts.

use bcode_session_models::{SessionActivity, SessionActivityState as State, SessionSummary};
use std::cmp::Reverse;

/// Primary activity in display priority order. Idle makes no claim about completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActivityGroup {
    /// Inbox decision, permission or input needed.
    Attention,
    /// Executing operations.
    Running,
    /// Pending operations.
    Queued,
    /// Observed failure or interruption.
    Failed,
    /// Last turn completed, without implying assignment acceptance.
    Settled,
    /// Observed idle.
    Idle,
    /// Missing observation or no recognized activity.
    Unavailable,
}

impl ActivityGroup {
    /// Short group label, also usable as a filter.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Attention => "Attention",
            Self::Running => "Running",
            Self::Queued => "Queued",
            Self::Failed => "Failed / interrupted",
            Self::Settled => "Settled",
            Self::Idle => "Idle",
            Self::Unavailable => "Unavailable",
        }
    }

    /// Assign one group while retaining independent concurrent facts in the observation.
    #[must_use]
    pub fn classify(activity: Option<&SessionActivity>, waiting: bool) -> Self {
        if waiting {
            return Self::Attention;
        }
        let Some(activity) = activity else {
            return Self::Unavailable;
        };
        let counts = activity.evidence.as_ref();
        if activity.states.contains(&State::PermissionWait)
            || activity.states.contains(&State::InputWait)
            || counts.is_some_and(|e| e.permission_waits > 0 || e.input_waits > 0)
        {
            Self::Attention
        } else if activity.states.contains(&State::Running) || counts.is_some_and(|e| e.running > 0)
        {
            Self::Running
        } else if activity.states.contains(&State::Queued) || counts.is_some_and(|e| e.queued > 0) {
            Self::Queued
        } else if activity.states.contains(&State::Failed)
            || activity.states.contains(&State::Interrupted)
        {
            Self::Failed
        } else if activity.states.contains(&State::Settled) {
            Self::Settled
        } else if activity.states.contains(&State::Idle) {
            Self::Idle
        } else {
            Self::Unavailable
        }
    }
}

/// Prefer recently updated sessions, never the polling timestamp or delivery order.
#[must_use]
pub const fn activity_sort_key(
    summary: &SessionSummary,
) -> (Reverse<u64>, bcode_session_models::SessionId) {
    (Reverse(summary.updated_at_ms), summary.id)
}
