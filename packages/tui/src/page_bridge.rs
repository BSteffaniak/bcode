//! Collecting the messages pages send from the browser view (`window.bcode.send`).
//!
//! The page plugin keeps a message for the session that owns the page until a terminal takes it.
//! [`PageBridge`] decides when this terminal asks, always for the session it shows:
//!
//! * once when it attaches to a session (messages may have waited), and whenever a page may have
//!   been opened;
//! * then every [`INTERVAL`] while the plugin says that more may come. A terminal whose session
//!   has no page in a browser asks nothing.
//!
//! An answer belongs to the session it was asked for, also when the terminal shows another one by
//! then ([`Polled::session`]).

use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_page_models::contract::client::{TakeMessagesEndpoint, TakeMessagesRequest};
use bcode_page_models::{PageBridgeMessage, TakePageMessagesRequest, TakePageMessagesResponse};
use bcode_session_models::SessionId;

/// How often messages are collected while a page may send some.
const INTERVAL: Duration = Duration::from_secs(1);
/// Failed polls in a row after which the terminal stops asking.
const MAX_FAILURES: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    /// Nothing to collect.
    #[default]
    Off,
    /// The next poll starts after this delay.
    Due(Duration),
    /// A poll runs; `again` when another must follow whatever it answers.
    Polling { again: bool },
}

/// When to ask for the messages of the shown session's pages.
#[derive(Debug, Default)]
pub struct PageBridge {
    session: Option<SessionId>,
    /// Counts session changes, so the answer of an older poll does not steer the current one.
    generation: u64,
    state: State,
    failures: u8,
}

/// One poll to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Poll {
    session: SessionId,
    generation: u64,
    delay: Duration,
}

/// What a poll brought.
#[derive(Debug)]
pub struct Polled {
    poll: Poll,
    /// `None` when the daemon could not be asked.
    response: Option<TakePageMessagesResponse>,
}

impl PageBridge {
    /// The terminal shows `session`: when it changed, its waiting messages are due.
    pub fn follow(&mut self, session: Option<SessionId>) {
        if self.session == session {
            return;
        }
        *self = Self {
            session,
            generation: self.generation.wrapping_add(1),
            state: session.map_or(State::Off, |_| State::Due(Duration::ZERO)),
            failures: 0,
        };
    }

    /// A page of the shown session may have been opened in a browser.
    pub const fn check(&mut self) {
        if self.session.is_none() {
            return;
        }
        self.failures = 0;
        self.state = match self.state {
            State::Off => State::Due(Duration::ZERO),
            State::Polling { .. } => State::Polling { again: true },
            due @ State::Due(_) => due,
        };
    }

    /// The poll to start now, if one is due.
    pub const fn start(&mut self) -> Option<Poll> {
        let (State::Due(delay), Some(session)) = (self.state, self.session) else {
            return None;
        };
        self.state = State::Polling { again: false };
        Some(Poll {
            session,
            generation: self.generation,
            delay,
        })
    }

    /// A poll ended: decide whether another follows.
    pub const fn finish(&mut self, polled: &Polled) {
        let State::Polling { again } = self.state else {
            return;
        };
        if polled.poll.generation != self.generation {
            return;
        }
        let more = if let Some(response) = &polled.response {
            self.failures = 0;
            response.serving
        } else {
            self.failures = self.failures.saturating_add(1);
            self.failures < MAX_FAILURES
        };
        self.state = if again || more {
            State::Due(INTERVAL)
        } else {
            State::Off
        };
    }
}

impl Poll {
    /// The runtime key of this poll. Each session's polls have their own: a poll that already
    /// took messages must not be cancelled because the terminal shows another session.
    pub fn command_key(self) -> bmux_tui_runtime::CommandKey {
        bmux_tui_runtime::CommandKey::new(format!("bcode.page.bridge_poll.{}", self.generation))
    }

    /// Wait until the poll is due and ask the page plugin.
    pub async fn run(self, client: BcodeClient) -> Polled {
        tokio::time::sleep(self.delay).await;
        Polled {
            poll: self,
            response: take_messages(&client, self.session).await,
        }
    }
}

impl Polled {
    /// The session whose pages sent the messages.
    pub const fn session(&self) -> SessionId {
        self.poll.session
    }

    /// Whether pages sent anything.
    pub fn has_messages(&self) -> bool {
        self.response
            .as_ref()
            .is_some_and(|response| !response.messages.is_empty())
    }

    /// The messages, oldest first.
    pub fn into_messages(self) -> Vec<PageBridgeMessage> {
        self.response
            .map_or_else(Vec::new, |response| response.messages)
    }

    #[cfg(test)]
    pub const fn for_test(poll: Poll, response: Option<TakePageMessagesResponse>) -> Self {
        Self { poll, response }
    }
}

/// The messages waiting for `session`. A page plugin that answers with an error (it is disabled)
/// has none; `None` when the daemon did not answer.
async fn take_messages(
    client: &BcodeClient,
    session: SessionId,
) -> Option<TakePageMessagesResponse> {
    let payload =
        bcode_plugin_sdk::endpoint_request_payload::<TakeMessagesEndpoint>(&TakeMessagesRequest {
            request: TakePageMessagesRequest {
                session_id: session.to_string(),
            },
        })
        .ok()?;
    let response = client
        .invoke_plugin_service(
            bcode_page_models::PAGE_PLUGIN_ID.to_owned(),
            bcode_page_models::contract::INTERFACE_ID_STR.to_owned(),
            bcode_page_models::contract::OP_TAKE_MESSAGES
                .as_str()
                .to_owned(),
            payload,
        )
        .await
        .ok()?;
    if response.error.is_some() {
        return Some(TakePageMessagesResponse {
            messages: Vec::new(),
            serving: false,
        });
    }
    bcode_plugin_sdk::decode_endpoint_response_payload::<TakeMessagesEndpoint>(&response.payload)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(poll: Poll, serving: bool) -> Polled {
        let response = TakePageMessagesResponse {
            messages: Vec::new(),
            serving,
        };
        Polled::for_test(poll, Some(response))
    }

    #[test]
    fn a_session_is_asked_once_and_then_only_while_its_pages_may_send() {
        let mut bridge = PageBridge::default();
        bridge.check();
        assert_eq!(bridge.start(), None, "no session");
        let session = SessionId::new();
        bridge.follow(Some(session));
        let poll = bridge.start().expect("messages may have waited");
        assert_eq!((poll.session, poll.delay), (session, Duration::ZERO));
        assert_eq!(bridge.start(), None, "one poll at a time");
        bridge.finish(&answer(poll, false));
        bridge.follow(Some(session));
        assert_eq!(bridge.start(), None, "an idle terminal asks nothing");

        bridge.check();
        let poll = bridge.start().expect("a page was opened");
        bridge.finish(&answer(poll, true));
        let poll = bridge.start().expect("it may send more");
        assert_eq!(poll.delay, INTERVAL);
        // A page opened while the poll runs is not missed.
        bridge.check();
        bridge.finish(&answer(poll, false));
        assert!(bridge.start().is_some());
    }

    #[test]
    fn an_older_sessions_poll_neither_steers_nor_replaces_the_current_one() {
        let mut bridge = PageBridge::default();
        let first = SessionId::new();
        bridge.follow(Some(first));
        let old = bridge.start().unwrap();
        bridge.follow(Some(SessionId::new()));
        let current = bridge.start().unwrap();
        assert_ne!(old.command_key(), current.command_key());
        let old = answer(old, true);
        assert_eq!(
            old.session(),
            first,
            "its messages stay the first session's"
        );
        bridge.finish(&old);
        assert_eq!(bridge.start(), None, "no second chain of polls");
        bridge.finish(&answer(current, true));
        assert!(bridge.start().is_some());
        bridge.follow(None);
        assert_eq!(bridge.start(), None);
    }

    #[test]
    fn an_unreachable_daemon_is_not_asked_forever() {
        let mut bridge = PageBridge::default();
        bridge.follow(Some(SessionId::new()));
        let mut polls = 0;
        while let Some(poll) = bridge.start() {
            polls += 1;
            bridge.finish(&Polled::for_test(poll, None));
        }
        assert_eq!(polls, MAX_FAILURES);
    }
}
