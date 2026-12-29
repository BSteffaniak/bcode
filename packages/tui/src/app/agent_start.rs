//! The conversation while its external agent is still starting: what is shown, and the messages
//! that wait for the agent.

use super::BmuxApp;
use crate::agent_start::ChosenAgent;

/// An external agent that was chosen for this conversation and has no session yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartingAgent {
    /// The agent and its model.
    pub chosen: ChosenAgent,
    /// The start did not succeed. Nothing is sent until another choice is made.
    pub failed: bool,
    /// The agent worked in this session and cannot go on in it. The session goes on with the model
    /// that is chosen next.
    pub gone: bool,
    /// The stored draft was read. From then on it only repeats what was written here.
    draft_read: bool,
}

impl BmuxApp {
    /// Show that `chosen` starts.
    pub fn begin_agent_start(&mut self, chosen: ChosenAgent) {
        self.set_status(format!(
            "{} is starting. You can write already.",
            chosen.label
        ));
        self.starting_agent = Some(StartingAgent {
            chosen,
            failed: false,
            gone: false,
            draft_read: false,
        });
    }

    /// Show that the agent of this conversation, which ended, starts again. What was written here
    /// stays.
    pub fn begin_agent_resume(&mut self) {
        let chosen = ChosenAgent {
            label: self.managed_label().unwrap_or("The agent").to_owned(),
            model: self.managed_model_id().unwrap_or_default().to_owned(),
        };
        self.set_status(format!(
            "{} is starting again. You can write already.",
            chosen.label
        ));
        self.starting_agent = Some(StartingAgent {
            chosen,
            failed: false,
            gone: false,
            draft_read: true,
        });
    }

    /// The agent `label` of this session cannot go on, so that a model is chosen before anything is
    /// sent. Everything written stays in the composer.
    pub fn lose_agent(&mut self, label: &str) {
        self.starting_agent = Some(StartingAgent {
            chosen: ChosenAgent {
                label: label.to_owned(),
                model: String::new(),
            },
            failed: true,
            gone: true,
            draft_read: self
                .starting_agent
                .as_ref()
                .is_some_and(|agent| agent.draft_read),
        });
        self.return_waiting_to_composer(None);
        let message = format!(
            "{label} cannot go on in this session. Choose a model with /model to go on here with \
             Bcode's own agent. Nothing is sent before that."
        );
        self.set_status(message.clone());
        // The status is read again now and then.
        let is_told = (self.ephemeral_notices()).any(|notice| notice.text() == message);
        if !is_told {
            self.push_ephemeral_system_plain(message);
        }
    }

    /// Open without a session after `chosen` could not be used: a model is chosen before anything
    /// is sent.
    pub fn await_agent_choice(&mut self, chosen: ChosenAgent) {
        self.starting_agent = Some(StartingAgent {
            chosen,
            failed: true,
            gone: false,
            draft_read: false,
        });
        self.set_status("Nothing is running here. Choose a model with /model.".to_owned());
    }

    /// Whether the stored draft that just was read may be shown. While an agent starts, only the
    /// first one: a later one holds the messages that wait, or an earlier state of them.
    pub fn accepts_stored_draft(&mut self) -> bool {
        self.starting_agent
            .as_mut()
            .is_none_or(|agent| !std::mem::replace(&mut agent.draft_read, true))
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

    /// Whether the agent of this session is gone and no model was chosen instead yet.
    #[must_use]
    pub fn agent_is_gone(&self) -> bool {
        self.starting_agent.as_ref().is_some_and(|agent| agent.gone)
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
            agent.chosen.label
        );
        self.return_waiting_to_composer(None);
        self.set_status(message.clone());
        self.push_ephemeral_system_plain(message);
    }

    /// Keep `text` until the agent can take it, behind everything that waits already.
    pub fn hold_message(&mut self, text: String) {
        self.pending_submissions.hold(text);
    }

    /// Keep `text` until the agent answered for the one before, and then send it as `placement`.
    pub fn hold_message_as(
        &mut self,
        text: String,
        placement: bcode_session_models::PromptPlacement,
    ) {
        self.pending_submissions.hold_as(text, placement);
    }

    /// `id` goes out as `placement`; later messages wait until the agent answered for it.
    pub fn release_submission(
        &mut self,
        id: &bcode_session_models::SubmissionId,
        placement: bcode_session_models::PromptPlacement,
    ) {
        self.pending_submissions.release(id, placement);
    }

    /// Whether the agent's queue holds a message that a later one must not go before.
    #[must_use]
    pub fn queue_keeps_order(&self) -> bool {
        self.pending_submissions
            .items()
            .iter()
            .any(super::PendingSubmission::keeps_its_place)
    }

    /// Whether a message waits for the agent.
    #[must_use]
    pub fn has_waiting_messages(&self) -> bool {
        self.pending_submissions.waiting().next().is_some()
    }

    /// Whether a message is on its way and the agent has not answered for it yet.
    #[must_use]
    pub const fn awaits_receipt(&self) -> bool {
        self.pending_submissions.released().is_some()
    }

    /// The agent answered for `id`, or never will: a later message may go out.
    pub fn settle_released(&mut self, id: &bcode_session_models::SubmissionId) {
        self.pending_submissions.settle_released(id);
    }

    /// Whether something was sent here that certainly nobody received.
    #[must_use]
    pub fn has_unsent_messages(&self) -> bool {
        self.has_waiting_messages() || self.unsent_released().is_some()
    }

    /// The message on its way, as long as it only is prepared.
    fn unsent_released(&self) -> Option<&str> {
        // Bcode's own agent may have it, whatever is prepared here.
        self.managed_execution_session()?;
        let id = self.pending_submissions.released()?;
        if self.managed_composer.requests.contains_key(&id.0) {
            return None;
        }
        self.pending_submissions
            .items()
            .iter()
            .find(|item| item.id() == id)
            .map(super::PendingSubmission::text)
    }

    /// Take every waiting message, oldest first.
    pub fn take_waiting_messages(&mut self) -> Vec<String> {
        self.pending_submissions.take_waiting()
    }

    /// Let the oldest waiting message go out, unless one is on its way. Returns how the one goes
    /// out that is staged now.
    pub fn stage_waiting_message(&mut self) -> Option<bcode_session_models::PromptPlacement> {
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
        if !self.has_unsent_messages() {
            return composer.into();
        }
        let mut texts: Vec<&str> = self.unsent_released().into_iter().collect();
        texts.extend(self.pending_submissions.waiting());
        if !composer.trim().is_empty() {
            texts.push(composer);
        }
        texts.join("\n\n").into()
    }
}
