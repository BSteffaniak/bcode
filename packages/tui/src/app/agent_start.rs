//! The conversation while its external agent is still starting: what is shown, and the messages
//! that wait for the agent.

use super::BmuxApp;
use crate::agent_start::ChosenAgent;
use crate::between_views::InDoubt;

/// An external agent that was chosen for this conversation and has no session yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartingAgent {
    /// Which start this is. Another conversation may wait for one of its own at the same time.
    pub start: u64,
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

/// A message that was given to the daemon by a view that ended before the answer came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoubtfulMessage {
    /// What was given to the daemon.
    pub request: bcode_session_models::ExternalHarnessRequest,
    id: bcode_session_models::SubmissionId,
    text: String,
    /// How the view that sent it showed it, unless it was in the conversation already.
    pub row: Option<super::PendingSubmission>,
    /// How far the view that sent it had read the conversation without finding it there.
    pub absent_until: Option<u64>,
    /// The conversation shows it already.
    recorded: bool,
    /// The agent did not take it.
    refused: bool,
    /// Asking with the same identities is still possible: the daemon answers what became of it, or
    /// takes it now, but never twice.
    pub repeatable: bool,
}

impl DoubtfulMessage {
    /// The message in `request`, of which the user wrote `text`, as far as `history` tells of it.
    #[must_use]
    pub fn new(
        request: bcode_session_models::ExternalHarnessRequest,
        text: String,
        row: Option<super::PendingSubmission>,
        absent_until: Option<u64>,
        history: &[bcode_session_models::SessionEvent],
        repeatable: bool,
    ) -> Option<Self> {
        use bcode_session_models::{
            ExternalHarnessOperationRecord as Record, ExternalHarnessRequestKind as Request,
            ExternalHarnessResponseKind as Response, SessionEventKind,
        };
        let Request::Submit { submission, .. } = &request.kind else {
            return None;
        };
        let id = bcode_session_models::SubmissionId(submission.submission_id.clone());
        let (mut recorded, mut refused) = (false, false);
        for event in history {
            let SessionEventKind::ExternalHarnessOperation { operation } = &event.kind else {
                continue;
            };
            let (Record::DeliveryClaimed { request } | Record::DeliveryCompleted { request, .. }) =
                &operation.record
            else {
                continue;
            };
            // The daemon sends a queued message again under an identity made from the first one.
            if !matches!(&request.kind, Request::Submit { submission, .. }
                if bcode_session_view::external_projection::original_submission_id(
                    &submission.submission_id,
                ) == id.0)
            {
                continue;
            }
            recorded = true;
            refused = matches!(&operation.record, Record::DeliveryCompleted { response, .. }
            if match &response.kind {
                Response::Failure(failure) => {
                    *failure != bcode_harness_models::HarnessFailure::Uncertain
                }
                Response::Receipt(receipt) => {
                    receipt.state == bcode_harness_models::HarnessDeliveryState::Rejected
                }
                _ => false,
            });
        }
        Some(Self {
            request,
            id,
            text,
            row,
            absent_until,
            recorded,
            refused,
            repeatable,
        })
    }

    /// Whether the conversation shows that the agent has it, or may have it.
    #[must_use]
    pub const fn was_taken(&self) -> bool {
        self.recorded && !self.refused
    }

    /// Its identity.
    #[must_use]
    pub const fn id(&self) -> &bcode_session_models::SubmissionId {
        &self.id
    }

    /// What the user wrote.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// An identity for a start, unlike every other of this process.
fn next_start() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl BmuxApp {
    /// Show that `chosen` starts.
    pub fn begin_agent_start(&mut self, chosen: ChosenAgent) {
        self.set_status(format!(
            "{} is starting. You can write already.",
            chosen.label
        ));
        self.starting_agent = Some(StartingAgent {
            start: next_start(),
            chosen,
            failed: false,
            gone: false,
            // A session opens with its draft.
            draft_read: self.session_id().is_some(),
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
            start: next_start(),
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
            start: next_start(),
            chosen: ChosenAgent {
                label: label.to_owned(),
                model: String::new(),
            },
            failed: true,
            gone: true,
            draft_read: true,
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
            start: next_start(),
            chosen,
            failed: true,
            gone: false,
            draft_read: false,
        });
        self.set_status("Nothing is running here. Choose a model with /model.".to_owned());
    }

    /// Whether the stored draft that just was read may be shown. While an agent starts, only the
    /// first one: a later one holds the messages that wait, or an earlier state of them. Elsewhere
    /// none while messages wait, for the same reason.
    pub fn accepts_stored_draft(&mut self) -> bool {
        match &mut self.starting_agent {
            Some(agent) => !std::mem::replace(&mut agent.draft_read, true),
            None => !self.has_waiting_messages(),
        }
    }

    /// Whether the stored draft still is being read. Saving now could overwrite it, and the read
    /// would bring back what was sent here as if it were an old draft.
    #[must_use]
    pub fn reads_stored_draft(&self) -> bool {
        self.starting_agent
            .as_ref()
            .is_some_and(|agent| !agent.draft_read)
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

    /// Whether this conversation waits for `start`.
    #[must_use]
    pub fn waits_for_start(&self, start: u64) -> bool {
        self.starting_agent
            .as_ref()
            .is_some_and(|agent| !agent.failed && agent.start == start)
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
        let model_agent = (self.managed_execution_session().is_none() && !self.agent_is_starting())
            .then(|| self.display_agent_id().to_owned());
        self.pending_submissions
            .hold_as(text, placement, model_agent);
    }

    /// The daemon refused the message `id` with `text`, which certainly nobody received: it waits
    /// again, before all others.
    pub fn hold_refused(&mut self, id: &bcode_session_models::SubmissionId, text: &str) {
        self.settle_released(id);
        self.pending_submissions.wait_again(id, text);
    }

    /// `id` goes out as `placement`; later messages wait until the agent answered for it.
    pub fn release_submission(
        &mut self,
        id: &bcode_session_models::SubmissionId,
        placement: bcode_session_models::PromptPlacement,
    ) {
        self.pending_submissions.release(id, placement);
    }

    /// Whether the agent's queue holds, or may hold, a message that a later one must not go before.
    /// One without a row is just being given to the agent, which may be busy and send it back.
    #[must_use]
    pub fn queue_keeps_order(&self) -> bool {
        let rows = self.pending_submissions.items();
        self.queue_is_unread()
            || rows.iter().any(super::PendingSubmission::keeps_its_place)
            || self.managed_queue().iter().any(|held| {
                let id = bcode_session_view::external_projection::original_submission_id(
                    &held.submission_id,
                );
                !rows.iter().any(|row| row.id().0 == id)
            })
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

    /// The agent answered for `id`, or never will: a later message may go out. The conversation that
    /// comes back if another one does not open learns it too.
    pub fn settle_released(&mut self, id: &bcode_session_models::SubmissionId) {
        self.pending_submissions.settle_released(id);
        self.workspace.settle_released(id);
    }

    /// Whether `id` is the message on its way from here.
    #[must_use]
    pub fn awaits(&self, id: &bcode_session_models::SubmissionId) -> bool {
        self.pending_submissions.released() == Some(id)
    }

    /// Take the message on its way that was given to the daemon, with the identities by which the
    /// daemon knows it again.
    fn take_dispatched(&mut self) -> Option<InDoubt> {
        let id = self.pending_submissions.released()?;
        let request = self.managed_composer.requests.remove(&id.0)?;
        // Its record takes the row away.
        let row = self
            .pending_submissions
            .items()
            .iter()
            .find(|item| item.id() == id)
            .cloned();
        Some(InDoubt {
            request,
            absent_until: self.session_view_snapshot().latest_sequence,
            row,
        })
    }

    /// Take the message of which a view that ends now does not know whether the daemon got it: its
    /// own, or still the one of the view before.
    pub fn take_in_doubt(&mut self) -> Option<InDoubt> {
        match self.doubtful_message.take() {
            Some(message) => Some(InDoubt {
                request: message.request,
                row: message.row,
                absent_until: message.absent_until,
            }),
            None => self.take_dispatched(),
        }
    }

    /// Take every message that certainly nobody received, oldest first. The one on its way is among
    /// them as long as it only is prepared.
    pub fn take_unsent(&mut self) -> Vec<super::PendingSubmission> {
        let prepared = self.unsent_released().is_some();
        self.pending_submissions.take_unsent(prepared)
    }

    /// Hold `message` of an earlier view, behind everything that waits already.
    pub fn hold_again(&mut self, message: super::PendingSubmission) {
        self.pending_submissions.hold_again(message);
    }

    /// An earlier view of this conversation sent `message` and ended without an answer. Later
    /// messages wait until it is known what became of it.
    pub fn await_doubtful(&mut self, message: DoubtfulMessage) {
        let id = message.id().clone();
        if !message.recorded {
            self.pending_submissions
                .show_sending(id.clone(), message.text.clone());
        }
        self.pending_submissions.set_released(Some(id));
        self.doubtful_message = Some(message);
    }

    /// Take the message of an earlier view, to find out what became of it.
    pub const fn take_doubtful(&mut self) -> Option<DoubtfulMessage> {
        self.doubtful_message.take()
    }

    /// The daemon's queue may hold messages that are not shown yet.
    pub fn mark_queue_unread(&mut self) {
        self.managed_queue = None;
    }

    /// Whether the daemon's queue still has to be read.
    #[must_use]
    pub const fn queue_is_unread(&self) -> bool {
        self.managed_queue.is_none()
    }

    /// Whether `command` has to be given again later, because messages are on their way that it must
    /// not overtake. It then is back in the composer, unless something else was written there: that
    /// must not become a part of it.
    pub fn defers_command(&mut self, command: Option<&str>) -> bool {
        if !self.awaits_receipt() && !self.has_waiting_messages() {
            return false;
        }
        match command {
            Some(command) if !self.composer().text().trim().is_empty() => {
                let message = format!(
                    "Something is still being sent. Give this again in a moment: {command}"
                );
                self.set_status(message.clone());
                self.push_ephemeral_system_plain(message);
                return true;
            }
            Some(command) => self.return_to_composer(command),
            None => {}
        }
        self.set_status("Something is still being sent. Try again in a moment.".to_owned());
        true
    }

    /// An action with `skill_id` goes out; messages wait until it is settled, as after a message.
    pub fn begin_skill_action(&mut self, skill_id: &bcode_skill_models::SkillId) {
        self.pending_submissions
            .set_released(Some(skill_action_id(skill_id)));
    }

    /// The action with `skill_id` ended.
    pub fn settle_skill_action(&mut self, skill_id: &bcode_skill_models::SkillId) {
        self.settle_released(&skill_action_id(skill_id));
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
        if self.managed_composer.requests.contains_key(&id.0) || self.doubtful_message.is_some() {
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

/// What stands for an action with a skill among the messages, whose identities are UUIDs.
pub fn skill_action_id(
    skill_id: &bcode_skill_models::SkillId,
) -> bcode_session_models::SubmissionId {
    bcode_session_models::SubmissionId(format!("skill:{skill_id}"))
}
