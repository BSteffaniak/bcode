//! Conversations that are shown, each followed only while it can be seen.
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

use bcode_machines_ui_models::{Conversation, SessionKey, Speaker};

use crate::{
    host::{MachinesHost, Said, Transcript, TranscriptState},
    live::{Live, Phase},
    operation::{Known, is_same},
    panels::Pane,
};

/// The conversations of all panels.
///
/// Every panel has a transcript of its own, as each has its size and its place in the session.
/// Where there is only plain text, that is read once for all of them.
#[derive(Default)]
pub struct Talks {
    drawn: BTreeMap<Pane, Drawn>,
    /// Plain text by session.
    known: BTreeMap<SessionKey, Live<Conversation>>,
    /// Those that are followed now, also when that failed or ended.
    seen: BTreeSet<SessionKey>,
    /// For panels without an agent.
    none: Live<Conversation>,
}

/// The conversation of one panel.
struct Drawn {
    session: SessionKey,
    /// Somebody who draws it, or why there is nobody, as far as that is known.
    transcript: Result<RefCell<Box<dyn Transcript>>, Option<String>>,
    is_followed: bool,
}

impl Drawn {
    /// Whether there is only plain text.
    fn is_plain(&self) -> bool {
        self.transcript.as_ref().map_or(true, |transcript| {
            matches!(transcript.borrow().state(), TranscriptState::Unable(_))
        })
    }

    fn plain_because(&self) -> Option<String> {
        match &self.transcript {
            Err(why) => why.clone(),
            Ok(transcript) => match transcript.borrow().state() {
                TranscriptState::Unable(why) => Some(why),
                _ => None,
            },
        }
    }
}

impl Talks {
    /// The conversation of this session as plain text, as far as it is known.
    pub fn of(&self, session: Option<&SessionKey>) -> &Live<Conversation> {
        session
            .and_then(|session| self.known.get(session))
            .unwrap_or(&self.none)
    }

    /// What draws the conversation of this panel, unless there is only plain text.
    pub fn transcript(&self, pane: &Pane) -> Option<&RefCell<Box<dyn Transcript>>> {
        let drawn = self.drawn.get(pane)?;
        drawn.transcript.as_ref().ok().filter(|_| !drawn.is_plain())
    }

    /// Where in a session the user said this last, as far as it is shown.
    pub fn said(&self, session: &SessionKey, text: &str) -> Option<Known> {
        let shown = (self.drawn.values()).filter(|drawn| drawn.session == *session);
        let mut drawn = shown.filter(|drawn| !drawn.is_plain()).peekable();
        if drawn.peek().is_some() {
            let transcripts = drawn.filter_map(|drawn| drawn.transcript.as_ref().ok());
            let said = transcripts.filter_map(|one| one.borrow().said(text));
            let said = said.max_by_key(|said| said.place)?;
            return Some(Known {
                said,
                is_plain: false,
            });
        }
        let entries = &self.of(Some(session)).snapshot()?.entries;
        let said = entries.iter().filter(|one| one.speaker == Speaker::Person);
        said.filter(|one| is_same(&one.text, text))
            .filter_map(|one| one.at)
            .max()
            .map(|at| Known {
                said: Said {
                    place: at,
                    at: Some(at),
                },
                is_plain: true,
            })
    }

    /// Why this panel shows plain text.
    pub fn plain_because(&self, pane: &Pane) -> Option<String> {
        self.drawn.get(pane)?.plain_because()
    }

    /// Follow what is `visible` and nothing else. What `belongs` to a panel that is hidden now stays
    /// as it was last, so that it is there at once when the panel is shown again.
    pub fn follow(
        &mut self,
        visible: &BTreeMap<Pane, SessionKey>,
        belongs: &BTreeMap<Pane, SessionKey>,
        host: &dyn MachinesHost,
    ) {
        self.drawn.retain(|pane, drawn| {
            let same = |panes: &BTreeMap<_, _>| panes.get(pane) == Some(&drawn.session);
            same(visible) || same(belongs)
        });
        for (pane, session) in visible {
            self.drawn.entry(pane.clone()).or_insert_with(|| Drawn {
                session: session.clone(),
                transcript: host.open_transcript(session.clone()).map(RefCell::new),
                is_followed: false,
            });
        }
        for (pane, drawn) in &mut self.drawn {
            let follow = visible.contains_key(pane);
            if std::mem::replace(&mut drawn.is_followed, follow) != follow
                && let Ok(transcript) = &mut drawn.transcript
            {
                transcript.get_mut().set_followed(follow);
            }
        }
        self.follow_plain(belongs, host);
    }

    fn follow_plain(&mut self, belongs: &BTreeMap<Pane, SessionKey>, host: &dyn MachinesHost) {
        let shown = self.drawn.values().filter(|drawn| drawn.is_followed);
        let visible: BTreeSet<_> = (shown.filter(|drawn| drawn.is_plain()))
            .map(|drawn| drawn.session.clone())
            .collect();
        self.known.retain(|session, _| {
            visible.contains(session) || belongs.values().any(|kept| kept == session)
        });
        for session in self.seen.difference(&visible) {
            if let Some(talk) = self.known.get_mut(session) {
                talk.rest();
            }
        }
        for session in visible.difference(&self.seen) {
            let feed = host.subscribe_conversation(session.clone());
            self.known.entry(session.clone()).or_default().resume(feed);
        }
        self.seen = visible;
    }

    /// Whether something waits for [`Self::take`] or is to be drawn.
    pub fn poll(&mut self, now: Instant) -> bool {
        let mut any = false;
        for talk in self.known.values_mut() {
            any |= talk.poll();
        }
        for drawn in self.drawn.values_mut().filter(|drawn| drawn.is_followed) {
            if let Ok(transcript) = &mut drawn.transcript {
                any |= transcript.get_mut().poll(now);
            }
        }
        any
    }

    /// Show what arrived. Returns what there is to tell about what the user did.
    pub fn take(&mut self) -> Option<String> {
        for talk in self.known.values_mut() {
            talk.take();
        }
        let transcripts = self.drawn.values_mut();
        let transcripts = transcripts.filter_map(|drawn| drawn.transcript.as_mut().ok());
        let notices = transcripts.filter_map(|one| one.get_mut().take_notice());
        notices.last()
    }

    /// When a transcript that can be seen is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        let followed = self.drawn.values().filter(|drawn| drawn.is_followed);
        let transcripts = followed.filter_map(|drawn| drawn.transcript.as_ref().ok());
        transcripts
            .filter_map(|one| one.borrow().next_deadline())
            .min()
    }

    /// Whether plain text is still being read. A transcript tells itself when it moves.
    pub fn is_reading(&self) -> bool {
        let mut seen = self.seen.iter();
        seen.any(|session| self.of(Some(session)).phase() == Phase::Loading)
    }
}
