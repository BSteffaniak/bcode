//! Starting an external agent behind the conversation that waits for it.
//!
//! The conversation opens at once and takes text. The start runs beside it, exactly once: nothing
//! here repeats it, and leaving the conversation does not undo it. When the agent has its session,
//! the terminal goes over to that session with everything that was written meanwhile.

use bcode_session_models::SessionId;
use std::future::Future;

/// The session that an external agent opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedAgent {
    /// Canonical session to open.
    pub session_id: SessionId,
    /// The exact session that was acknowledged, when a new one was created.
    pub target: Option<bcode_harness_models::HarnessSessionTarget>,
}

/// What was chosen for a conversation that has no session yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChosenAgent {
    /// Name of the agent, such as "Claude Code".
    pub label: String,
    /// Name of the chosen model.
    pub model: String,
}

/// One start that runs already.
#[derive(Debug)]
pub struct AgentStart {
    pub(crate) chosen: ChosenAgent,
    outcome: tokio::sync::oneshot::Receiver<Result<StartedAgent, String>>,
}

impl AgentStart {
    /// Begin `start` now. Its error is the reason that the user reads, free of secrets.
    ///
    /// The start goes on when this value is dropped, because the agent may have created its
    /// session already; that session then is among the sessions.
    #[must_use]
    pub fn begin(
        label: String,
        model: String,
        start: impl Future<Output = Result<StartedAgent, String>> + Send + 'static,
    ) -> Self {
        let (sender, outcome) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = sender.send(start.await);
        });
        Self {
            chosen: ChosenAgent { label, model },
            outcome,
        }
    }

    /// Wait until the agent has its session or the reason why it has none.
    pub(crate) async fn settled(self) -> Result<StartedAgent, String> {
        self.outcome.await.unwrap_or_else(|_| {
            Err("it is not known whether it started. Look in Sessions before choosing again".into())
        })
    }
}

/// What was written in a conversation while its agent started again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Written {
    /// Messages to send, oldest first.
    pub waiting: Vec<String>,
    /// Text of the composer.
    pub draft: String,
}

impl Written {
    /// All of it as one text, for a composer.
    #[must_use]
    pub fn into_text(self) -> String {
        let mut texts = self.waiting;
        texts.extend((!self.draft.trim().is_empty()).then_some(self.draft));
        texts.join("\n\n")
    }
}

/// An agent's session, and what was written while it started.
#[derive(Debug)]
pub struct OpenedAgent {
    /// What was chosen, to go on with if the session cannot be opened.
    pub chosen: ChosenAgent,
    /// The session to open.
    pub started: StartedAgent,
    /// The text was written in that session already, so that it includes the session's draft.
    pub in_its_session: bool,
    /// Text of the composer.
    pub draft: String,
    /// Messages to send, oldest first.
    pub waiting: Vec<String>,
}
