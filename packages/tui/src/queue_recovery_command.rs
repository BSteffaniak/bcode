//! Typed controls for a queued message that needs an explicit decision.
//!
//! The daemon reports at most one blocker for the queue head ([`bcode_session_view_models::
//! SubmissionQueueRecoveryView`]); these are the decisions a user can make about it. They are
//! reachable as the `/queue <action>` builtin slash command and as command-palette entries,
//! which both resolve to the same [`QueueRecoveryCommand`].

/// One decision about the blocked queue head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueRecoveryCommand {
    /// Review the settings a resumed message would run with.
    Resume,
    /// Confirm the reviewed settings and resume the message.
    Confirm,
    /// Close the settings review without resuming.
    Dismiss,
    /// Cancel the blocked message so later messages can run.
    Cancel,
    /// End the interrupted turn without replaying its tools.
    EndInterrupted,
}

impl QueueRecoveryCommand {
    /// Every decision, in presentation order.
    pub const ALL: [Self; 5] = [
        Self::Resume,
        Self::Confirm,
        Self::Dismiss,
        Self::Cancel,
        Self::EndInterrupted,
    ];

    /// The `/queue` argument naming this decision.
    #[must_use]
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Confirm => "confirm",
            Self::Dismiss => "dismiss",
            Self::Cancel => "cancel",
            Self::EndInterrupted => "end-interrupted",
        }
    }

    /// The command-palette route naming this decision.
    #[must_use]
    pub const fn route(self) -> &'static str {
        match self {
            Self::Resume => "queue.resume",
            Self::Confirm => "queue.confirm",
            Self::Dismiss => "queue.dismiss",
            Self::Cancel => "queue.cancel",
            Self::EndInterrupted => "queue.end_interrupted",
        }
    }

    /// The decision named by the arguments of a `/queue` command.
    #[must_use]
    pub fn from_arguments(arguments: &str) -> Option<Self> {
        let argument = arguments.trim();
        Self::ALL
            .into_iter()
            .find(|command| command.argument() == argument)
    }

    /// The decision named by a command-palette route.
    #[must_use]
    pub fn from_route(route: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.route() == route)
    }

    /// Usage text listing every decision.
    #[must_use]
    pub fn usage() -> String {
        let arguments = Self::ALL.map(Self::argument).join("|");
        format!("usage: /queue {arguments}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_decision_round_trips_through_its_argument_and_route() {
        for command in QueueRecoveryCommand::ALL {
            assert_eq!(
                QueueRecoveryCommand::from_arguments(command.argument()),
                Some(command)
            );
            assert_eq!(
                QueueRecoveryCommand::from_route(command.route()),
                Some(command)
            );
        }
        assert_eq!(
            QueueRecoveryCommand::from_arguments(" cancel "),
            Some(QueueRecoveryCommand::Cancel)
        );
        assert_eq!(QueueRecoveryCommand::from_arguments(""), None);
        assert_eq!(
            QueueRecoveryCommand::from_arguments("cancel everything"),
            None
        );
    }
}
