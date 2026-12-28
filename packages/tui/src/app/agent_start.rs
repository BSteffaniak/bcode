//! The conversation while its external agent is still starting: what is shown, and the messages
//! that wait for the agent.

use super::BmuxApp;

/// An external agent that was chosen for this conversation and has no session yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartingAgent {
    /// Name of the agent, such as "Claude Code".
    pub label: String,
    /// Name of the chosen model.
    pub model: String,
    /// The start did not succeed. Nothing is sent until another choice is made.
    pub failed: bool,
}

impl BmuxApp {
    /// Show that `label` starts with `model`.
    pub fn begin_agent_start(&mut self, label: String, model: String) {
        self.set_status(format!("{label} is starting. You can write already."));
        self.starting_agent = Some(StartingAgent {
            label,
            model,
            failed: false,
        });
    }

    /// The agent that starts, or could not start, here.
    #[must_use]
    pub const fn starting_agent(&self) -> Option<&StartingAgent> {
        self.starting_agent.as_ref()
    }

    /// Whether the agent of this conversation is starting right now.
    #[must_use]
    pub fn agent_is_starting(&self) -> bool {
        self.starting_agent
            .as_ref()
            .is_some_and(|agent| !agent.failed)
    }

    /// Whether only an external agent may answer here, so that nothing goes to Bcode's own agent.
    #[must_use]
    pub const fn external_agent_only(&self) -> bool {
        self.managed_execution_session().is_some() || self.starting_agent.is_some()
    }

    /// Another choice was made for this conversation.
    pub fn clear_agent_start(&mut self) {
        self.starting_agent = None;
    }

    /// The conversation is left while its agent starts. If the user comes back to it because the
    /// other one did not open, it asks for a model again instead of waiting.
    pub const fn leave_agent_start(&mut self) {
        if let Some(agent) = &mut self.starting_agent {
            agent.failed = true;
        }
    }

    /// The start failed because of `reason`. Everything written stays in the composer.
    pub fn fail_agent_start(&mut self, reason: &str) {
        let Some(agent) = &mut self.starting_agent else {
            return;
        };
        agent.failed = true;
        let end = if reason.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        let message = format!(
            "{} did not start: {reason}{end} Your text is kept. Choose a model with /model.",
            agent.label
        );
        self.return_waiting_to_composer(None);
        self.set_status(message.clone());
        self.push_ephemeral_system_plain(message);
    }

    /// Keep `text` until the agent can take it, behind everything that waits already.
    pub fn hold_message(&mut self, text: String) {
        self.pending_submissions.hold(text);
    }

    /// Whether a message waits for the agent.
    #[must_use]
    pub fn has_waiting_messages(&self) -> bool {
        self.pending_submissions.waiting().next().is_some()
    }

    /// Take every waiting message, oldest first.
    pub fn take_waiting_messages(&mut self) -> Vec<String> {
        self.pending_submissions.take_waiting()
    }

    /// Let the oldest waiting message go out, unless one is on its way. Returns whether one is
    /// staged now.
    pub fn stage_waiting_message(&mut self) -> bool {
        self.pending_submissions.stage_waiting()
    }

    /// Take the newest waiting message back, into the composer when `edit`.
    pub fn withdraw_waiting_message(&mut self, edit: bool) -> bool {
        let Some(text) = self.pending_submissions.take_newest_waiting() else {
            return false;
        };
        if edit {
            self.return_to_composer(&text);
        }
        self.set_status(if edit {
            "Taken back; edit it and send again".to_owned()
        } else {
            "Taken back; it will not be sent".to_owned()
        });
        true
    }

    /// Put `failed` and all waiting messages back into the composer, in the order in which they
    /// were written.
    pub fn return_waiting_to_composer(&mut self, failed: Option<&str>) {
        let mut texts: Vec<String> = failed.map(str::to_owned).into_iter().collect();
        texts.extend(self.take_waiting_messages());
        if !texts.is_empty() {
            self.return_to_composer(&texts.join("\n\n"));
        }
    }

    /// Everything written here that nobody has received: waiting messages, then the composer.
    #[must_use]
    pub fn unsent_text(&self) -> std::borrow::Cow<'_, str> {
        let composer = self.composer().text();
        if !self.has_waiting_messages() {
            return composer.into();
        }
        let mut texts: Vec<&str> = self.pending_submissions.waiting().collect();
        if !composer.trim().is_empty() {
            texts.push(composer);
        }
        texts.join("\n\n").into()
    }
}
