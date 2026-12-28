//! Conversations that are shown, each followed only while it can be seen.
use std::collections::{BTreeMap, BTreeSet};

use bcode_machines_ui_models::{Conversation, SessionKey};

use crate::{
    host::MachinesHost,
    live::{Live, Phase},
};

/// The conversations of all panels, once each.
#[derive(Debug, Default)]
pub struct Talks {
    known: BTreeMap<SessionKey, Live<Conversation>>,
    /// Those that are followed now, also when that failed or ended.
    seen: BTreeSet<SessionKey>,
    /// For panels without an agent.
    none: Live<Conversation>,
}

impl Talks {
    /// The conversation of this session, as far as it is known.
    pub fn of(&self, session: Option<&SessionKey>) -> &Live<Conversation> {
        session
            .and_then(|session| self.known.get(session))
            .unwrap_or(&self.none)
    }

    /// Follow what is `visible` and nothing else. What `belongs` to a panel that is hidden now stays
    /// as it was last, so that it is there at once when the panel is shown again.
    pub fn follow(
        &mut self,
        visible: &BTreeSet<SessionKey>,
        belongs: &BTreeSet<SessionKey>,
        host: &dyn MachinesHost,
    ) {
        self.known
            .retain(|session, _| visible.contains(session) || belongs.contains(session));
        for session in self.seen.difference(visible) {
            if let Some(talk) = self.known.get_mut(session) {
                talk.rest();
            }
        }
        for session in visible.difference(&self.seen) {
            let feed = host.subscribe_conversation(session.clone());
            self.known.entry(session.clone()).or_default().resume(feed);
        }
        self.seen.clone_from(visible);
    }

    /// Whether something waits for [`Self::take`].
    pub fn poll(&mut self) -> bool {
        let mut any = false;
        for talk in self.known.values_mut() {
            any |= talk.poll();
        }
        any
    }

    /// Show what arrived.
    pub fn take(&mut self) {
        for talk in self.known.values_mut() {
            talk.take();
        }
    }

    /// Whether one of them is still being read.
    pub fn is_reading(&self) -> bool {
        let mut seen = self.seen.iter();
        seen.any(|session| self.of(Some(session)).phase() == Phase::Loading)
    }
}
