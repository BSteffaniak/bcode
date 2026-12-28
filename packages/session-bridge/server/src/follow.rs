//! A session's own events for a frontend that draws them itself: bounded pages of what is
//! recorded, and what happens from now on.
//!
//! Each followed session has a daemon attachment and a bounded buffer. An application that reads
//! too slowly loses events of that session, is told so (`gap`) and reads the newest page again; it
//! never holds up the daemon, nor another session's buffer. While nothing happens, nothing is sent.

use std::sync::{Mutex, PoisonError, Weak};

use bcode_client::{BcodeClient, ClientError};
use bcode_ipc::Event;
use bcode_session_bridge_models::{
    BridgeEvent, EventPage, FollowedEvent, MAX_EVENTS_BYTES, MAX_PAGE_EVENTS,
};
use bcode_session_models::{
    SessionEvent, SessionHistoryCursor, SessionHistoryDirection, SessionHistoryQuery, SessionId,
};
use tokio::sync::Notify;

use super::{Bridge, OBSERVATION_INTERVAL};

/// Read a page of recorded events, as many as fit the limits of the protocol.
pub async fn page(
    client: &BcodeClient,
    session_id: SessionId,
    from_sequence: Option<u64>,
    backward: bool,
    max_events: u32,
) -> Result<EventPage, ClientError> {
    let page = client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: from_sequence.map(|sequence| SessionHistoryCursor { sequence }),
                limit: max_events.clamp(1, MAX_PAGE_EVENTS) as usize,
                direction: if backward {
                    SessionHistoryDirection::Backward
                } else {
                    SessionHistoryDirection::Forward
                },
            },
        )
        .await?;
    let next = page.next_cursor.map(|cursor| cursor.sequence);
    Ok(fitting(page.events, next, backward, MAX_EVENTS_BYTES))
}

/// The events nearest to where the page starts that fit into `bytes`, at least one.
fn fitting(
    mut events: Vec<SessionEvent>,
    mut next_sequence: Option<u64>,
    backward: bool,
    bytes: usize,
) -> EventPage {
    if backward {
        events.reverse();
    }
    let mut fitting = Vec::with_capacity(events.len());
    let mut used = 0;
    for event in events {
        let sequence = event.sequence;
        let Some((event, size)) = encode(&event) else {
            continue;
        };
        if !fitting.is_empty() && used + size > bytes {
            next_sequence = Some(sequence);
            break;
        }
        used += size;
        fitting.push(event);
    }
    if backward {
        fitting.reverse();
    }
    EventPage {
        events: fitting,
        next_sequence,
    }
}

fn encode(event: &impl serde::Serialize) -> Option<(serde_json::Value, usize)> {
    let size = serde_json::to_vec(event).ok()?.len();
    Some((serde_json::to_value(event).ok()?, size))
}

/// Events that wait to be sent.
#[derive(Default)]
struct Waiting {
    events: Vec<FollowedEvent>,
    bytes: usize,
    gap: bool,
}

#[derive(Default)]
struct Buffer {
    waiting: Mutex<Waiting>,
    changed: Notify,
}

impl Buffer {
    fn change(&self, change: impl FnOnce(&mut Waiting)) {
        change(&mut self.waiting.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_one();
    }

    /// Forget what waits: the newest page tells it.
    fn lose(&self) {
        self.change(|waiting| {
            *waiting = Waiting {
                gap: true,
                ..Waiting::default()
            };
        });
    }

    fn push(&self, live: bool, event: &impl serde::Serialize) {
        let Some((event, size)) = encode(event) else {
            return;
        };
        let fits = {
            let waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            waiting.events.len() < MAX_PAGE_EVENTS as usize
                && waiting.bytes + size <= MAX_EVENTS_BYTES
        };
        if !fits {
            return self.lose();
        }
        self.change(|waiting| {
            waiting.bytes += size;
            waiting.events.push(FollowedEvent { live, event });
        });
    }

    async fn take(&self) -> Waiting {
        loop {
            let waiting =
                std::mem::take(&mut *self.waiting.lock().unwrap_or_else(PoisonError::into_inner));
            if waiting.gap || !waiting.events.is_empty() {
                return waiting;
            }
            self.changed.notified().await;
        }
    }
}

/// Send what happens in `session` until that is not possible any more, and return why.
pub async fn follow(bridge: Weak<Bridge>, observation_id: String, session: SessionId) -> String {
    let Some(client) = bridge.upgrade().map(|bridge| bridge.client.clone()) else {
        return "the bridge closed".to_owned();
    };
    let buffer = Buffer::default();
    tokio::select! {
        error = receive(&client, session, &buffer) => error.to_string(),
        () = send(&bridge, &observation_id, &buffer) => "the bridge closed".to_owned(),
    }
}

async fn receive(client: &BcodeClient, session: SessionId, buffer: &Buffer) -> ClientError {
    let received = async {
        let mut connection = client.connect(super::CLIENT_NAME).await?;
        // The application reads the history itself, so that the least is asked for here.
        connection
            .attach_session_recent_with_input_history(session, 1)
            .await?;
        buffer.lose();
        loop {
            match connection.recv_event_without_reconnect().await? {
                Event::Session(event) if event.session_id == session => buffer.push(false, &event),
                Event::SessionLive(event) if event.session_id == session => {
                    buffer.push(true, &event);
                }
                Event::SessionViewResyncRequired { session_id } if session_id == session => {
                    buffer.lose();
                }
                _ => {}
            }
        }
    };
    let ended: Result<std::convert::Infallible, ClientError> = received.await;
    match ended {
        Err(error) => error,
        Ok(never) => match never {},
    }
}

async fn send(bridge: &Weak<Bridge>, observation_id: &str, buffer: &Buffer) {
    loop {
        let waiting = buffer.take().await;
        let Some(bridge) = bridge.upgrade() else {
            return;
        };
        bridge
            .emit(BridgeEvent::SessionEvents {
                observation_id: observation_id.to_owned(),
                gap: waiting.gap,
                events: waiting.events,
            })
            .await;
        drop(bridge);
        // What happens meanwhile is sent together.
        tokio::time::sleep(OBSERVATION_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use bcode_session_models::SessionEventKind;

    use super::*;

    fn event(sequence: u64, text: &str) -> SessionEvent {
        SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::AssistantMessage { text: text.into() },
        }
    }

    fn sequences(page: &EventPage) -> Vec<u64> {
        let events = page.events.iter();
        events
            .filter_map(|event| event.get("sequence")?.as_u64())
            .collect()
    }

    #[test]
    fn a_page_that_is_too_large_keeps_what_is_nearest_to_its_start() {
        let events: Vec<_> = (1..=4).map(|at| event(at, &"x".repeat(1000))).collect();
        let older = fitting(events.clone(), None, true, 3000);
        assert_eq!(
            (sequences(&older), older.next_sequence),
            (vec![3, 4], Some(2))
        );
        let newer = fitting(events.clone(), Some(5), false, 3000);
        assert_eq!(
            (sequences(&newer), newer.next_sequence),
            (vec![1, 2], Some(3))
        );
        let one = fitting(events, None, true, 10);
        assert_eq!((sequences(&one), one.next_sequence), (vec![4], Some(3)));
    }

    #[tokio::test]
    async fn a_slow_reader_is_told_of_a_gap_instead_of_growing_the_buffer() {
        let buffer = Buffer::default();
        for at in 0..u64::from(MAX_PAGE_EVENTS) {
            buffer.push(false, &event(at, "x"));
        }
        let full = buffer.take().await;
        assert!(!full.gap);
        assert_eq!(full.events.len(), MAX_PAGE_EVENTS as usize);
        for at in 0..=u64::from(MAX_PAGE_EVENTS) {
            buffer.push(false, &event(at, "x"));
        }
        buffer.push(true, &event(9, "after"));
        let lost = buffer.take().await;
        assert!(lost.gap);
        assert_eq!(lost.events.len(), 1);
        buffer.push(false, &event(1, &"x".repeat(MAX_EVENTS_BYTES)));
        let large = buffer.take().await;
        assert!(large.gap && large.events.is_empty());
    }
}
