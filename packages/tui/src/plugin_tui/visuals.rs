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
//! The same thread takes artifact bytes, input for content and viewports, so that these and the
//! cards stay in order. Input goes first, behind only what its own card is still to be told, so
//! that an adapter knows whether a command ended before a key came. Bytes take turns with cards.
//!
//! A card that the frontend fails to render keeps the host's own presentation. A frontend that
//! takes too long, or fails [`MAX_FAILURES`] times in a row, renders no more.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash as _, Hasher as _};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use super::failures::FailureReporter;
use bcode_plugin_sdk::definition::ProductExtensions;
use bcode_plugin_sdk::tui::portable::{
    self as wire, ContentPositions, RenderedVisual, VisualEvent, VisualEventOutcome, VisualRequest,
    VisualViewport,
};
use bcode_plugin_sdk::tui::{
    PluginTuiArtifactChunk, PluginTuiArtifactReferences, PluginTuiHost, PluginTuiVisual,
    PluginTuiVisualRenderContext, keymap::KeymapAction,
};
use bcode_tool::ToolInvocationInput;
use bmux_tui::event::Event;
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

/// Most changes of the reader's position that wait for the next card.
const MAX_POSITIONS: usize = 64;
/// Most invocations whose viewport answers are kept.
const MAX_VIEWPORTS: usize = 256;

/// What an adapter did with artifact bytes: whether it took them, or why they were wrong.
pub type ArtifactAnswer = (Arc<PluginTuiArtifactChunk>, Result<bool, String>);

/// What a frontend made of the event that was offered under this id, or why it took nothing.
pub type EventAnswer = (u64, Result<VisualEventOutcome, String>);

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
        failures: FailureReporter,
        adapters: BTreeMap<String, Vec<PluginTuiArtifactReferences>>,
        actions: Vec<KeymapAction>,
        ready: impl Fn() + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> std::io::Result<Self> {
        let invoking = runtime.clone();
        let call = move |request| invoking.block_on(super::dynamic::invoke(&owner, request));
        Ok(Self {
            adapters,
            actions,
            cards: Cards::start(failures, RENDER_LIMIT, call, ready, runtime)?,
        })
    }

    /// The frontend ended, for `reason`: other routes show its cards from now on.
    pub(super) fn stop(&self, reason: &str) {
        self.cards.stop(reason);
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
        self.show_current(card, invocation, (adapter, schema), payload, context, host)
            .0
    }

    /// [`Self::show`], and whether that is the answer to exactly `payload`, not to one of the
    /// card that came before it.
    pub(super) fn show_current(
        &self,
        card: &str,
        invocation: &str,
        (adapter, schema): (&str, &str),
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
        host: Option<&dyn PluginTuiHost>,
    ) -> (RemoteCard, bool) {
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
                positions: ContentPositions::default(),
            },
        )
    }

    /// Whether the adapter takes the bytes of an artifact reference.
    pub(super) fn accepts(
        &self,
        adapter: &str,
        schema: &str,
        reference_key: &str,
        content_type: Option<&str>,
    ) -> bool {
        self.has(adapter)
            && self.adapters.get(adapter).is_some_and(|artifacts| {
                artifacts
                    .iter()
                    .any(|artifacts| artifacts.include(schema, reference_key, content_type))
            })
    }

    /// Hand bytes to an adapter. [`Self::take_artifact_answers`] says what it did with them.
    /// Returns whether the frontend still runs.
    pub(super) fn deliver(&self, adapter: &str, chunk: &PluginTuiArtifactChunk) -> bool {
        self.cards.ask(|state| {
            state.questions.push_back(wire::Request::VisualArtifact {
                adapter: adapter.to_owned(),
                chunk: Arc::new(chunk.clone()),
            });
        })
    }

    /// What became of delivered bytes, since the last call.
    pub(super) fn take_artifact_answers(&self) -> Vec<ArtifactAnswer> {
        self.cards.state.lock().map_or_else(
            |_| Vec::new(),
            |mut state| std::mem::take(&mut state.delivered),
        )
    }

    /// Ask the frontend about input for its content `identity`. [`Self::take_event_answers`] says
    /// under `id` what it made of it. Returns whether the frontend still runs.
    pub(super) fn offer(
        &self,
        id: u64,
        identity: &str,
        event: &Event,
        host: &dyn PluginTuiHost,
        input_only: bool,
    ) -> bool {
        let event = VisualEvent {
            identity: identity.to_owned(),
            event: event.clone(),
            bindings: super::dynamic::capture_bindings(host, &self.actions, Some(event)),
            input_only,
        };
        self.cards.ask(|state| state.offer(id, Arc::new(event)))
    }

    /// What the frontend made of offered events, since the last call.
    pub(super) fn take_event_answers(&self) -> Vec<EventAnswer> {
        self.cards.state.lock().map_or_else(
            |_| Vec::new(),
            |mut state| std::mem::take(&mut state.event_answers),
        )
    }

    /// Let only `events` more offered events reach the frontend, or any number.
    #[cfg(test)]
    pub(super) fn gate_events(&self, events: Option<usize>) {
        self.cards.ask(|state| state.gate = events);
    }

    /// The input that tells an invocation of its viewport, as far as the frontend said yet.
    pub(super) fn viewport_input(&self, viewport: VisualViewport) -> Option<ToolInvocationInput> {
        let mut input = None;
        self.cards.ask(|state| input = state.viewport(viewport));
        input
    }

    /// Whether the frontend answered for a viewport since the last call.
    pub(super) fn take_viewport_answers(&self) -> bool {
        self.cards
            .state
            .lock()
            .is_ok_and(|mut state| std::mem::take(&mut state.viewports_answered) > 0)
    }

    /// Tell the adapters with the next card where the reader is.
    pub(super) fn retain_position(&self, identity: &str, offset: usize) {
        if let Ok(mut state) = self.cards.state.lock() {
            let positions = &mut state.positions.retain;
            positions.retain(|(retained, _)| retained != identity);
            positions.push((identity.to_owned(), offset));
            if positions.len() > MAX_POSITIONS {
                positions.remove(0);
            }
        }
    }

    /// Tell the adapters with the next card that the reader is nowhere in particular.
    pub(super) fn clear_positions(&self) {
        if let Ok(mut state) = self.cards.state.lock() {
            state.positions = ContentPositions {
                clear: true,
                retain: Vec::new(),
            };
        }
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

    /// What keeps [`Self::is_settled`] from being true.
    #[cfg(test)]
    pub(super) fn unsettled(&self) -> String {
        self.cards
            .state
            .lock()
            .map_or_else(|_| "poisoned".to_owned(), |state| state.unsettled())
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
    /// What is with the frontend.
    busy: Option<Work>,
    /// Input for content and what goes before it, ahead of all that waits.
    first: VecDeque<Work>,
    event_answers: Vec<EventAnswer>,
    /// How many more events may reach the frontend, if a test holds them.
    #[cfg(test)]
    gate: Option<usize>,
    /// Artifact bytes and viewports, which take turns with the cards.
    questions: VecDeque<wire::Request>,
    last: Turn,
    delivered: Vec<ArtifactAnswer>,
    viewports: BTreeMap<String, Viewport>,
    viewports_answered: u32,
    /// Where the reader moved to since the last card.
    positions: ContentPositions,
    stopped: bool,
}

/// One thing that the frontend is given.
#[derive(Clone)]
enum Work {
    Card(String, Arc<VisualRequest>),
    Question(wire::Request),
    /// Input for content, under the id that it was offered with.
    Event(u64, Arc<VisualEvent>),
}

#[derive(Default, PartialEq, Eq)]
enum Turn {
    #[default]
    Card,
    Question,
}

/// What an invocation's adapter says about its viewport.
#[derive(Default)]
struct Viewport {
    /// `None` once what the adapter keeps of the invocation changed.
    asked: Option<Arc<VisualViewport>>,
    input: Option<Box<ToolInvocationInput>>,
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

impl Card {
    /// Whether the card shows content that its adapter named `identity`.
    fn shows(&self, identity: &str) -> bool {
        let Some(Shown {
            visual: Some(visual),
            ..
        }) = &self.shown
        else {
            return false;
        };
        visual.projection.anchors.iter().any(|anchor| {
            anchor.key == identity
                || anchor
                    .source
                    .as_ref()
                    .is_some_and(|source| source.identity == identity)
        })
    }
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
type Answer = Result<wire::Response, String>;

fn mismatch<T>() -> Result<T, String> {
    Err("the answer is not that of the question".to_owned())
}

impl Cards {
    /// Give the frontend what waits with `call`, one at a time, on a thread of its own. Each may
    /// take `limit`.
    fn start(
        failures: FailureReporter,
        limit: Duration,
        call: impl Fn(wire::Request) -> Answer + Send + 'static,
        ready: impl Fn() + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> std::io::Result<Arc<Self>> {
        let (work, jobs) = mpsc::channel::<(wire::Request, oneshot::Sender<Answer>)>();
        // Not one of the runtime's threads: an adapter that never returns would keep the
        // runtime from shutting down.
        std::thread::Builder::new()
            .name("bcode-tui-cards".to_owned())
            .spawn(move || {
                for (request, answer) in jobs {
                    let _ = answer.send(call(request));
                }
            })?;
        let cards = Arc::new(Self {
            state: Mutex::default(),
            wake: Notify::new(),
        });
        let serving = Arc::clone(&cards);
        runtime.spawn(async move {
            while let Some(request) = serving.next().await {
                let (answer, answered) = oneshot::channel();
                let sent = work.send((request, answer)).is_ok();
                match tokio::time::timeout(limit, answered).await {
                    Ok(Ok(answer)) if sent => serving.answer(&failures, answer),
                    Ok(_) => serving.fail(&failures, "its thread ended"),
                    Err(_) => serving.fail(&failures, "it took too long"),
                }
                ready();
            }
        });
        Ok(cards)
    }

    fn is_stopped(&self) -> bool {
        self.state.lock().map_or(true, |state| state.stopped)
    }

    /// What `card` shows, and whether that is the answer to `request`.
    fn show(&self, card: &str, invocation: &str, request: VisualRequest) -> (RemoteCard, bool) {
        let Ok(mut state) = self.state.lock() else {
            return (RemoteCard::Declined, true);
        };
        if state.stopped {
            return (RemoteCard::Declined, true);
        }
        let state = &mut *state;
        state.clock += 1;
        let entry = state.cards.entry(card.to_owned()).or_default();
        entry.used = state.clock;
        if entry.invocation != invocation {
            invocation.clone_into(&mut entry.invocation);
        }
        if entry.failed.as_ref() == Some(&request.adapter) {
            return (RemoteCard::Declined, true);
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
        let waits = entry.wanted.is_some();
        if waits {
            state.wait(card);
            self.wake.notify_one();
        }
        (card_shows, !waits && !state.is_given(card))
    }

    /// Let `ask` leave a question, and wake the thread. Returns whether the frontend still runs.
    fn ask(&self, ask: impl FnOnce(&mut State)) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.stopped {
            return false;
        }
        ask(&mut state);
        drop(state);
        self.wake.notify_one();
        true
    }

    /// The next request for the frontend, or `None` once there will be none.
    async fn next(&self) -> Option<wire::Request> {
        loop {
            {
                let mut state = self.state.lock().ok()?;
                if state.stopped {
                    return None;
                }
                if let Some(work) = state.take_work() {
                    state.busy = Some(work.clone());
                    drop(state);
                    return Some(match work {
                        Work::Card(_, request) => wire::Request::RenderVisual(request),
                        Work::Question(request) => request,
                        Work::Event(_, event) => wire::Request::VisualEvent(event),
                    });
                }
            }
            self.wake.notified().await;
        }
    }

    /// Take the answer to what is with the frontend.
    fn answer(&self, failures: &FailureReporter, answer: Answer) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let warned = state.warned;
        let error = match state.busy.take() {
            Some(Work::Card(card, request)) => {
                let rendered = answer.and_then(|answer| match answer {
                    wire::Response::Visual(shown) => Ok(shown),
                    _ => mismatch(),
                });
                let asked = (request.adapter.clone(), request.context.width());
                state.answer(&card, asked, rendered)
            }
            Some(Work::Question(request)) => {
                let failed = state.answer_question(request, answer);
                state.count_failure(failed)
            }
            Some(Work::Event(id, event)) => {
                let failed = state.answer_event(id, &event, answer);
                state.count_failure(failed)
            }
            None => None,
        };
        let repeatedly = state.failures >= MAX_FAILURES;
        drop(state);
        if repeatedly {
            self.fail(failures, "it failed repeatedly");
        } else if let Some(error) = error
            && !warned
        {
            let plugin = failures.plugin();
            tracing::warn!("the frontend of plugin '{plugin}' failed on a card: {error}");
        }
    }

    /// Render no more, and tell why.
    fn fail(&self, failures: &FailureReporter, reason: &str) {
        if self.stop(reason) {
            failures.report(&format!("it shows no more cards: {reason}"));
        }
    }

    /// Render no more, for `reason`. Returns whether it did until now.
    fn stop(&self, reason: &str) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if std::mem::replace(&mut state.stopped, true) {
            return false;
        }
        let state = &mut *state;
        let first = std::mem::take(&mut state.first);
        let questions = std::mem::take(&mut state.questions);
        let asked = state.busy.take().into_iter().chain(first);
        for work in asked.chain(questions.into_iter().map(Work::Question)) {
            let gone = Err(reason.to_owned());
            let _ = match work {
                Work::Card(..) => None,
                Work::Question(question) => state.answer_question(question, gone),
                Work::Event(id, event) => state.answer_event(id, &event, gone),
            };
        }
        state.answered.append(&mut state.left_out);
        let cards = std::mem::take(&mut state.cards);
        state
            .answered
            .extend(cards.into_values().map(|card| card.invocation));
        state.waiting.clear();
        true
    }

    fn take_answered(&self) -> BTreeSet<String> {
        self.state.lock().map_or_else(
            |_| BTreeSet::new(),
            |mut state| std::mem::take(&mut state.answered),
        )
    }
}

impl State {
    /// What keeps the cards from being settled, for a test that waited in vain.
    #[cfg(test)]
    fn unsettled(&self) -> String {
        format!(
            "busy {}, first {}, questions {}, delivered {}, event answers {}, waiting {:?}, \
             answered {:?}, left out {:?}",
            self.busy.is_some(),
            self.first.len(),
            self.questions.len(),
            self.delivered.len(),
            self.event_answers.len(),
            self.waiting,
            self.answered,
            self.left_out,
        )
    }

    #[cfg(test)]
    fn has_pending_answers(&self) -> bool {
        !self.delivered.is_empty()
            || !self.event_answers.is_empty()
            || !self.answered.is_empty()
            || !self.left_out.is_empty()
    }

    #[cfg(test)]
    fn is_settled(&self) -> bool {
        if self.has_pending_answers() {
            return false;
        }
        self.stopped
            || (self.busy.is_none()
                && self.first.is_empty()
                && self.questions.is_empty()
                && self.waiting.is_empty())
    }

    /// Whether the frontend has a payload of `card` that it did not answer for yet.
    fn is_given(&self, card: &str) -> bool {
        self.busy
            .iter()
            .chain(&self.first)
            .any(|work| matches!(work, Work::Card(given, _) if given == card))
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

    /// The next thing for the frontend: input, and after that bytes and cards in turn.
    fn take_work(&mut self) -> Option<Work> {
        #[cfg(test)]
        if matches!(self.first.front(), Some(Work::Event(..)))
            && let Some(events) = &mut self.gate
        {
            if *events == 0 {
                return None;
            }
            *events -= 1;
        }
        if let Some(first) = self.first.pop_front() {
            return Some(first);
        }
        if self.last == Turn::Question
            && let Some(work) = self.take_waiting()
        {
            self.last = Turn::Card;
            return Some(work);
        }
        if let Some(question) = self.questions.pop_front() {
            self.last = Turn::Question;
            return Some(Work::Question(question));
        }
        self.take_waiting()
    }

    fn take_waiting(&mut self) -> Option<Work> {
        loop {
            let oldest = self.oldest_next;
            self.oldest_next = !oldest;
            let card = if oldest {
                self.waiting.pop_front()
            } else {
                self.waiting.pop_back()
            }?;
            if let Some(work) = self.take_card(card) {
                return Some(work);
            }
        }
    }

    /// The payload that waits for `card`, if there is one. The card waits no more.
    fn take_card(&mut self, card: String) -> Option<Work> {
        let mut request = self.cards.get_mut(&card)?.wanted.take()?;
        self.waiting.retain(|waiting| *waiting != card);
        Arc::make_mut(&mut request).positions = std::mem::take(&mut self.positions);
        Some(Work::Card(card, request))
    }

    /// Let `event` go first, behind the bytes and payloads that its content is still to get.
    fn offer(&mut self, id: u64, event: Arc<VisualEvent>) {
        let showing: Vec<(String, String)> = self
            .cards
            .iter()
            .filter(|(_, card)| card.shows(&event.identity))
            .map(|(id, card)| (id.clone(), card.invocation.clone()))
            .collect();
        for question in std::mem::take(&mut self.questions) {
            let before = matches!(&question, wire::Request::VisualArtifact { chunk, .. }
                if showing.iter().any(|(_, invocation)| *invocation == chunk.tool_call_id));
            if before {
                self.first.push_back(Work::Question(question));
            } else {
                self.questions.push_back(question);
            }
        }
        for (card, _) in showing {
            let work = self.take_card(card);
            self.first.extend(work);
        }
        self.first.push_back(Work::Event(id, event));
    }

    /// Keep what the frontend answered to `question`. Returns the error if it failed. That an
    /// adapter refuses bytes is no failure of the frontend.
    fn answer_question(&mut self, question: wire::Request, answer: Answer) -> Option<String> {
        let failed = answer.as_ref().err().cloned();
        match question {
            wire::Request::VisualArtifact { chunk, .. } => {
                let taken = answer.and_then(|answer| match answer {
                    wire::Response::VisualArtifact(taken) => taken,
                    _ => mismatch(),
                });
                if taken == Ok(true) {
                    self.invocation_changed(&chunk.tool_call_id);
                }
                self.delivered.push((chunk, taken));
            }
            wire::Request::VisualViewport(viewport) => {
                if let Some(entry) = self.viewports.get_mut(&viewport.invocation_id)
                    && entry.asked.as_ref() == Some(&viewport)
                    && let Ok(wire::Response::VisualViewport(input)) = answer
                {
                    entry.input = input;
                    self.viewports_answered += 1;
                }
            }
            _ => {}
        }
        failed
    }

    /// Keep what the frontend made of the event that was offered under `id`. Returns the error if
    /// it failed.
    fn answer_event(&mut self, id: u64, event: &VisualEvent, answer: Answer) -> Option<String> {
        let failed = answer.as_ref().err().cloned();
        let outcome = answer.and_then(|answer| match answer {
            wire::Response::VisualEvent(outcome) => Ok(outcome),
            _ => mismatch(),
        });
        if outcome == Ok(VisualEventOutcome::Handled) {
            self.content_changed(&event.identity);
        }
        self.event_answers.push((id, outcome));
        failed
    }

    /// Count the failures in a row.
    const fn count_failure(&mut self, failed: Option<String>) -> Option<String> {
        if failed.is_some() {
            self.failures += 1;
            self.warned = true;
        } else {
            self.failures = 0;
        }
        failed
    }

    /// What the adapters keep of `invocation` changed: its cards are out of date.
    fn invocation_changed(&mut self, invocation: &str) {
        for card in self.cards.values_mut() {
            if card.invocation == invocation {
                card.asked = None;
            }
        }
        if let Some(viewport) = self.viewports.get_mut(invocation) {
            viewport.asked = None;
        }
        self.answered.insert(invocation.to_owned());
    }

    /// What an adapter keeps of its content `identity` changed.
    fn content_changed(&mut self, identity: &str) {
        let showing: BTreeSet<String> = self
            .cards
            .values()
            .filter(|card| card.shows(identity))
            .map(|card| card.invocation.clone())
            .collect();
        for invocation in showing {
            self.invocation_changed(&invocation);
        }
    }

    /// The input for `viewport`, as far as the frontend said yet. Asks it if it was not asked.
    fn viewport(&mut self, viewport: VisualViewport) -> Option<ToolInvocationInput> {
        if self.viewports.len() >= MAX_VIEWPORTS
            && !self.viewports.contains_key(&viewport.invocation_id)
        {
            self.viewports.clear();
        }
        let entry = self
            .viewports
            .entry(viewport.invocation_id.clone())
            .or_default();
        if entry.asked.as_deref() != Some(&viewport) {
            let viewport = Arc::new(viewport);
            entry.asked = Some(Arc::clone(&viewport));
            entry.input = None;
            self.questions
                .push_back(wire::Request::VisualViewport(viewport));
        }
        entry.input.as_deref().cloned()
    }

    /// Keep what the frontend's `adapter` answered for `card` at `width`. Returns the error of
    /// a failed one.
    fn answer(
        &mut self,
        card: &str,
        (adapter, width): (String, u16),
        rendered: Rendered,
    ) -> Option<String> {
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
                        self.waiting.retain(|waiting| waiting != card);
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
