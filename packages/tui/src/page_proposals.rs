//! Messages pages wrote, waiting for the reader.
//!
//! A page's content may come from anywhere, and a message steers an agent with tools, so a page
//! never sends one. It proposes a message; this terminal puts it into the empty composer as text,
//! and the reader sends or clears it like their own.
//!
//! * A proposal belongs to the session of its page and waits until the terminal shows that
//!   session ([`PageProposals::propose`]). At most [`MAX_WAITING`] wait for one session.
//! * A draft is never touched: while the composer holds anything, the proposal waits.
//! * It never comes while the reader types: the composer has to be empty and left alone for
//!   [`QUIET`], so a key meant for the reader's own text cannot send it.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bcode_page_engine::live::PageMessage;
use bcode_session_models::SessionId;

/// Most proposals that wait for one session.
pub const MAX_WAITING: usize = 32;
/// How long the reader must not have typed before a proposal enters the composer.
pub const QUIET: Duration = Duration::from_secs(1);

/// What the host does about a waiting proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    /// Put this message into the composer, which is empty.
    Fill(PageMessage),
    /// Say that the page with this title wrote a message, which waits for the draft.
    Blocked(String),
}

/// Proposals by the session they are for.
#[derive(Debug, Default)]
pub struct PageProposals {
    waiting: BTreeMap<SessionId, VecDeque<PageMessage>>,
    /// The session the last offer was for.
    session: Option<SessionId>,
    /// The reader last typed or changed the session.
    active: Option<Instant>,
    /// Whether the reader was told that a proposal waits for their draft.
    told: bool,
    due: Option<Instant>,
}

impl PageProposals {
    /// Keep `message` for the reader of `session`. Returns whether it was kept: not when
    /// [`MAX_WAITING`] already wait.
    pub fn propose(&mut self, session: SessionId, message: PageMessage) -> bool {
        let waiting = self.waiting.entry(session).or_default();
        if waiting.len() >= MAX_WAITING {
            return false;
        }
        waiting.push_back(message);
        self.told = false;
        true
    }

    /// The reader typed.
    pub const fn typed(&mut self, now: Instant) {
        self.active = Some(now);
    }

    /// What to do now that the terminal shows `session` with an empty composer or not.
    pub fn offer(
        &mut self,
        session: Option<SessionId>,
        composer_empty: bool,
        now: Instant,
    ) -> Option<Offer> {
        self.due = None;
        if self.session != session {
            self.session = session;
            self.active = Some(now);
            self.told = false;
        }
        let session = session?;
        let title = &self.waiting.get(&session)?.front()?.title;
        if !composer_empty {
            return (!std::mem::replace(&mut self.told, true))
                .then(|| Offer::Blocked(title.clone()));
        }
        if let Some(quiet) = self.active.map(|active| active + QUIET)
            && now < quiet
        {
            self.due = Some(quiet);
            return None;
        }
        let waiting = self.waiting.get_mut(&session)?;
        let message = waiting.pop_front()?;
        if waiting.is_empty() {
            self.waiting.remove(&session);
        }
        // The message now in the composer is the reader's to deal with first.
        self.told = true;
        Some(Offer::Fill(message))
    }

    /// When to look again although nothing happens.
    #[must_use]
    pub const fn due(&self) -> Option<Instant> {
        self.due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> PageMessage {
        PageMessage {
            page_id: "ask".to_owned(),
            title: "Ask".to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_proposal_waits_for_an_empty_composer_and_a_quiet_reader() {
        let start = Instant::now();
        let session = SessionId::new();
        let mut proposals = PageProposals::default();
        assert_eq!(proposals.offer(Some(session), true, start), None);
        assert!(proposals.propose(session, message("a")));
        assert!(proposals.propose(session, message("b")));

        // The reader has a draft: it stays, and they are told once.
        let at = start + QUIET;
        let blocked = Some(Offer::Blocked("Ask".to_owned()));
        assert_eq!(proposals.offer(Some(session), false, at), blocked);
        assert_eq!(proposals.offer(Some(session), false, at), None);

        // They send it: the next key may still be meant for the composer.
        proposals.typed(at);
        assert_eq!(proposals.offer(Some(session), true, at), None);
        assert_eq!(proposals.due(), Some(at + QUIET));
        let at = at + QUIET;
        assert_eq!(
            proposals.offer(Some(session), true, at),
            Some(Offer::Fill(message("a")))
        );
        assert_eq!(proposals.due(), None);

        // The first one is now the draft; the second follows it.
        assert_eq!(proposals.offer(Some(session), false, at), None);
        assert_eq!(
            proposals.offer(Some(session), true, at),
            Some(Offer::Fill(message("b")))
        );
        assert_eq!(proposals.offer(Some(session), true, at), None);
    }

    #[test]
    fn a_proposal_is_offered_only_in_its_session() {
        let start = Instant::now();
        let (first, second) = (SessionId::new(), SessionId::new());
        let mut proposals = PageProposals::default();
        assert_eq!(proposals.offer(Some(first), true, start), None);
        assert!(proposals.propose(second, message("a")));
        let at = start + QUIET;
        assert_eq!(proposals.offer(Some(first), true, at), None);
        assert_eq!(proposals.offer(None, true, at), None);
        assert_eq!(proposals.offer(Some(second), true, at), None, "just opened");
        assert_eq!(
            proposals.offer(Some(second), true, at + QUIET),
            Some(Offer::Fill(message("a")))
        );
    }

    #[test]
    fn waiting_proposals_are_bounded() {
        let session = SessionId::new();
        let mut proposals = PageProposals::default();
        for _ in 0..MAX_WAITING {
            assert!(proposals.propose(session, message("a")));
        }
        assert!(!proposals.propose(session, message("a")));
    }
}
