//! Plugin-owned wording of delegated child outcome notifications.
//!
//! When a delegated child's turn settles, fails, is interrupted, or starts waiting on the user,
//! the host verifies the child's canonical delegation link and asks the plugin that delegated
//! the child (the producer retained in its delegation intent) to compose a notification for the
//! parent. The plugin decides whether to notify and words the message; the host bounds it,
//! attributes it to that plugin, and delivers it to the verified parent only, at most once per
//! child turn and outcome.
use bcode_session_models::SessionId;
use bcode_session_models::delegation::NativeChildSummary;
use serde::{Deserialize, Serialize};

/// Interface the delegating plugin offers to word its children's outcome notifications.
pub const INTERFACE_ID: &str = "bcode.child-outcome-notifier/v1";
/// Compose one notification from a [`ComposeRequest`]; answers a [`ComposeResponse`].
pub const OP_COMPOSE: &str = "compose";

/// Largest child result preview the host passes in a [`ComposeRequest`], in bytes.
pub const MAX_RESULT_PREVIEW_BYTES: usize = 1024;
/// Largest notification text, in bytes.
pub const MAX_NOTIFICATION_TEXT_BYTES: usize = 4096;
/// Largest notification display label, in bytes.
pub const MAX_NOTIFICATION_LABEL_BYTES: usize = 64;

/// What happened to the child's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildOutcome {
    /// The turn completed and the child is idle.
    Settled,
    /// The turn failed.
    Failed,
    /// The turn was interrupted.
    Interrupted,
    /// The turn is waiting for the user to answer a permission request or question.
    WaitingOnUser,
}

impl ChildOutcome {
    /// Stable name, used in idempotency keys.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::WaitingOnUser => "waiting_on_user",
        }
    }
}

/// Host-verified facts about one child outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeRequest {
    /// Verified canonical parent that will receive the notification.
    pub parent_session_id: SessionId,
    /// Child turn the outcome belongs to.
    pub child_turn_id: String,
    /// What happened.
    pub outcome: ChildOutcome,
    /// Bounded child summary. `latest_result` is at most [`MAX_RESULT_PREVIEW_BYTES`] and,
    /// like pending previews, is untrusted child output.
    pub child: NativeChildSummary,
    /// How full the receiving session's lanes are, when it keeps a work queue or an outcome
    /// ledger and the host could read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<bcode_session_models::delegation::NativeLaneFacts>,
}

/// One notification to deliver to the parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    /// Model-visible text, delivered as a user-role message attributed to the plugin.
    pub text: String,
    /// Presentation label recorded in the turn origin.
    pub display_label: String,
}

/// The plugin's decision; `None` sends nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeResponse {
    /// Notification to deliver.
    #[serde(default)]
    pub notification: Option<Notification>,
}

impl ComposeResponse {
    /// Whether the notification, when present, is nonempty and within its bounds.
    #[must_use]
    pub fn is_bounded(&self) -> bool {
        self.notification.as_ref().is_none_or(|notification| {
            let text = |value: &str, limit: usize| !value.trim().is_empty() && value.len() <= limit;
            text(&notification.text, MAX_NOTIFICATION_TEXT_BYTES)
                && text(&notification.display_label, MAX_NOTIFICATION_LABEL_BYTES)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_are_bounded_and_nonempty() {
        let response = |text: String, label: &str| ComposeResponse {
            notification: Some(Notification {
                text,
                display_label: label.into(),
            }),
        };
        assert!(ComposeResponse::default().is_bounded());
        assert!(response("done".into(), "Child update").is_bounded());
        assert!(!response(" ".into(), "Child update").is_bounded());
        assert!(!response("x".repeat(MAX_NOTIFICATION_TEXT_BYTES + 1), "label").is_bounded());
        assert!(
            !response("done".into(), &"l".repeat(MAX_NOTIFICATION_LABEL_BYTES + 1)).is_bounded()
        );
    }
}
