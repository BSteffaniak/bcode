//! Sessions of machines, followed by their own events.
//!
//! Each machine has one connection, with its session bridge (`bcode session-bridge`), however many
//! of its sessions are followed. It is there only while one of them is, and while the machine is
//! not left alone ([`Watch::is_watched`]). While nothing happens in a session, nothing is sent.
//!
//! What a machine sends is not trusted, and may be from another version of Bcode. Each event is
//! read by itself, and one that is not known here is passed over. How much waits here is bounded:
//! whoever does not keep up is told of a gap, and reads the newest again.
use super::{talk::brief, watch::Watch};
use crate::{
    channel::{Channel, Held},
    setup,
};
use bcode_machine_models::MachineState;
use bcode_machines_ui::{TranscriptState, models::MachineKey};
use bcode_plugin_sdk::tui::transcript::TranscriptUpdate;
use bcode_session_bridge::{
    BridgeClient, BridgeClientError, BridgeEvents,
    models::{BridgeEvent, FollowedEvent, MAX_PAGE_EVENTS, SESSION_EVENTS_PROTOCOL_VERSION},
};
use bcode_session_models::{
    SessionHistoryCursor, SessionHistoryDirection, SessionHistoryPage, SessionHistoryQuery,
    SessionId,
};
use std::{
    collections::{BTreeMap, VecDeque},
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicI32, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

/// How long a machine may take until its bridge answers.
const LIMIT: Duration = Duration::from_secs(45);
/// How long a machine may take for a page of what is recorded.
const PAGE_LIMIT: Duration = Duration::from_secs(60);
/// Pages with nothing but unknown events that are passed over at once.
const MOST_UNKNOWN_PAGES: usize = 64;
/// How many messages of the bridge wait for one that follows a session.
const WAITING: usize = 8;
/// How much that was told without a follower is remembered.
const MOST_EARLY: usize = 32;
/// The longest line that is read. An event is seldom longer than a small part of it.
const MOST_LINE: usize = 32 << 20;
/// How long a connection stays that was made to read a page, as another may be read soon.
const LINGER: Duration = Duration::from_secs(5);
/// How long it is known that the Bcode of a machine cannot tell its events.
const KNOWN: Duration = Duration::from_mins(1);
/// Between two looks whether a machine runs, or is left alone.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// Between two tries to connect, at first and at most.
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });
const RETRY_MOST: Duration = Duration::from_mins(1);

/// Why a machine cannot tell its events, after "Plain text:".
const TOO_OLD: &str = "its Bcode is too old";
const NOT_FOUND: &str = "no Bcode was found there";

/// Tells the status with which the bridge ended. Some ways to a machine do not pass that on.
const ENDED: &str = "@bridge ended ";

/// Why the events of a session do not come.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// Its Bcode cannot tell them, for this reason.
    Unable(String),
    /// They may come later.
    NotNow(String),
}

/// The connections to machines.
#[derive(Default)]
pub struct Bridges {
    machines: Mutex<BTreeMap<MachineKey, Arc<Place>>>,
}

/// Where the connection to one machine is, while somebody uses it.
#[derive(Default)]
struct Place(tokio::sync::Mutex<Known>);

#[derive(Default)]
struct Known {
    bridge: Weak<Bridge>,
    unable: Option<(String, Instant)>,
}

/// One connection. It ends with the last one who uses it.
struct Bridge {
    client: BridgeClient,
    followers: Arc<Mutex<Followers>>,
    reads: tokio::task::JoinHandle<()>,
    _held: Held,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.reads.abort();
    }
}

/// Who gets what is observed under which identifier.
#[derive(Default)]
struct Followers {
    by_id: BTreeMap<String, Follower>,
    /// What was told without a follower, as that may come before it is known under which
    /// identifier: that something happened, or why it ended.
    early: VecDeque<(String, Option<String>)>,
    /// The connection ended.
    closed: bool,
}

struct Follower {
    to: mpsc::Sender<Told>,
    /// Something was lost since the last message that got through.
    gap: bool,
}

/// What the bridge told about one observation.
enum Told {
    Events {
        gap: bool,
        events: Vec<FollowedEvent>,
    },
    Ended(String),
}

/// One session that is followed. Dropping it ends that.
struct Following {
    id: String,
    told: mpsc::Receiver<Told>,
    bridge: Arc<Bridge>,
}

impl Following {
    /// Whether something was lost behind all that was taken from here, once. Nothing may happen
    /// later that would tell it.
    fn lost_the_last(&self) -> bool {
        // Whoever fills the queue notes what is lost under the same lock.
        let mut followers = lock(&self.bridge.followers);
        let is_lost = self.told.is_empty()
            && (followers.by_id.get_mut(&self.id)).is_some_and(|one| std::mem::take(&mut one.gap));
        drop(followers);
        is_lost
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        lock(&self.bridge.followers).by_id.remove(&self.id);
        // The connection may go on for others, or for a while. This holds it no longer than that.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (bridge, id) = (Arc::clone(&self.bridge), std::mem::take(&mut self.id));
            runtime.spawn(async move {
                let stop = bridge.client.stop_observing(&id);
                let _ = tokio::time::timeout(LINGER, stop).await;
            });
        }
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Bridges {
    /// The connection to this machine, which is made when there is none. It wakes no machine.
    async fn to(&self, watch: &Watch, key: &MachineKey) -> Result<Arc<Bridge>, Refusal> {
        let place = Arc::clone(lock(&self.machines).entry(key.clone()).or_default());
        // Whoever comes meanwhile waits for the same connection.
        let mut known = place.0.lock().await;
        if let Some(bridge) = known.bridge.upgrade()
            && !lock(&bridge.followers).closed
        {
            return Ok(bridge);
        }
        if let Some((why, since)) = &known.unable
            && since.elapsed() < KNOWN
        {
            return Err(Refusal::Unable(why.clone()));
        }
        let opened = tokio::time::timeout(LIMIT, open(watch, key)).await;
        let opened =
            opened.unwrap_or_else(|_| Err(Refusal::NotNow("it does not answer".to_owned())));
        known.unable = match &opened {
            Err(Refusal::Unable(why)) => Some((why.clone(), Instant::now())),
            _ => None,
        };
        let bridge = Arc::new(opened?);
        known.bridge = Arc::downgrade(&bridge);
        drop(known);
        watch.note_answer(key);
        Ok(bridge)
    }

    /// Read a page of what is recorded, as soon as the machine runs.
    pub async fn page(
        &self,
        watch: &Watch,
        key: &MachineKey,
        session: SessionId,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, String> {
        while !watch.runs(key) {
            tokio::time::sleep(LOOK).await;
        }
        let bridge = match self.to(watch, key).await {
            Ok(bridge) => bridge,
            Err(Refusal::NotNow(why)) => return Err(why),
            // Whoever follows the session shows something else then.
            Err(Refusal::Unable(_)) => std::future::pending().await,
        };
        let page = tokio::time::timeout(PAGE_LIMIT, bridge.page(session, query)).await;
        tokio::spawn(async move {
            tokio::time::sleep(LINGER).await;
            drop(bridge);
        });
        page.unwrap_or_else(|_| Err("it does not answer".to_owned()))
    }

    /// Tell what happens in a session, until nobody listens or its machine turns out to be unable
    /// to. `state` hears each time how that goes. After updates `wake` is called.
    pub async fn follow(
        &self,
        watch: &Watch,
        key: &MachineKey,
        session: SessionId,
        updates: &mpsc::Sender<Vec<TranscriptUpdate>>,
        state: &(dyn Fn(TranscriptState) + Send + Sync),
        wake: &(dyn Fn() + Send + Sync),
    ) {
        let mut pause = RETRY;
        loop {
            // One that is left alone is connected to only to read what is recorded.
            while !watch.is_watched(key) {
                state(TranscriptState::Resting);
                tokio::select! {
                    () = updates.closed() => return,
                    () = tokio::time::sleep(LOOK) => {}
                }
            }
            let follow = async {
                let bridge = self.to(watch, key).await?;
                // This goes on when nobody waits any more. What it began ends with its result.
                let asks = tokio::spawn(bridge.follow(session));
                let ended = |_| Err(Refusal::NotNow("the connection ended".to_owned()));
                asks.await.unwrap_or_else(ended)
            };
            let following = tokio::select! {
                () = updates.closed() => return,
                following = follow => following,
            };
            let why = match following {
                Err(Refusal::Unable(why)) => return state(TranscriptState::Unable(why)),
                Err(Refusal::NotNow(why)) => why,
                Ok(mut following) => loop {
                    let told = tokio::select! {
                        () = updates.closed() => return,
                        told = following.told.recv() => told,
                        () = tokio::time::sleep(LOOK) => {
                            if watch.is_watched(key) {
                                continue;
                            }
                            break String::new();
                        }
                    };
                    match told {
                        Some(Told::Events { gap, events }) => {
                            state(TranscriptState::Followed);
                            pause = RETRY;
                            let mut news = news(session, gap, events);
                            if following.lost_the_last() {
                                news.push(TranscriptUpdate::Gap);
                            }
                            if !news.is_empty() {
                                if updates.send(news).await.is_err() {
                                    return;
                                }
                                wake();
                            }
                        }
                        Some(Told::Ended(why)) => break brief(&why, 300),
                        None => break "the connection ended".to_owned(),
                    }
                },
            };
            if why.is_empty() {
                continue;
            }
            state(TranscriptState::Waiting(why));
            tokio::select! {
                () = updates.closed() => return,
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(RETRY_MOST);
        }
    }
}

/// What this Bcode knows of what happened.
fn news(session: SessionId, gap: bool, events: Vec<FollowedEvent>) -> Vec<TranscriptUpdate> {
    let events = events
        .into_iter()
        .filter_map(|FollowedEvent { live, event }| {
            if live {
                let event = Box::new(serde_json::from_value(event).ok()?);
                Some(TranscriptUpdate::Live(event))
            } else {
                let event = Box::new(serde_json::from_value(event).ok()?);
                Some(TranscriptUpdate::Recorded(event))
            }
        });
    let events = events.filter(|update| match update {
        TranscriptUpdate::Recorded(event) => event.session_id == session,
        TranscriptUpdate::Live(event) => event.session_id == session,
        TranscriptUpdate::Gap => false,
    });
    gap.then_some(TranscriptUpdate::Gap)
        .into_iter()
        .chain(events)
        .collect()
}

impl Bridge {
    async fn follow(self: Arc<Self>, session: SessionId) -> Result<Following, Refusal> {
        let session = session.to_string();
        let asked = tokio::time::timeout(LIMIT, self.client.follow_events(&session)).await;
        let Ok(id) = asked else {
            // Nobody could end what it may still begin, so nobody else shall use this connection.
            lock(&self.followers).closed = true;
            return Err(Refusal::NotNow("it does not answer".to_owned()));
        };
        let id = id.map_err(|error| Refusal::NotNow(brief(&error.to_string(), 300)))?;
        let (to, told) = mpsc::channel(WAITING);
        let mut followers = lock(&self.followers);
        if followers.closed {
            return Err(Refusal::NotNow("the connection ended".to_owned()));
        }
        let mut early = followers.early.iter().filter(|(early, _)| *early == id);
        if early.clone().next().is_some() {
            let gap = Told::Events {
                gap: true,
                events: Vec::new(),
            };
            let _ = to.try_send(gap);
        }
        if let Some(why) = early.find_map(|(_, why)| why.clone()) {
            let _ = to.try_send(Told::Ended(why));
        } else {
            followers
                .by_id
                .insert(id.clone(), Follower { to, gap: false });
        }
        drop(followers);
        Ok(Following {
            id,
            told,
            bridge: self,
        })
    }

    /// A page of the events that are known here.
    async fn page(
        &self,
        session: SessionId,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, String> {
        let backward = query.direction == SessionHistoryDirection::Backward;
        let limit = u32::try_from(query.limit)
            .map_or(MAX_PAGE_EVENTS, |limit| limit.clamp(1, MAX_PAGE_EVENTS));
        let mut from = query.cursor.map(|cursor| cursor.sequence);
        for _ in 0..MOST_UNKNOWN_PAGES {
            let page = self
                .client
                .event_page(&session.to_string(), from, backward, limit)
                .await
                .map_err(|error| brief(&error.to_string(), 300))?;
            let events: Vec<_> = news(session, false, recorded(page.events))
                .into_iter()
                .filter_map(|update| match update {
                    TranscriptUpdate::Recorded(event) => Some(*event),
                    _ => None,
                })
                .collect();
            if events.is_empty() && page.next_sequence.is_some() {
                if page.next_sequence == from {
                    break;
                }
                from = page.next_sequence;
                continue;
            }
            return Ok(SessionHistoryPage {
                session_id: session,
                events,
                compatibility_issues: Vec::new(),
                next_cursor: (page.next_sequence).map(|sequence| SessionHistoryCursor { sequence }),
                has_more: page.next_sequence.is_some(),
            });
        }
        Err("nothing of it is known to this Bcode".to_owned())
    }
}

fn recorded(events: Vec<serde_json::Value>) -> Vec<FollowedEvent> {
    let events = events.into_iter();
    events
        .map(|event| FollowedEvent { live: false, event })
        .collect()
}

/// Start the bridge of a machine that runs.
async fn open(watch: &Watch, key: &MachineKey) -> Result<Bridge, Refusal> {
    let way = watch.way_now(key).await.map_err(Refusal::NotNow)?;
    if way.machine.state != MachineState::Running {
        return Err(Refusal::NotNow("it does not run now".to_owned()));
    }
    let provider = way.provider().await.map_err(Refusal::NotNow)?;
    let reach = provider.reach(&way.machine.id, false).await;
    let reach = reach.map_err(Refusal::NotNow)?;
    let command = format!("bcode session-bridge --stdio; printf '\\n{ENDED}%s\\n' \"$?\"");
    let (stdin, stdout, held) =
        Channel::stream(&reach, &setup::login(&command)).map_err(Refusal::NotNow)?;
    let status = Arc::new(AtomicI32::new(-1));
    let output = Output {
        inner: stdout,
        line: 0,
        begin: Vec::new(),
        status: Arc::clone(&status),
    };
    let versions = bcode_session_bridge::models::VersionRange::supported();
    let connected = BridgeClient::connect(output, stdin, "bcode-machines", versions).await;
    let (client, events) = match connected {
        Ok(connected) => connected,
        Err(error) => return Err(refused(&error, status.load(Ordering::Relaxed), held).await),
    };
    if client.hello().version < SESSION_EVENTS_PROTOCOL_VERSION {
        return Err(Refusal::Unable(TOO_OLD.to_owned()));
    }
    let followers = Arc::<Mutex<Followers>>::default();
    let reads = tokio::spawn(read(events, Arc::clone(&followers)));
    Ok(Bridge {
        client,
        followers,
        reads,
        _held: held,
    })
}

/// Why there is no connection with the bridge, which ended with this status if that is known.
async fn refused(error: &BridgeClientError, status: i32, held: Held) -> Refusal {
    match status {
        // A Bcode that does not know the bridge calls it wrong usage.
        2 => return Refusal::Unable(TOO_OLD.to_owned()),
        // A shell found no such program.
        127 => return Refusal::Unable(NOT_FOUND.to_owned()),
        _ => {}
    }
    if error.code() == Some("version_mismatch") {
        return Refusal::Unable("its Bcode and this one are too far apart".to_owned());
    }
    let words = held.last_words().await;
    let words = words.unwrap_or_else(|| error.to_string());
    Refusal::NotNow(brief(&words, 300))
}

/// Bring what the bridge tells to those that follow it, waiting for none of them.
async fn read(mut events: BridgeEvents, followers: Arc<Mutex<Followers>>) {
    while let Some(event) = events.recv().await {
        let (id, told) = match event {
            BridgeEvent::SessionEvents {
                observation_id,
                gap,
                events,
            } => (observation_id, Told::Events { gap, events }),
            BridgeEvent::ObservationEnded {
                observation_id,
                reason,
                ..
            } => (observation_id, Told::Ended(reason)),
            _ => continue,
        };
        let mut followers = lock(&followers);
        let Some(follower) = followers.by_id.get_mut(&id) else {
            // Nobody follows it any more, or not yet.
            let why = match told {
                Told::Events { .. } => None,
                Told::Ended(why) => Some(why),
            };
            followers.early.push_back((id, why));
            let beyond = followers.early.len().saturating_sub(MOST_EARLY);
            followers.early.drain(..beyond);
            continue;
        };
        let told = match told {
            Told::Events { gap, events } => Told::Events {
                gap: gap || follower.gap,
                events,
            },
            ended @ Told::Ended(_) => {
                follower.gap = true;
                let to = follower.to.clone();
                followers.by_id.remove(&id);
                // Whoever has no room for it finds the channel closed.
                let _ = to.try_send(ended);
                continue;
            }
        };
        follower.gap = follower.to.try_send(told).is_err();
        drop(followers);
    }
    let mut followers = lock(&followers);
    followers.closed = true;
    followers.by_id.clear();
}

/// What a machine prints, as long as its lines have an end. It notes how the bridge ended.
struct Output<R> {
    inner: R,
    /// Bytes of the line so far.
    line: usize,
    /// How the line begins.
    begin: Vec<u8>,
    status: Arc<AtomicI32>,
}

impl<R> Output<R> {
    /// Look at what was read. Returns whether to read on.
    fn see(&mut self, bytes: &[u8]) -> bool {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.line += part.len();
            let room = (ENDED.len() + 8).saturating_sub(self.begin.len());
            self.begin.extend_from_slice(&part[..part.len().min(room)]);
            if self.line > MOST_LINE {
                return false;
            }
            if part.ends_with(b"\n") {
                let line = String::from_utf8_lossy(&self.begin);
                let status = line.strip_prefix(ENDED);
                if let Some(status) = status.and_then(|status| status.trim().parse().ok()) {
                    self.status.store(status, Ordering::Relaxed);
                }
                self.line = 0;
                self.begin.clear();
            }
        }
        true
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Output<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        std::task::ready!(Pin::new(&mut self.inner).poll_read(cx, buffer))?;
        if self.see(&buffer.filled()[before..]) {
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(std::io::Error::other("a line without an end")))
        }
    }
}

#[cfg(all(test, unix))]
#[path = "events_tests.rs"]
mod tests;
