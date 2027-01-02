use super::super::failures::FailureReports;
use super::*;
use bcode_plugin_sdk::tui::{
    PluginTuiDiffLayout, PluginTuiSelectionCell, PluginTuiSelectionRow, PluginTuiVisualProjection,
};

/// A frontend that answers when the test lets it.
struct Frontend {
    cards: Arc<Cards>,
    /// Payloads and questions as they reach the frontend.
    asked: tokio::sync::mpsc::UnboundedReceiver<String>,
    answers: mpsc::Sender<Answer>,
    ready: Arc<Notify>,
    /// What the user is told.
    failures: FailureReports,
}

impl Frontend {
    fn new(limit: Duration) -> Self {
        let (asking, asked) = tokio::sync::mpsc::unbounded_channel();
        let (answers, answer) = mpsc::channel::<Answer>();
        let ready = Arc::new(Notify::new());
        let told = Arc::clone(&ready);
        let failures = FailureReports::default();
        let call = move |request: wire::Request| {
            let _ = asking.send(match request {
                wire::Request::RenderVisual(card) => {
                    card.payload.as_str().unwrap_or_default().to_owned()
                }
                wire::Request::VisualEvent(event) => format!("event for {}", event.identity),
                wire::Request::VisualArtifact { chunk, .. } => format!("bytes {}", chunk.offset),
                wire::Request::VisualViewport(viewport) => format!("{} columns", viewport.columns),
                other => format!("{other:?}"),
            });
            answer.recv().unwrap_or_else(|_| Err("gone".to_owned()))
        };
        let cards = Cards::start(
            failures.of(
                "test.cards",
                bmux_tui_runtime::InvalidationSignal::default(),
            ),
            limit,
            call,
            move || told.notify_one(),
            &tokio::runtime::Handle::current(),
        )
        .unwrap();
        Self {
            cards,
            asked,
            answers,
            ready,
            failures,
        }
    }

    fn show(&self, card: &str, payload: &str, width: u16) -> String {
        match self.cards.show(card, card, request(payload, width)).0 {
            RemoteCard::Shown(visual) => rows(&visual),
            RemoteCard::Placeholder => "placeholder".to_owned(),
            RemoteCard::Declined => "declined".to_owned(),
        }
    }

    /// Answer the payload that the frontend was given, which is `payload`.
    async fn answer(&mut self, payload: &str, answer: Rendered) {
        assert_eq!(self.asked.recv().await.as_deref(), Some(payload));
        self.answers.send(visual(answer)).unwrap();
        self.ready.notified().await;
    }
}

fn visual(rendered: Rendered) -> Answer {
    rendered.map(wire::Response::Visual)
}

fn request(payload: &str, width: u16) -> VisualRequest {
    VisualRequest {
        adapter: "card".to_owned(),
        schema: "test.card".to_owned(),
        payload: Arc::new(serde_json::json!(payload)),
        context: PluginTuiVisualRenderContext::new(width, PluginTuiDiffLayout::Unified, None),
        bindings: wire::Bindings::default(),
        positions: ContentPositions::default(),
    }
}

/// `text` as one row whose cells can be selected.
fn rendered(text: &str) -> Box<RenderedVisual> {
    let cells = (0..text.len())
        .map(|column| PluginTuiSelectionCell {
            column: u16::try_from(column).unwrap(),
            width: 1,
            bytes: column..column + 1,
        })
        .collect();
    Box::new(RenderedVisual {
        revision: 1,
        visual: PluginTuiVisual {
            projection: PluginTuiVisualProjection {
                rows: vec![text.into()],
                anchors: Vec::new(),
                selection: vec![(
                    0,
                    PluginTuiSelectionRow {
                        identity: "source".to_owned(),
                        byte_start: 0,
                        text: text.to_owned(),
                        cells,
                        revision: 0,
                    },
                )],
            },
            ..PluginTuiVisual::default()
        },
    })
}

fn rows(visual: &PluginTuiVisual) -> String {
    visual
        .projection
        .rows
        .iter()
        .flat_map(|row| &row.spans)
        .map(|span| span.content.as_str())
        .collect()
}

fn answered(cards: &Cards) -> Vec<String> {
    cards.take_answered().into_iter().collect()
}

#[tokio::test]
async fn a_card_shows_its_last_answer_until_the_next_one() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    assert_eq!(frontend.show("a", "one", 20), "placeholder");
    assert_eq!(frontend.show("a", "one", 20), "placeholder");
    frontend.answer("one", Ok(Some(rendered("one")))).await;
    assert_eq!(answered(&frontend.cards), ["a"]);
    assert_eq!(answered(&frontend.cards), [""; 0]);
    assert_eq!(frontend.show("a", "one", 20), "one");

    // Of the payloads that arrive during one rendering, only the newest is rendered. An answer
    // that is out of date shows progress all the same.
    assert_eq!(frontend.show("a", "two", 20), "one");
    assert_eq!(frontend.asked.recv().await.as_deref(), Some("two"));
    assert_eq!(frontend.show("a", "three", 20), "one");
    assert_eq!(frontend.show("a", "four", 20), "one");
    frontend
        .answers
        .send(visual(Ok(Some(rendered("two")))))
        .unwrap();
    frontend.ready.notified().await;
    assert_eq!(frontend.show("a", "four", 20), "two");
    frontend.answer("four", Ok(Some(rendered("four")))).await;
    assert_eq!(frontend.show("a", "four", 20), "four");
    assert!(frontend.asked.try_recv().is_err(), "nothing is asked twice");

    // The same payload is rendered again once the adapters were configured.
    frontend.cards.state.lock().unwrap().epoch += 1;
    assert_eq!(frontend.show("a", "four", 20), "four");
    frontend
        .answer("four", Ok(Some(rendered("configured"))))
        .await;
    assert_eq!(frontend.show("a", "four", 20), "configured");
}

#[tokio::test]
async fn another_width_cuts_rows_and_their_selection_alike() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    assert_eq!(frontend.show("a", "wide", 20), "placeholder");
    frontend
        .answer("wide", Ok(Some(rendered("0123456789"))))
        .await;
    let (RemoteCard::Shown(narrow), false) = frontend.cards.show("a", "a", request("wide", 4))
    else {
        panic!("the last answer");
    };
    assert_eq!(rows(&narrow), "0123");
    let (_, selection) = &narrow.projection.selection[0];
    assert!(selection.is_valid());
    assert_eq!(selection.cells.last().unwrap().bytes, 3..4);
    // Wider again: nothing was lost.
    assert_eq!(frontend.show("a", "wide", 30), "0123456789");
}

#[tokio::test]
async fn a_failed_card_stays_with_the_host_and_leaves_the_others() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    for card in ["a", "b"] {
        assert_eq!(frontend.show(card, card, 20), "placeholder");
    }
    // The newest is first.
    frontend.answer("b", Err("too large".to_owned())).await;
    assert_eq!(answered(&frontend.cards), ["b"]);
    assert_eq!(frontend.show("b", "b", 20), "declined");
    assert_eq!(frontend.show("b", "a later revision", 20), "declined");
    frontend.answer("a", Ok(Some(rendered("fine")))).await;
    assert_eq!(frontend.show("a", "a", 20), "fine");

    // An adapter that does not show such a payload can take the card's next one.
    assert_eq!(frontend.show("c", "no", 20), "placeholder");
    frontend.answer("no", Ok(None)).await;
    assert_eq!(frontend.show("c", "no", 20), "declined");
    assert_eq!(frontend.show("c", "yes", 20), "declined");
    frontend.answer("yes", Ok(Some(rendered("yes")))).await;
    assert_eq!(frontend.show("c", "yes", 20), "yes");
}

/// Counts warnings.
struct Warnings(Arc<Mutex<Vec<String>>>);
impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.level() == &tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 = format!("{value:?}");
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_frontend_that_only_fails_stops_and_says_so_once() {
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let _logged = tracing::subscriber::set_default(Warnings(Arc::clone(&warnings)));
    let mut frontend = Frontend::new(RENDER_LIMIT);
    assert_eq!(frontend.show("shown", "shown", 20), "placeholder");
    frontend.answer("shown", Ok(Some(rendered("shown")))).await;
    for failure in 0..MAX_FAILURES {
        assert!(!frontend.cards.is_stopped());
        let card = format!("card {failure}");
        assert_eq!(frontend.show(&card, &card, 20), "placeholder");
        frontend.answer(&card, Err("stopped".to_owned())).await;
    }
    assert!(frontend.cards.is_stopped());
    // Every card falls back, those shown before as well.
    assert!(answered(&frontend.cards).contains(&"shown".to_owned()));
    assert_eq!(frontend.show("shown", "shown", 20), "declined");
    let warnings = std::mem::take(&mut *warnings.lock().unwrap());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("test.cards") && warnings[0].contains("stopped"));
    let told = (
        "test.cards".to_owned(),
        "it shows no more cards: it failed repeatedly".to_owned(),
    );
    assert_eq!(frontend.failures.take(), [told]);
}

#[tokio::test]
async fn a_frontend_that_takes_too_long_holds_nothing_up() {
    let mut frontend = Frontend::new(Duration::ZERO);
    assert_eq!(frontend.show("a", "slow", 20), "placeholder");
    assert_eq!(frontend.show("b", "waiting", 20), "placeholder");
    // It never answers.
    frontend.ready.notified().await;
    assert!(frontend.cards.is_stopped());
    assert_eq!(answered(&frontend.cards), ["a", "b"]);
    assert_eq!(frontend.show("b", "waiting", 20), "declined");
    assert_eq!(frontend.asked.recv().await.as_deref(), Some("waiting"));
}

#[tokio::test]
async fn a_busy_card_does_not_hold_up_the_others() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    for card in ["old", "older"] {
        assert_eq!(frontend.show(card, card, 20), "placeholder");
    }
    let mut asked = Vec::new();
    for revision in 0..4 {
        let _ = frontend.show("busy", &format!("busy {revision}"), 20);
        asked.push(frontend.asked.recv().await.unwrap());
        frontend
            .answers
            .send(visual(Ok(Some(rendered("done")))))
            .unwrap();
        frontend.ready.notified().await;
    }
    assert!(asked.contains(&"old".to_owned()), "{asked:?}");
    assert!(asked.contains(&"older".to_owned()), "{asked:?}");
}

/// More cards than there is room for all come to be shown, and what is kept stays bounded.
#[tokio::test]
async fn many_cards_wait_their_turn_within_bounds() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    let all: Vec<String> = (0..MAX_CARDS + 100)
        .map(|card| format!("card {card}"))
        .collect();
    let mut shown = BTreeSet::new();
    for card in &all {
        let _ = frontend.show(card, card, 20);
        assert!(frontend.cards.state.lock().unwrap().waiting.len() <= MAX_WAITING);
    }
    while shown.len() < all.len() {
        for card in answered(&frontend.cards) {
            if frontend.show(&card, &card, 20) != "placeholder" {
                shown.insert(card);
            }
        }
        if frontend.cards.state.lock().unwrap().is_settled() {
            break;
        }
        let payload = frontend.asked.recv().await.unwrap();
        frontend
            .answers
            .send(visual(Ok(Some(rendered(&payload)))))
            .unwrap();
        frontend.ready.notified().await;
    }
    assert_eq!(shown.len(), all.len());
    let state = frontend.cards.state.lock().unwrap();
    assert!(state.cards.len() <= MAX_CARDS);
    let kept: usize = state
        .cards
        .values()
        .filter_map(|card| Some(card.shown.as_ref()?.bytes))
        .sum();
    assert_eq!(kept, state.bytes);
    drop(state);
}

#[tokio::test]
async fn the_answers_used_longest_ago_are_forgotten_first() {
    let mut frontend = Frontend::new(RENDER_LIMIT);
    for card in ["first", "second", "third"] {
        assert_eq!(frontend.show(card, card, 20), "placeholder");
        frontend.answer(card, Ok(Some(rendered(card)))).await;
    }
    assert_eq!(frontend.show("first", "first", 20), "first");
    let mut state = frontend.cards.state.lock().unwrap();
    // As if the third had filled what may be kept.
    let more = MAX_BYTES - state.bytes + 1;
    state
        .cards
        .get_mut("third")
        .unwrap()
        .shown
        .as_mut()
        .unwrap()
        .bytes += more;
    state.bytes += more;
    state.forget("third");
    assert_eq!(state.cards.keys().collect::<Vec<_>>(), ["first", "third"]);
    drop(state);
}

fn chunk(offset: u64) -> wire::Request {
    wire::Request::VisualArtifact {
        adapter: "card".to_owned(),
        chunk: Arc::new(PluginTuiArtifactChunk {
            tool_call_id: "a".to_owned(),
            artifact_id: "artifact".to_owned(),
            reference_key: "bytes".to_owned(),
            producer_plugin_id: "test.cards".to_owned(),
            schema: "test.card".to_owned(),
            schema_version: 1,
            content_type: None,
            offset,
            total_bytes: 3,
            revision: 1,
            finalized: false,
            bytes: vec![0],
        }),
    }
}

fn key(identity: &str) -> Arc<VisualEvent> {
    Arc::new(VisualEvent {
        identity: identity.to_owned(),
        event: Event::Paste("typed".to_owned()),
        bindings: wire::Bindings::default(),
        input_only: false,
    })
}

/// `text` with the content "terminal `name`".
fn terminal(name: &str, text: &str) -> Box<RenderedVisual> {
    let mut card = rendered(text);
    let anchor = bcode_plugin_sdk::tui_visual::TuiVisualAnchor {
        key: format!("terminal {name}"),
        row: 0,
        source: None,
    };
    card.visual.projection.anchors.push(anchor);
    card
}

fn viewport(columns: u16) -> VisualViewport {
    VisualViewport {
        adapter: "card".to_owned(),
        invocation_id: "a".to_owned(),
        schema: "test.card".to_owned(),
        columns,
        rows: 24,
    }
}

impl Frontend {
    /// Answer `question` with `answer`.
    async fn reply(&mut self, question: &str, answer: Answer) {
        assert_eq!(self.asked.recv().await.as_deref(), Some(question));
        self.answers.send(answer).unwrap();
        self.ready.notified().await;
    }

    fn viewport(&self, columns: u16) -> Option<serde_json::Value> {
        let mut input = None;
        self.cards
            .ask(|state| input = state.viewport(viewport(columns)));
        input.map(|input| input.payload)
    }
}

#[tokio::test]
async fn input_goes_first_and_bytes_take_turns_with_cards() {
    let mut frontend = Frontend::new(Duration::from_secs(60));
    frontend.show("a", "shown", 40);
    frontend.answer("shown", Ok(Some(rendered("shown")))).await;
    frontend.show("b", "other", 40);
    frontend.answer("other", Ok(Some(rendered("other")))).await;
    let _ = frontend.cards.take_answered();

    // The frontend is busy with the first bytes while everything else comes.
    frontend
        .cards
        .ask(|state| state.questions.push_back(chunk(0)));
    let first = frontend.asked.recv().await;
    assert_eq!(first.as_deref(), Some("bytes 0"));
    frontend.cards.ask(|state| {
        state.questions.push_back(chunk(1));
        state.questions.push_back(chunk(2));
        state.positions.retain = vec![("source".to_owned(), 3)];
    });
    frontend.show("b", "newer", 40);
    frontend.cards.ask(|state| state.offer(7, key("source")));
    frontend
        .answers
        .send(Ok(wire::Response::VisualArtifact(Ok(true))))
        .unwrap();
    frontend.ready.notified().await;
    assert_eq!(answered(&frontend.cards), ["a"], "the bytes were for one");
    let handled = Ok(wire::Response::VisualEvent(VisualEventOutcome::Handled));
    frontend.reply("event for source", handled).await;
    frontend.answer("newer", Ok(None)).await;
    let refused = Ok(wire::Response::VisualArtifact(Err("not that".to_owned())));
    frontend.reply("bytes 1", refused).await;
    frontend
        .reply("bytes 2", Ok(wire::Response::VisualArtifact(Ok(false))))
        .await;

    let mut state = frontend.cards.state.lock().unwrap();
    assert_eq!(state.event_answers, [(7, Ok(VisualEventOutcome::Handled))]);
    let taken: Vec<_> = state
        .delivered
        .drain(..)
        .map(|(chunk, taken)| (chunk.offset, taken))
        .collect();
    assert_eq!(
        taken,
        [
            (0, Ok(true)),
            (1, Err("not that".to_owned())),
            (2, Ok(false))
        ]
    );
    assert_eq!(state.failures, 0, "an adapter may refuse bytes");
    assert_eq!(
        state.positions,
        ContentPositions::default(),
        "they went with the card"
    );
    drop(state);
}

#[tokio::test]
async fn a_changed_card_is_rendered_again_and_no_other() {
    let mut frontend = Frontend::new(Duration::from_secs(60));
    for card in ["a", "b"] {
        frontend.show(card, card, 40);
        frontend.answer(card, Ok(Some(terminal(card, card)))).await;
    }
    assert_eq!(answered(&frontend.cards), ["a", "b"]);
    frontend
        .cards
        .ask(|state| state.offer(7, key("terminal b")));
    let handled = Ok(wire::Response::VisualEvent(VisualEventOutcome::Handled));
    frontend.reply("event for terminal b", handled).await;
    assert_eq!(answered(&frontend.cards), ["b"]);
    assert_eq!(frontend.show("a", "a", 40), "a");
    assert_eq!(frontend.show("b", "b", 40), "b");
    frontend
        .answer("b", Ok(Some(terminal("b", "changed"))))
        .await;
    assert_eq!(frontend.show("b", "b", 40), "changed");
    assert!(frontend.asked.try_recv().is_err(), "nothing else was asked");

    // Input goes behind what its own card is still to be told, and before all else.
    frontend
        .cards
        .ask(|state| state.questions.push_back(chunk(0)));
    let first = frontend.asked.recv().await;
    assert_eq!(first.as_deref(), Some("bytes 0"));
    frontend
        .cards
        .ask(|state| state.questions.push_back(chunk(1)));
    frontend.show("b", "b ended", 40);
    frontend.show("a", "a went on", 40);
    frontend
        .cards
        .ask(|state| state.offer(7, key("terminal b")));
    let refused = || Ok(wire::Response::VisualArtifact(Ok(false)));
    frontend.answers.send(refused()).unwrap();
    frontend.ready.notified().await;
    frontend.answer("b ended", Ok(None)).await;
    let ignored = Ok(wire::Response::VisualEvent(VisualEventOutcome::Ignored));
    frontend.reply("event for terminal b", ignored).await;
    frontend.answer("a went on", Ok(None)).await;
    frontend.reply("bytes 1", refused()).await;
}

/// The host is told of each answer and of nothing else, so after the last one nothing may still
/// wait.
#[tokio::test]
async fn a_card_that_goes_ahead_with_input_waits_no_more() {
    let mut frontend = Frontend::new(Duration::from_secs(60));
    frontend.show("a", "a", 40);
    frontend.answer("a", Ok(Some(terminal("a", "a")))).await;
    frontend
        .cards
        .ask(|state| state.questions.push_back(chunk(0)));
    assert_eq!(frontend.asked.recv().await.as_deref(), Some("bytes 0"));
    frontend.show("a", "a went on", 40);
    frontend.cards.ask(|state| {
        state.offer(7, key("terminal a"));
        assert!(
            state.waiting.is_empty(),
            "it goes ahead: {:?}",
            state.waiting
        );
    });
}

#[tokio::test]
async fn a_viewport_is_asked_once_until_its_invocation_changes() {
    let mut frontend = Frontend::new(Duration::from_secs(60));
    let input = |columns: u16| {
        let input = ToolInvocationInput {
            invocation_id: "a".to_owned(),
            input_id: "resize".to_owned(),
            producer_id: "test.cards".to_owned(),
            schema: "test.input".to_owned(),
            schema_version: 1,
            payload: serde_json::json!(columns),
        };
        Ok(wire::Response::VisualViewport(Some(Box::new(input))))
    };
    assert_eq!(frontend.viewport(80), None);
    assert_eq!(frontend.viewport(80), None);
    frontend.reply("80 columns", input(80)).await;
    assert_eq!(frontend.viewport(80), Some(serde_json::json!(80)));
    // Another size is another question, and so is the same one after the invocation went on.
    assert_eq!(frontend.viewport(70), None);
    frontend.reply("70 columns", input(70)).await;
    assert_eq!(frontend.viewport(70), Some(serde_json::json!(70)));
    frontend
        .cards
        .ask(|state| state.questions.push_back(chunk(0)));
    frontend
        .reply("bytes 0", Ok(wire::Response::VisualArtifact(Ok(true))))
        .await;
    assert_eq!(frontend.viewport(70), None);
    frontend
        .reply("70 columns", Ok(wire::Response::VisualViewport(None)))
        .await;
    assert_eq!(frontend.viewport(70), None);
    assert!(frontend.asked.try_recv().is_err(), "nothing else was asked");
}

/// Nobody waits for a frontend that is gone.
#[tokio::test]
async fn a_frontend_that_stops_answers_everything() {
    let mut frontend = Frontend::new(Duration::from_millis(20));
    frontend.cards.ask(|state| {
        state.questions.push_back(chunk(0));
        state.questions.push_back(chunk(1));
    });
    assert_eq!(frontend.asked.recv().await.as_deref(), Some("bytes 0"));
    frontend.cards.ask(|state| {
        state.offer(1, key("a"));
        state.offer(2, key("b"));
    });
    frontend.ready.notified().await;
    let mut state = frontend.cards.state.lock().unwrap();
    assert!(state.stopped);
    let events = std::mem::take(&mut state.event_answers).into_iter();
    let events: Vec<_> = events.map(|(id, taken)| (id, taken.is_err())).collect();
    assert_eq!(events, [(1, true), (2, true)]);
    let offsets: Vec<_> = state
        .delivered
        .iter()
        .map(|(chunk, taken)| (chunk.offset, taken.is_err()))
        .collect();
    assert_eq!(offsets, [(0, true), (1, true)]);
    drop(state);
    assert!(!frontend.cards.ask(|_| panic!("it takes nothing more")));
}
