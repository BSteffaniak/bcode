//! Plugin-owned wording of delegated child outcome notifications.
//!
//! When a delegated child's turn settles, fails, is interrupted, or starts waiting on the user,
//! the host verifies the child's canonical delegation link and asks the plugin that delegated
//! the child (the producer retained in its delegation intent) to compose a notification for the
//! parent. The plugin decides whether to notify and words the message; the host drops it
//! unless it is [bounded](ComposeResponse::is_bounded), attributes it to that plugin, and
//! delivers it to the verified parent only, at most once per child turn and outcome.
//!
//! The contract (`child-outcome-notifier/v1`, [`contract`]) is declared beside the dispatch
//! notifier in `bpdl/delegation-notifiers.bpdl`; the child summary and lane facts it carries
//! are the native delegation contract's.

/// The delegation notifier contracts generated from `bpdl/delegation-notifiers.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/delegation_notifiers.rs"));
}

/// Interface identity, operation and endpoint of `child-outcome-notifier/v1`.
pub use bpdl::child_outcome_notifier as contract;
/// The outcome to word: the verified parent, the child turn, the outcome, the child and the
/// parent's lane facts.
pub use bpdl::child_outcome_notifier::ChildOutcomeRequest as ComposeRequest;
pub use bpdl::child_outcome_notifier::{ChildOutcome, ComposeResponse, Notification};

/// Largest child result preview the host passes in a [`ComposeRequest`], in bytes.
pub const MAX_RESULT_PREVIEW_BYTES: usize = 1024;
/// Largest notification text, in bytes.
pub const MAX_NOTIFICATION_TEXT_BYTES: usize = 4096;
/// Largest notification display label, in bytes.
pub const MAX_NOTIFICATION_LABEL_BYTES: usize = 64;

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

impl ComposeResponse {
    /// Whether the notification, if any, is non-empty and within its bounds.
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
        assert!(ComposeResponse { notification: None }.is_bounded());
        assert!(response("done".into(), "Child update").is_bounded());
        assert!(!response(" ".into(), "Child update").is_bounded());
        assert!(!response("x".repeat(MAX_NOTIFICATION_TEXT_BYTES + 1), "label").is_bounded());
        assert!(
            !response("done".into(), &"l".repeat(MAX_NOTIFICATION_LABEL_BYTES + 1)).is_bounded()
        );
    }

    #[test]
    fn outcome_names_are_their_wire_names() {
        for outcome in [
            ChildOutcome::Settled,
            ChildOutcome::Failed,
            ChildOutcome::Interrupted,
            ChildOutcome::WaitingOnUser,
        ] {
            assert_eq!(
                serde_json::to_value(outcome).unwrap(),
                serde_json::json!(outcome.as_str())
            );
        }
    }
}
