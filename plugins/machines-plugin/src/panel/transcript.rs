//! A session of a machine as Bcode draws sessions, with the transcript that its terminal interface
//! lends ([`bcode_plugin_sdk::tui::transcript`]).
use super::{events::Bridges, talk::Talk, watch::Watch};
use bcode_machines_ui::{Redraw, Said, Transcript, TranscriptState, is_same, models::MachineKey};
use bcode_plugin_sdk::tui::transcript::{
    ForeignTranscript, TranscriptHistoryFuture, TranscriptLender, TranscriptRequest,
    TranscriptSource, TranscriptUpdate,
};
use bcode_session_models::{SessionEvent, SessionHistoryQuery, SessionId};
use bmux_tui::{
    event::{Event, EventOutcome, MouseEventKind},
    paint::PaintCx,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// How many groups of updates wait for the panel to take them in.
const WAITING: usize = 16;
/// How much of what the user said is known here.
const MOST_SAID: usize = 32;
/// Between two looks whether to read again what could not be read.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });

/// A session of a machine.
#[derive(Clone)]
pub struct Elsewhere {
    pub bridges: Arc<Bridges>,
    pub watch: Arc<Watch>,
    pub machine: MachineKey,
    pub session: SessionId,
    pub reads: Arc<Mutex<Reads>>,
}

/// How reading what is recorded goes.
#[derive(Default)]
pub struct Reads {
    /// How often the user did something with the transcript.
    acts: u64,
    failed: Option<Failed>,
    /// The newest that the user said, by its place in the session, and when in milliseconds.
    said: BTreeMap<u64, (u64, String)>,
}

impl Reads {
    /// Where the user said this last.
    fn said(&self, text: &str) -> Option<Said> {
        let mut said = self.said.iter().rev();
        let (place, (at_ms, _)) = said.find(|(_, (_, said))| is_same(said, text))?;
        Some(Said {
            place: *place,
            at: Some(at_ms / 1000),
        })
    }

    /// Note what the user said with these events.
    fn note_said<'e>(&mut self, events: impl IntoIterator<Item = &'e SessionEvent>) {
        for event in events {
            if let Some(said) = Talk::said_in(event) {
                let at_ms = event.timestamp_ms;
                self.said.insert(event.sequence, (at_ms, said));
            }
        }
        while self.said.len() > MOST_SAID {
            self.said.pop_first();
        }
    }
}

/// The last read, which failed.
struct Failed {
    why: String,
    /// As of its beginning.
    since: Attention,
}

/// How often the user did something here, and how often the machine was looked at.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Attention {
    acts: u64,
    looks: u64,
}

impl Elsewhere {
    fn reads(&self) -> MutexGuard<'_, Reads> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn attention(&self) -> Attention {
        let looks = self.watch.looks(&self.machine);
        let acts = self.reads().acts;
        Attention { acts, looks }
    }

    /// Whether a read would only try again what failed, on a machine that is left alone. Every try
    /// could keep it awake.
    fn is_in_vain(&self) -> bool {
        let now = self.attention();
        let failed = self.reads().failed.as_ref().map(|failed| failed.since);
        failed == Some(now) && !self.watch.is_watched(&self.machine)
    }

    /// Why nothing could be read.
    fn problem(&self) -> Option<String> {
        self.reads().failed.as_ref().map(|one| one.why.clone())
    }
}

impl TranscriptSource for Elsewhere {
    fn history(&self, query: SessionHistoryQuery) -> TranscriptHistoryFuture {
        let from = self.clone();
        Box::pin(async move {
            while from.is_in_vain() {
                tokio::time::sleep(LOOK).await;
            }
            let since = from.attention();
            let (watch, machine) = (&from.watch, &from.machine);
            let page = from.bridges.page(watch, machine, from.session, query).await;
            let failed = page.as_ref().err().map(|why| Failed {
                why: why.clone(),
                since,
            });
            let mut reads = from.reads();
            reads.failed = failed;
            reads.note_said(page.iter().flat_map(|page| &page.events));
            drop(reads);
            page
        })
    }
}

/// A transcript of this session, which is not followed yet.
pub fn open(
    lender: &dyn TranscriptLender,
    of: Elsewhere,
    runtime: &tokio::runtime::Handle,
    redraw: impl Fn() -> Option<Redraw> + Send + Sync + 'static,
) -> Lent {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(redraw) = redraw() {
            redraw();
        }
    });
    let mut inner = lender.open(TranscriptRequest {
        session_id: of.session,
        source: Arc::new(of.clone()),
        runtime: runtime.clone(),
        wake: Arc::clone(&wake),
    });
    inner.set_followed(false);
    Lent {
        inner,
        of,
        runtime: runtime.clone(),
        wake,
        updates: None,
        told: Arc::new(Mutex::new(TranscriptState::Resting)),
        state: TranscriptState::Resting,
    }
}

/// A lent transcript with what happens in its session.
pub struct Lent {
    inner: Box<dyn ForeignTranscript>,
    of: Elsewhere,
    runtime: tokio::runtime::Handle,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Comes only while it is followed. That ends when this is dropped.
    updates: Option<mpsc::Receiver<Vec<TranscriptUpdate>>>,
    /// How it is followed now, and as the panel knows it.
    told: Arc<Mutex<TranscriptState>>,
    state: TranscriptState,
}

impl Lent {
    /// The user did something here, so what failed may be tried again.
    fn note_act(&self) {
        self.of.reads().acts += 1;
    }
}

impl Transcript for Lent {
    fn set_followed(&mut self, followed: bool) {
        self.updates = None;
        if !followed {
            return;
        }
        self.note_act();
        // It begins with a gap, so that whatever was missed is read. Until then what was told last
        // holds.
        let (sender, updates) = mpsc::channel(WAITING);
        self.updates = Some(updates);
        let (of, wake) = (self.of.clone(), Arc::clone(&self.wake));
        let told = Arc::new(Mutex::new(self.state.clone()));
        self.told = Arc::clone(&told);
        self.runtime.spawn(async move {
            let state = |state| {
                let mut told = told.lock().unwrap_or_else(PoisonError::into_inner);
                if *told != state {
                    *told = state;
                    drop(told);
                    wake();
                }
            };
            let (watch, key) = (&of.watch, &of.machine);
            let follow = (of.bridges).follow(watch, key, of.session, &sender, &state, &*wake);
            follow.await;
        });
    }

    fn state(&self) -> TranscriptState {
        self.state.clone()
    }

    fn poll(&mut self, now: Instant) -> bool {
        let mut all = Vec::new();
        // No more than what waits, so that a machine that tells much holds up no frame.
        for _ in 0..WAITING {
            let Some(Ok(updates)) = self.updates.as_mut().map(mpsc::Receiver::try_recv) else {
                break;
            };
            all.extend(updates);
        }
        let told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = told.clone();
        drop(told);
        if state == TranscriptState::Resting
            && let Some(why) = self.of.problem()
        {
            state = TranscriptState::Waiting(why);
        }
        let changed = state != self.state;
        if changed {
            (self.inner).set_followed(state == TranscriptState::Followed);
            self.state = state;
        }
        if !all.is_empty() {
            let recorded = all.iter().filter_map(|update| match update {
                TranscriptUpdate::Recorded(event) => Some(&**event),
                _ => None,
            });
            self.of.reads().note_said(recorded);
            self.inner.update(all, now);
        }
        self.inner.poll(now) || changed
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.inner.next_deadline()
    }

    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    fn said(&self, text: &str) -> Option<Said> {
        self.of.reads().said(text)
    }

    fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant) {
        self.inner.paint(cx, now);
    }

    fn event(&mut self, event: &Event, now: Instant) -> EventOutcome {
        let is_act = match event {
            Event::Mouse(mouse) => !matches!(mouse.kind, MouseEventKind::Move),
            Event::Key(_) | Event::Paste(_) => true,
            _ => false,
        };
        if is_act {
            self.note_act();
        }
        self.inner.event(event, now)
    }

    fn has_focus(&self) -> bool {
        self.inner.has_focus()
    }

    fn scroll(&mut self, rows: i64, now: Instant) {
        self.note_act();
        self.inner.scroll(rows, now);
    }

    fn scroll_to_start(&mut self, now: Instant) {
        self.note_act();
        self.inner.scroll_to_start(now);
    }

    fn scroll_to_end(&mut self, now: Instant) {
        self.note_act();
        self.inner.scroll_to_end(now);
    }

    fn take_notice(&mut self) -> Option<String> {
        self.inner.take_notice()
    }
}
