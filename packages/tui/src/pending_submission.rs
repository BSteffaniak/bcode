//! Pending composer submission state for TUI rendering.

/// Pending user message not yet confirmed by the session stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSubmission {
    id: bcode_session_models::SubmissionId,
    text: String,
    state: PendingSubmissionState,
    /// The Bcode agent shown at Enter, even if dispatch waits for another receipt.
    pub(super) model_agent: Option<crate::app::AgentSelection>,
    /// How it goes out if it had to wait here.
    placement: bcode_session_models::PromptPlacement,
    /// The user asked to have it queued behind the running turn, so that others may go before it.
    queued_by_choice: bool,
}

impl PendingSubmission {
    /// Create a pending submission in the sending state.
    #[must_use]
    pub fn new(text: String) -> Self {
        Self {
            id: bcode_session_models::SubmissionId(
                bcode_session_models::SessionId::new().to_string(),
            ),
            text,
            state: PendingSubmissionState::Sending,
            placement: bcode_session_models::PromptPlacement::FollowUp,
            queued_by_choice: false,
            model_agent: None,
        }
    }

    /// A submission held by the daemon under `id`, as reported after a restart. Whether the user
    /// queued it on purpose is not known, so nothing may go before it.
    #[must_use]
    pub const fn queued(id: bcode_session_models::SubmissionId, text: String) -> Self {
        Self {
            id,
            text,
            state: PendingSubmissionState::Queued {
                queue_position: None,
            },
            placement: bcode_session_models::PromptPlacement::FollowUp,
            queued_by_choice: false,
            model_agent: None,
        }
    }

    /// A message kept until the agent can take it.
    #[must_use]
    pub fn waiting(text: String) -> Self {
        Self {
            state: PendingSubmissionState::Waiting,
            ..Self::new(text)
        }
    }

    /// The same message, which certainly nobody received, to be sent under an identity of its own.
    #[must_use]
    pub fn anew(&self) -> Self {
        Self {
            placement: self.placement,
            model_agent: self.model_agent.clone(),
            queued_by_choice: self.queued_by_choice,
            ..Self::waiting(self.text.clone())
        }
    }

    /// This one goes out as `placement`, which the user chose.
    pub(super) fn place(&mut self, placement: bcode_session_models::PromptPlacement) {
        self.placement = placement;
        self.queued_by_choice = placement == bcode_session_models::PromptPlacement::FollowUp;
    }

    /// How this message goes out.
    #[must_use]
    pub const fn placement(&self) -> bcode_session_models::PromptPlacement {
        self.placement
    }

    /// Whether it is in the agent's queue only because the agent could not take it at once, so
    /// that a later message must not go before it.
    #[must_use]
    pub const fn keeps_its_place(&self) -> bool {
        matches!(self.state, PendingSubmissionState::Queued { .. }) && !self.queued_by_choice
    }

    /// Whether this message was not sent yet.
    #[must_use]
    pub const fn is_waiting(&self) -> bool {
        matches!(self.state, PendingSubmissionState::Waiting)
    }

    /// The waiting message goes out now.
    pub(super) const fn mark_sending(&mut self) {
        self.state = PendingSubmissionState::Sending;
    }

    /// Stable submission identity.
    #[must_use]
    pub const fn id(&self) -> &bcode_session_models::SubmissionId {
        &self.id
    }

    /// Mark the submission as queued.
    pub const fn mark_queued(&mut self, queue_position: Option<u32>) {
        self.state = PendingSubmissionState::Queued { queue_position };
    }

    /// Return pending text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return pending state.
    #[must_use]
    pub const fn state(&self) -> PendingSubmissionState {
        self.state
    }
}

/// Pending user message state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSubmissionState {
    /// Kept here until the agent has started and answered for the one before; nobody has it.
    Waiting,
    /// Client request is in flight.
    Sending,
    /// Native harness input the daemon holds until the running native turn ends.
    Queued {
        /// Server-reported queue position.
        queue_position: Option<u32>,
    },
}

/// Status label of a pending submission (`sending`, `Follow-up · queued #N`).
#[must_use]
pub fn pending_label(state: PendingSubmissionState) -> String {
    match state {
        PendingSubmissionState::Waiting => "sent when the agent is ready".to_owned(),
        PendingSubmissionState::Sending => "sending".to_owned(),
        PendingSubmissionState::Queued { queue_position } => queue_position.map_or_else(
            || "Follow-up · queued".to_owned(),
            |position| format!("Follow-up · queued #{position}"),
        ),
    }
}
