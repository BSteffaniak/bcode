//! One host's live page work: queued input, the running job, and tick scheduling.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use bcode_page_models::PageRef;
use bmux_html::models::InputEvent;

use super::{LiveTarget, LiveWork, MAX_QUEUED_EVENTS, MIN_TICK_INTERVAL, is_live};
use crate::PageLayoutWorker;

/// Most remembered script classifications.
const MAX_SCRIPTED_KEYS: usize = 64;

/// Whether `event` is a pointer move.
const fn is_move(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Pointer {
            action: bmux_html::models::PointerAction::Move,
            ..
        }
    )
}

/// Where a host shows a page now.
#[derive(Debug, Clone)]
pub struct LiveSlot {
    /// The page.
    pub page: Arc<PageRef>,
    /// Width it lays out at.
    pub width: u16,
    /// Identity of the rendering shown there.
    pub source_key: String,
}

/// What a host knows about one of its keys when a job starts.
#[derive(Debug, Clone)]
pub enum SlotLookup {
    /// The page shows there.
    Ready(LiveSlot),
    /// Its layout is being replaced: input waits for the next start.
    Waiting,
    /// It no longer shows: its input is dropped.
    Gone,
}

/// Live page work of one host, whose pages are named by keys `K` (module documentation).
#[derive(Debug)]
pub struct LiveScheduler<K> {
    /// User input not yet handed to a job, per page.
    queue: Vec<(K, InputEvent)>,
    /// The running job.
    in_flight: Option<u64>,
    next_id: u64,
    /// Started jobs not yet handed to the runtime.
    work: Vec<LiveWork<K>>,
    /// Earliest time a visible scripted page needs a tick.
    wake: Option<Instant>,
    /// Visible scripted pages need a tick now (their wake passed, or they became visible).
    tick_due: bool,
    /// Scripted pages visible at the last reconcile.
    visible: BTreeSet<K>,
    /// Whether a rendering's page runs scripts, by render key (bounded).
    scripted: BTreeMap<String, bool>,
}

impl<K> Default for LiveScheduler<K> {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            in_flight: None,
            next_id: 0,
            work: Vec::new(),
            wake: None,
            tick_due: false,
            visible: BTreeSet::new(),
            scripted: BTreeMap::new(),
        }
    }
}

impl<K: Clone + Ord + Send + 'static> LiveScheduler<K> {
    /// Whether `page` runs scripts under `scripts` (`[page] js`), cached per rendering: the
    /// cache does not distinguish values of `scripts`.
    pub fn scripted(&mut self, scripts: bool, page: &PageRef) -> bool {
        let key = page.render_key();
        if let Some(scripted) = self.scripted.get(&key) {
            return *scripted;
        }
        let scripted = is_live(scripts, page, None);
        if self.scripted.len() >= MAX_SCRIPTED_KEYS {
            self.scripted.clear();
        }
        self.scripted.insert(key, scripted);
        scripted
    }

    /// Queue user input for page `key` (the oldest input is dropped beyond
    /// [`MAX_QUEUED_EVENTS`]). A pointer move replaces a move queued last for the same page,
    /// so hovering and dragging never queue more than the latest position. The host then calls
    /// [`Self::start`].
    pub fn queue(&mut self, key: K, event: InputEvent) {
        if is_move(&event)
            && let Some((last_key, last)) = self.queue.last_mut()
            && *last_key == key
            && is_move(last)
        {
            *last = event;
            return;
        }
        if self.queue.len() >= MAX_QUEUED_EVENTS {
            self.queue.remove(0);
        }
        self.queue.push((key, event));
    }

    /// Forget queued input.
    pub fn clear_queue(&mut self) {
        self.queue.clear();
    }

    /// The scripted pages now visible: pages that became visible get a tick, and nothing ticks
    /// while none is visible. The host then calls [`Self::start`].
    pub fn set_visible(&mut self, visible: BTreeSet<K>) {
        if visible.iter().any(|key| !self.visible.contains(key)) {
            self.tick_due = true;
        }
        if visible.is_empty() {
            // Offscreen pages are suspended.
            self.wake = None;
            self.tick_due = false;
        }
        self.visible = visible;
    }

    /// Scripted pages visible at the last [`Self::set_visible`].
    #[must_use]
    pub const fn visible(&self) -> &BTreeSet<K> {
        &self.visible
    }

    /// Start a job for queued input, or else for due ticks of the visible pages, when none
    /// runs. `lookup` says where each page shows now. Without a `worker`, queued input is
    /// dropped.
    pub fn start(
        &mut self,
        worker: Option<&PageLayoutWorker>,
        mut lookup: impl FnMut(&K) -> SlotLookup,
        dark: bool,
        graphics: bool,
    ) {
        if self.in_flight.is_some() {
            return;
        }
        let Some(worker) = worker else {
            self.queue.clear();
            return;
        };
        let mut targets: Vec<LiveTarget<K>> = Vec::new();
        let mut waiting: Vec<(K, InputEvent)> = Vec::new();
        for (key, event) in std::mem::take(&mut self.queue) {
            if waiting.iter().any(|(waiting, _)| *waiting == key) {
                // Keep a page's input in order behind input still waiting for its layout.
                waiting.push((key, event));
                continue;
            }
            if let Some(target) = targets.iter_mut().find(|target| target.key == key) {
                target.events.push(event);
                continue;
            }
            match lookup(&key) {
                SlotLookup::Ready(slot) => targets.push(LiveTarget {
                    key,
                    source_key: slot.source_key,
                    page: slot.page,
                    width: slot.width,
                    events: vec![event],
                    tick: false,
                }),
                SlotLookup::Waiting => waiting.push((key, event)),
                SlotLookup::Gone => {}
            }
        }
        self.queue = waiting;
        // Input goes first: ticks wait for a job without input, so typing never waits behind
        // the frames of other pages.
        if targets.is_empty() && std::mem::take(&mut self.tick_due) {
            for key in self.visible.clone() {
                if let SlotLookup::Ready(slot) = lookup(&key) {
                    targets.push(LiveTarget {
                        key,
                        source_key: slot.source_key,
                        page: slot.page,
                        width: slot.width,
                        events: Vec::new(),
                        tick: true,
                    });
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.in_flight = Some(id);
        self.work
            .push(LiveWork::new(id, worker.clone(), targets, dark, graphics));
    }

    /// Started jobs not yet handed to the runtime (at most one runs at a time).
    pub fn drain_work(&mut self) -> Vec<LiveWork<K>> {
        std::mem::take(&mut self.work)
    }

    /// Whether a job runs.
    #[must_use]
    pub const fn running(&self) -> bool {
        self.in_flight.is_some()
    }

    /// When the visible scripted pages next need a tick, unless a job is running (its
    /// completion schedules the next one).
    #[must_use]
    pub const fn tick_deadline(&self) -> Option<Instant> {
        if self.in_flight.is_some() {
            return None;
        }
        self.wake
    }

    /// The tick deadline passed: the visible scripted pages tick at the next
    /// [`Self::start`].
    pub const fn tick_now(&mut self) {
        self.wake = None;
        self.tick_due = true;
    }

    /// Job `id` finished; returns whether it is the running job (a late or replaced job's
    /// outcomes are ignored).
    pub fn finish(&mut self, id: u64) -> bool {
        if self.in_flight != Some(id) {
            return false;
        }
        self.in_flight = None;
        true
    }

    /// After a finished job, schedule the next tick: `wake` is the earliest wake of the
    /// visible pages it worked on, `ticked` whether it ticked them (then `wake` replaces the
    /// earlier deadline), never sooner than [`MIN_TICK_INTERVAL`] after `at`.
    pub fn schedule(&mut self, ticked: bool, wake: Option<Instant>, at: Instant) {
        let floor = at + MIN_TICK_INTERVAL;
        let wake = wake.map(|wake| wake.max(floor));
        self.wake = if ticked {
            wake
        } else {
            match (self.wake, wake) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        };
        if self.visible.is_empty() {
            self.wake = None;
        }
    }
}

/// The earlier of two wakes.
#[must_use]
pub fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use bmux_html::models::{CellPoint, InputEvent, Modifiers, PointerAction, PointerButton};

    use super::LiveScheduler;

    fn pointer(action: PointerAction, col: u32) -> InputEvent {
        InputEvent::Pointer {
            action,
            point: CellPoint::new(col, 0),
            button: PointerButton::Primary,
            modifiers: Modifiers::default(),
        }
    }

    #[test]
    fn pointer_moves_keep_only_the_latest_position_per_page() {
        let mut scheduler = LiveScheduler::<u8>::default();
        scheduler.queue(1, pointer(PointerAction::Down, 0));
        for col in 1..50 {
            scheduler.queue(1, pointer(PointerAction::Move, col));
        }
        scheduler.queue(2, pointer(PointerAction::Move, 7));
        scheduler.queue(1, pointer(PointerAction::Move, 60));
        scheduler.queue(1, pointer(PointerAction::Up, 61));
        let queued: Vec<_> = scheduler
            .queue
            .iter()
            .map(|(key, event)| (*key, event.clone()))
            .collect();
        assert_eq!(
            queued,
            vec![
                (1, pointer(PointerAction::Down, 0)),
                (1, pointer(PointerAction::Move, 49)),
                (2, pointer(PointerAction::Move, 7)),
                (1, pointer(PointerAction::Move, 60)),
                (1, pointer(PointerAction::Up, 61)),
            ]
        );
    }
}
