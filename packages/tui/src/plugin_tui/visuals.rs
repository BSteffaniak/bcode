//! Transcript cards of dynamically loaded frontends.
//!
//! A visual adapter in this program renders a card at once. One of a loaded frontend does it on
//! a thread of its own: the transcript leaves the payload here, shows what it has and goes on,
//! and [`super::PluginTuiPresentation::frontend_ready`] tells it of each answer. Nothing else
//! the frontend does shares that thread, so a slow card delays only the plugin's other cards.
//!
//! What a card shows while its newest payload is rendered is its last answer, cut to the width
//! that is asked for. That holds from a request's draft to its result, which are one transcript
//! item. A card without any answer shows one row, always the same.
//!
//! A payload that a newer one of its card replaced before its turn is not rendered. Answers to
//! payloads that were replaced meanwhile are shown, so that fast output is seen to move.
//!
//! A card that the frontend fails to render keeps the host's own presentation. A frontend that
//! takes too long, or fails [`MAX_FAILURES`] times in a row, renders no more.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash as _, Hasher as _};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bcode_plugin_sdk::definition::ProductExtensions;
use bcode_plugin_sdk::tui::portable::{self as wire, RenderedVisual, VisualRequest};
use bcode_plugin_sdk::tui::{
    PluginTuiArtifactReferences, PluginTuiHost, PluginTuiVisual, PluginTuiVisualRenderContext,
    keymap::KeymapAction,
};
use bmux_tui::text::Line;
use tokio::sync::{Notify, oneshot};

/// How long one card may take.
const RENDER_LIMIT: Duration = Duration::from_secs(5);
/// Failures in a row after which a frontend renders no more.
const MAX_FAILURES: u32 = 4;
/// Most payloads that wait. The cards of those left out ask again later.
const MAX_WAITING: usize = 64;
/// Most cards whose answers are kept.
const MAX_CARDS: usize = 1024;
/// Most memory that kept answers take, about.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// What a loaded frontend shows for a card.
#[derive(Debug)]
pub enum RemoteCard {
    /// The adapter's answer, or its last one while a newer payload is rendered.
    Shown(Box<PluginTuiVisual>),
    /// No answer yet.
    Placeholder,
    /// Nothing: the next route shows the card.
    Declined,
}

/// The visual adapters of one loaded frontend.
pub struct RemoteVisuals {
    adapters: BTreeMap<String, Vec<PluginTuiArtifactReferences>>,
    actions: Vec<KeymapAction>,
    cards: Arc<Cards>,
}

impl RemoteVisuals {
    /// Start rendering the cards of `adapters`. `actions` are those whose shortcuts cards name.
    /// `ready` is called after each answer.
    ///
    /// # Errors
    /// Fails if the thread cannot start.
    pub(super) fn start(
        owner: ProductExtensions,
        plugin_id: String,
        adapters: BTreeMap<String, Vec<PluginTuiArtifactReferences>>,
        actions: Vec<KeymapAction>,
        ready: impl Fn() + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> std::io::Result<Self> {
        let invoking = runtime.clone();
        let render = move |request: Arc<VisualRequest>| {
            let answer = invoking.block_on(super::dynamic::invoke(
                &owner,
                wire::Request::RenderVisual(request),
            ))?;
            match answer {
                wire::Response::Visual(shown) => Ok(shown),
                _ => Err("frontend visual response mismatch".to_owned()),
            }
        };
        Ok(Self {
            adapters,
            actions,
            cards: Cards::start(plugin_id, RENDER_LIMIT, render, ready, runtime)?,
        })
    }

    /// Whether the frontend has the adapter and still renders.
    pub(super) fn has(&self, adapter: &str) -> bool {
        self.adapters.contains_key(adapter) && !self.cards.is_stopped()
    }

    /// What `card` of `invocation` shows for `payload`. Asks the frontend if it was not asked
    /// yet; [`Self::take_answered`] names the invocation once it answered.
    pub(super) fn show(
        &self,
        card: &str,
        invocation: &str,
        (adapter, schema): (&str, &str),
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
        host: Option<&dyn PluginTuiHost>,
    ) -> RemoteCard {
        self.cards.show(
            card,
            invocation,
            VisualRequest {
                adapter: adapter.to_owned(),
                schema: schema.to_owned(),
                payload: Arc::new(payload.clone()),
                context: context.clone(),
                bindings: host.map_or_else(wire::Bindings::default, |host| {
                    super::dynamic::capture_bindings(host, &self.actions, None)
                }),
            },
        )
    }

    /// The invocations whose cards changed since the last call.
    pub(super) fn take_answered(&self) -> BTreeSet<String> {
        self.cards.take_answered()
    }

    /// Whether the frontend answered for everything that it was asked.
    #[cfg(test)]
    pub(super) fn is_settled(&self) -> bool {
        self.cards
            .state
            .lock()
            .is_ok_and(|state| state.is_settled())
    }

    /// What the adapters keep changed: every card is out of date.
    pub(super) fn invalidate(&self) {
        if let Ok(mut state) = self.cards.state.lock() {
            state.epoch += 1;
        }
    }
}

impl Drop for RemoteVisuals {
    fn drop(&mut self) {
        if let Ok(mut state) = self.cards.state.lock() {
            state.stopped = true;
        }
        self.cards.wake.notify_one();
    }
}

/// The cards of one frontend, and the queue to its thread.
struct Cards {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    cards: BTreeMap<String, Card>,
    /// Cards with a payload that waits, the newest last.
    waiting: VecDeque<String>,
    /// The next one is taken from the old end, so that a busy card does not hold up the rest.
    oldest_next: bool,
    /// Invocations whose payloads had no room to wait. Only their names, and each is one that the
    /// transcript holds.
    left_out: BTreeSet<String>,
    /// Invocations whose cards changed since the host last looked.
    answered: BTreeSet<String>,
    /// Counts the changes of what the adapters keep.
    epoch: u64,
    /// Counts uses of cards.
    clock: u64,
    bytes: usize,
    failures: u32,
    warned: bool,
    /// The card whose payload is with the frontend.
    rendering: Option<String>,
    stopped: bool,
}

#[derive(Default)]
struct Card {
    invocation: String,
    used: u64,
    /// The payload that the frontend was last asked for.
    asked: Option<Asked>,
    /// That payload, while it waits.
    wanted: Option<Arc<VisualRequest>>,
    shown: Option<Shown>,
    /// The adapter that failed on this card.
    failed: Option<String>,
}

/// Tells one request from another without its payload.
#[derive(PartialEq, Eq)]
struct Asked {
    epoch: u64,
    payload: u64,
    /// The request with an empty payload.
    request: VisualRequest,
}

impl Asked {
    fn new(request: &VisualRequest, epoch: u64) -> Self {
        let mut payload = std::hash::DefaultHasher::new();
        request.payload.hash(&mut payload);
        Self {
            epoch,
            payload: payload.finish(),
            request: VisualRequest {
                payload: Arc::default(),
                ..request.clone()
            },
        }
    }
}

struct Shown {
    width: u16,
    /// `None` if the adapter does not show such a payload.
    visual: Option<PluginTuiVisual>,
    bytes: usize,
}

type Rendered = Result<Option<Box<RenderedVisual>>, String>;

impl Cards {
    /// Render waiting payloads with `render`, one at a time, on a thread of their own. Each may
    /// take `limit`.
    fn start(
        plugin_id: String,
        limit: Duration,
        render: impl Fn(Arc<VisualRequest>) -> Rendered + Send + 'static,
        ready: impl Fn() + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> std::io::Result<Arc<Self>> {
        let (work, jobs) = mpsc::channel::<(Arc<VisualRequest>, oneshot::Sender<Rendered>)>();
        // Not one of the runtime's threads: an adapter that never returns would keep the
        // runtime from shutting down.
        std::thread::Builder::new()
            .name("bcode-tui-cards".to_owned())
            .spawn(move || {
                for (request, answer) in jobs {
                    let _ = answer.send(render(request));
                }
            })?;
        let cards = Arc::new(Self {
            state: Mutex::default(),
            wake: Notify::new(),
        });
        let serving = Arc::clone(&cards);
        runtime.spawn(async move {
            while let Some((card, request)) = serving.next().await {
                let asked = (request.adapter.clone(), request.context.width());
                let (answer, rendered) = oneshot::channel();
                let sent = work.send((request, answer)).is_ok();
                match tokio::time::timeout(limit, rendered).await {
                    Ok(Ok(rendered)) if sent => serving.answer(&plugin_id, &card, asked, rendered),
                    Ok(_) => serving.stop(&plugin_id, "its thread ended"),
                    Err(_) => serving.stop(&plugin_id, "a card took too long"),
                }
                ready();
            }
        });
        Ok(cards)
    }

    fn is_stopped(&self) -> bool {
        self.state.lock().map_or(true, |state| state.stopped)
    }

    fn show(&self, card: &str, invocation: &str, request: VisualRequest) -> RemoteCard {
        let Ok(mut state) = self.state.lock() else {
            return RemoteCard::Declined;
        };
        if state.stopped {
            return RemoteCard::Declined;
        }
        let state = &mut *state;
        state.clock += 1;
        let entry = state.cards.entry(card.to_owned()).or_default();
        entry.used = state.clock;
        if entry.invocation != invocation {
            invocation.clone_into(&mut entry.invocation);
        }
        if entry.failed.as_ref() == Some(&request.adapter) {
            return RemoteCard::Declined;
        }
        let width = request.context.width();
        let asked = Asked::new(&request, state.epoch);
        if entry.asked.as_ref() != Some(&asked) {
            entry.asked = Some(asked);
            entry.wanted = Some(Arc::new(request));
        }
        let card_shows = match &entry.shown {
            None => RemoteCard::Placeholder,
            Some(Shown { visual: None, .. }) => RemoteCard::Declined,
            Some(Shown {
                visual: Some(visual),
                width: shown,
                ..
            }) => {
                let mut visual = visual.clone();
                if *shown > width {
                    clip(&mut visual, width);
                }
                RemoteCard::Shown(Box::new(visual))
            }
        };
        if entry.wanted.is_some() {
            state.wait(card);
            self.wake.notify_one();
        }
        card_shows
    }

    /// The next payload to render, or `None` once there will be none.
    async fn next(&self) -> Option<(String, Arc<VisualRequest>)> {
        loop {
            {
                let mut state = self.state.lock().ok()?;
                if state.stopped {
                    return None;
                }
                if let Some(next) = state.take_waiting() {
                    return Some(next);
                }
            }
            self.wake.notified().await;
        }
    }

    fn answer(&self, plugin_id: &str, card: &str, asked: (String, u16), rendered: Rendered) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let warned = state.warned;
        let error = state.answer(card, asked, rendered);
        let failures = state.failures;
        drop(state);
        if failures >= MAX_FAILURES {
            self.stop(plugin_id, "it failed repeatedly");
        } else if let Some(error) = error
            && !warned
        {
            tracing::warn!("the frontend of plugin '{plugin_id}' failed to show a card: {error}");
        }
    }

    /// Render no more, and say why.
    fn stop(&self, plugin_id: &str, reason: &str) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if std::mem::replace(&mut state.stopped, true) {
            return;
        }
        let state = &mut *state;
        state.answered.append(&mut state.left_out);
        let cards = std::mem::take(&mut state.cards);
        state
            .answered
            .extend(cards.into_values().map(|card| card.invocation));
        state.waiting.clear();
        tracing::warn!("the frontend of plugin '{plugin_id}' shows no more cards: {reason}");
    }

    fn take_answered(&self) -> BTreeSet<String> {
        self.state.lock().map_or_else(
            |_| BTreeSet::new(),
            |mut state| std::mem::take(&mut state.answered),
        )
    }
}

impl State {
    #[cfg(test)]
    fn is_settled(&self) -> bool {
        self.stopped
            || self.rendering.is_none()
                && self.waiting.is_empty()
                && self.answered.is_empty()
                && self.left_out.is_empty()
    }

    /// Let `card` wait as the newest one.
    fn wait(&mut self, card: &str) {
        self.waiting.retain(|waiting| waiting != card);
        self.waiting.push_back(card.to_owned());
        if self.waiting.len() > MAX_WAITING
            && let Some(oldest) = self.waiting.pop_front()
            && let Some(entry) = self.cards.get_mut(&oldest)
        {
            entry.wanted = None;
            entry.asked = None;
            self.left_out.insert(entry.invocation.clone());
        }
    }

    fn take_waiting(&mut self) -> Option<(String, Arc<VisualRequest>)> {
        loop {
            let oldest = self.oldest_next;
            self.oldest_next = !oldest;
            let card = if oldest {
                self.waiting.pop_front()
            } else {
                self.waiting.pop_back()
            }?;
            if let Some(request) = self
                .cards
                .get_mut(&card)
                .and_then(|entry| entry.wanted.take())
            {
                self.rendering = Some(card.clone());
                return Some((card, request));
            }
        }
    }

    /// Keep what the frontend's `adapter` answered for `card` at `width`. Returns the error of
    /// a failed one.
    fn answer(
        &mut self,
        card: &str,
        (adapter, width): (String, u16),
        rendered: Rendered,
    ) -> Option<String> {
        self.rendering = None;
        let mut failed = None;
        if let Some(entry) = self.cards.get_mut(card) {
            self.bytes -= entry.shown.take().map_or(0, |shown| shown.bytes);
            match rendered {
                Ok(visual) => {
                    self.failures = 0;
                    let visual = visual.map(|rendered| rendered.visual);
                    let bytes = visual.as_ref().map_or(0, visual_bytes);
                    self.bytes += bytes;
                    entry.shown = Some(Shown {
                        width,
                        visual,
                        bytes,
                    });
                }
                Err(error) => {
                    self.failures += 1;
                    self.warned = true;
                    if entry
                        .wanted
                        .as_ref()
                        .is_some_and(|wanted| wanted.adapter == adapter)
                    {
                        entry.wanted = None;
                    }
                    entry.failed = Some(adapter);
                    failed = Some(error);
                }
            }
            self.answered.insert(entry.invocation.clone());
        }
        // There is room again for some of those that had none.
        if self.waiting.len() < MAX_WAITING / 2 {
            for _ in 0..MAX_WAITING / 2 {
                let Some(invocation) = self.left_out.pop_first() else {
                    break;
                };
                self.answered.insert(invocation);
            }
        }
        self.forget(card);
        failed
    }

    /// Forget the answers used longest ago, but not that of `keep`, until the rest is within
    /// its bounds. Their cards stay as the transcript has them.
    fn forget(&mut self, keep: &str) {
        while self.cards.len() > MAX_CARDS || self.bytes > MAX_BYTES {
            let Some(oldest) = self
                .cards
                .iter()
                .filter(|(id, entry)| *id != keep && entry.wanted.is_none())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| id.clone())
            else {
                return;
            };
            if let Some(Card {
                shown: Some(shown), ..
            }) = self.cards.remove(&oldest)
            {
                self.bytes -= shown.bytes;
            }
        }
    }
}

/// Cut a visual that was rendered wider to `width`, until it is rendered anew.
fn clip(visual: &mut PluginTuiVisual, width: u16) {
    let columns = usize::from(width);
    let cut = |rows: &mut Vec<Line>| {
        for row in rows {
            if row.width() > columns {
                *row = row.viewport(0, columns);
            }
        }
    };
    cut(&mut visual.projection.rows);
    for section in &mut visual.tool.sections {
        cut(&mut section.rows);
    }
    visual.projection.selection.retain_mut(|(_, row)| {
        row.cells
            .retain(|cell| u32::from(cell.column) + u32::from(cell.width) <= u32::from(width));
        row.is_valid()
    });
}

/// About how much memory `visual` takes.
fn visual_bytes(visual: &PluginTuiVisual) -> usize {
    use bcode_plugin_sdk::tui::PluginTuiSelectionCell;
    use bmux_tui::text::Span;
    let rows = |rows: &[Line]| {
        rows.iter()
            .map(|row| {
                size_of::<Line>()
                    + row
                        .spans
                        .iter()
                        .map(|span| size_of::<Span>() + span.content.len())
                        .sum::<usize>()
            })
            .sum::<usize>()
    };
    let selection = visual.projection.selection.iter().map(|(_, row)| {
        row.identity.len() + row.text.len() + row.cells.len() * size_of::<PluginTuiSelectionCell>()
    });
    size_of::<PluginTuiVisual>()
        + rows(&visual.projection.rows)
        + selection.sum::<usize>()
        + visual
            .tool
            .sections
            .iter()
            .map(|section| rows(&section.rows))
            .sum::<usize>()
        + visual
            .page
            .as_ref()
            .and_then(|page| page.html.as_ref())
            .map_or(0, String::len)
}

#[cfg(test)]
mod tests;
