//! Pending submission collection for TUI app state.

use super::pending_submission::PendingSubmission;

/// Pending submissions plus currently staged text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingSubmissions {
    items: Vec<PendingSubmission>,
    staged: Option<String>,
    /// The message that went out last, until the agent answered for it.
    released: Option<bcode_session_models::SubmissionId>,
}

impl PendingSubmissions {
    /// Return pending submissions that have not been committed by the session stream.
    #[must_use]
    pub fn items(&self) -> &[PendingSubmission] {
        &self.items
    }

    /// Stage text as an in-flight submission.
    pub fn stage(&mut self, text: String) {
        self.staged = Some(text.clone());
        self.items.push(PendingSubmission::new(text));
    }

    /// Keep `text` until the agent can take it.
    pub fn hold(&mut self, text: String) {
        self.items.push(PendingSubmission::waiting(text));
    }

    /// Keep `text` until the agent can take it, and then send it as `placement`.
    pub fn hold_as(
        &mut self,
        text: String,
        placement: bcode_session_models::PromptPlacement,
        model_agent: Option<crate::app::AgentSelection>,
    ) {
        let mut item = PendingSubmission::waiting(text);
        item.place(placement);
        item.model_agent = model_agent;
        self.items.push(item);
    }

    /// `id` goes out as `placement`. Nothing else does until the agent answered for it.
    pub fn release(
        &mut self,
        id: &bcode_session_models::SubmissionId,
        placement: bcode_session_models::PromptPlacement,
    ) {
        if self.released.as_ref() == Some(id) {
            return;
        }
        if let Some(item) = self.items.iter_mut().find(|item| item.id() == id) {
            item.place(placement);
        }
        self.released = Some(id.clone());
    }

    /// Nothing goes out until `id` is settled, which need not have a row of its own.
    pub fn set_released(&mut self, id: Option<bcode_session_models::SubmissionId>) {
        self.released = id;
    }

    /// Show a message on its way again, which was sent before under `id`.
    pub fn show_sending(&mut self, id: bcode_session_models::SubmissionId, text: String) {
        let mut item = PendingSubmission::queued(id, text);
        item.mark_sending();
        self.items.push(item);
    }

    /// Texts that wait for the agent, oldest first.
    pub fn waiting(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .filter(|item| item.is_waiting())
            .map(PendingSubmission::text)
    }

    /// Stage the oldest waiting text, unless the agent still has to answer for the one before, and
    /// return how it goes out. That the row of the one before is gone is no answer: the record of
    /// the delivery comes before the refusal.
    pub fn stage_waiting(&mut self) -> Option<bcode_session_models::PromptPlacement> {
        if self.released.is_some() {
            return None;
        }
        let next = self.items.iter_mut().find(|item| item.is_waiting())?;
        next.mark_sending();
        self.staged = Some(next.text().to_owned());
        self.released = Some(next.id().clone());
        Some(next.placement())
    }

    /// The message on its way.
    #[must_use]
    pub const fn released(&self) -> Option<&bcode_session_models::SubmissionId> {
        self.released.as_ref()
    }

    /// The agent answered for `id`, or never will.
    pub fn settle_released(&mut self, id: &bcode_session_models::SubmissionId) {
        if self.released.as_ref() == Some(id) {
            self.released = None;
        }
    }

    /// The newest submission in flight, which is the staged one if any is staged.
    #[must_use]
    pub fn sending(&self) -> Option<&PendingSubmission> {
        self.items.iter().rev().find(|item| {
            matches!(
                item.state(),
                super::pending_submission::PendingSubmissionState::Sending
            )
        })
    }

    /// Take all waiting texts out, oldest first.
    pub fn take_waiting(&mut self) -> Vec<String> {
        let texts = self.waiting().map(str::to_owned).collect();
        self.items.retain(|item| !item.is_waiting());
        texts
    }

    /// Take everything out that waits, oldest first, and before it the message on its way with
    /// `prepared` if that certainly nobody received.
    pub fn take_unsent(&mut self, prepared: bool) -> Vec<PendingSubmission> {
        let released = if prepared { self.released.take() } else { None };
        self.items
            .extract_if(.., |item| {
                item.is_waiting() || released.as_ref() == Some(item.id())
            })
            .map(|item| item.anew())
            .collect()
    }

    /// Add `item`, which waits, behind everything else.
    pub fn hold_again(&mut self, item: PendingSubmission) {
        self.items.push(item);
    }

    /// `id` was refused, so that nobody has its `text`: it waits again, before everything else that
    /// waits.
    pub fn wait_again(&mut self, id: &bcode_session_models::SubmissionId, text: &str) {
        let refused = (self.items.iter().position(|item| item.id() == id)).map_or_else(
            || PendingSubmission::waiting(text.to_owned()),
            |index| self.items.remove(index).anew(),
        );
        let first = (self.items.iter())
            .position(PendingSubmission::is_waiting)
            .unwrap_or(self.items.len());
        self.items.insert(first, refused);
    }

    /// Take the newest waiting text out.
    pub fn take_newest_waiting(&mut self) -> Option<String> {
        let index = self.items.iter().rposition(PendingSubmission::is_waiting)?;
        Some(self.items.remove(index).text().to_owned())
    }

    /// Take the currently staged submission.
    pub fn take_staged(&mut self) -> String {
        self.staged.take().unwrap_or_default()
    }

    /// Clear the staged submission if it matches handled text.
    pub fn clear_staged_if(&mut self, text: &str) {
        if self.staged.as_deref() == Some(text) {
            self.staged = None;
        }
    }

    /// Show native input held by the daemon, oldest first. Queued rows the daemon no longer
    /// holds were sent or withdrawn and leave; held input missing a row (after a restart) gets
    /// one. `held` pairs each row identity with its text.
    pub fn sync_held(&mut self, held: &[(bcode_session_models::SubmissionId, String)]) {
        self.items.retain(|item| {
            !matches!(
                item.state(),
                super::pending_submission::PendingSubmissionState::Queued { .. }
            ) || held.iter().any(|(id, _)| id == item.id())
        });
        for (id, text) in held {
            if !self.items.iter().any(|item| item.id() == id) {
                self.items
                    .push(PendingSubmission::queued(id.clone(), text.clone()));
            }
        }
    }

    /// Mark the pending submission with this identity as queued.
    pub fn mark_queued_id(&mut self, id: &bcode_session_models::SubmissionId) {
        if let Some(pending) = self.items.iter_mut().find(|item| item.id() == id) {
            pending.mark_queued(None);
        }
    }

    /// Reconcile an authoritative acceptance by identity.
    pub fn remove_id(&mut self, id: &bcode_session_models::SubmissionId) {
        self.items.retain(|item| item.id() != id);
    }

    /// Remove a sent submission by text. A waiting one with the same text was not sent.
    pub fn remove(&mut self, text: &str) {
        if let Some(index) = self
            .items
            .iter()
            .position(|pending| !pending.is_waiting() && pending.text() == text)
        {
            self.items.remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PendingSubmissions;

    #[test]
    fn a_refused_message_waits_again_first_and_as_it_was_meant() {
        use bcode_session_models::PromptPlacement::{FollowUp, Steering};
        let mut pending = PendingSubmissions::default();
        let agent = crate::app::AgentSelection {
            id: "plan".into(),
            generation: Some(uuid::Uuid::new_v4()),
        };
        pending.hold_as("one".to_owned(), Steering, Some(agent.clone()));
        pending.hold_as("two".to_owned(), FollowUp, None);
        assert_eq!(pending.stage_waiting(), Some(Steering));
        pending.take_staged();
        let refused = pending.released().unwrap().clone();
        pending.settle_released(&refused);
        pending.wait_again(&refused, "one");
        assert_eq!(pending.waiting().collect::<Vec<_>>(), ["one", "two"]);
        assert_eq!(pending.stage_waiting(), Some(Steering));
        assert_eq!(
            pending.sending().unwrap().model_agent.as_ref(),
            Some(&agent)
        );
        assert_ne!(pending.released(), Some(&refused), "it is a new one");
    }

    #[test]
    fn waiting_messages_go_out_one_after_the_other_in_order() {
        let mut pending = PendingSubmissions::default();
        for text in ["same", "same", "last"] {
            pending.hold(text.to_owned());
        }
        assert!(pending.stage_waiting().is_some());
        assert_eq!(pending.take_staged(), "same");
        assert!(pending.stage_waiting().is_none(), "one is on its way");
        let first = pending.sending().unwrap().id().clone();
        // The first is confirmed by its text; the equal one still waits.
        pending.remove("same");
        assert_eq!(pending.waiting().collect::<Vec<_>>(), ["same", "last"]);
        assert!(
            pending.stage_waiting().is_none(),
            "the agent has not answered yet"
        );
        pending.settle_released(&first);
        assert!(pending.stage_waiting().is_some());
        let id = pending.sending().unwrap().id().clone();
        pending.mark_queued_id(&id);
        pending.settle_released(&id);
        assert!(
            pending.stage_waiting().is_some(),
            "the agent's queue has the second"
        );
        assert_eq!(pending.take_staged(), "last");
        assert_eq!(pending.waiting().count(), 0);
        assert_eq!(pending.take_waiting(), [] as [String; 0]);
    }
}
