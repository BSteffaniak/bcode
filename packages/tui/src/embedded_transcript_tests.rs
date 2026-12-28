use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_plugin_sdk::tui::transcript::{TranscriptHistoryFuture, TranscriptSource};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionHistoryCursor, SessionHistoryDirection,
    SessionHistoryPage, SessionHistoryQuery, SessionId, SessionLiveEvent, SessionLiveEventKind,
    TextStreamOperation, TextStreamUpdate,
};
use bmux_keyboard::parse_key_stroke;
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Point;
use bmux_tui::hit::HitRegion;

use super::*;
use crate::transcript_v2_host::test_fixtures::{conversation, event};

const SCREEN: Rect = Rect::new(0, 0, 90, 34);
/// Where the transcript is drawn, away from the corner of the terminal.
const AREA: Rect = Rect::new(17, 5, 60, 20);

thread_local! {
    static COPIED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Another computer's session.
struct Elsewhere {
    session: SessionId,
    events: std::sync::Mutex<Vec<SessionEvent>>,
    reads: AtomicUsize,
}

impl TranscriptSource for Elsewhere {
    fn history(&self, query: SessionHistoryQuery) -> TranscriptHistoryFuture {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let backward = query.direction == SessionHistoryDirection::Backward;
        let from = query.cursor.map(|cursor| cursor.sequence);
        let mut events = self.events.lock().expect("events").clone();
        events.retain(|event| {
            from.is_none_or(|from| {
                if backward {
                    event.sequence <= from
                } else {
                    event.sequence >= from
                }
            })
        });
        if backward {
            events.reverse();
        }
        let rest = events.split_off(events.len().min(query.limit));
        if backward {
            events.reverse();
        }
        let page = SessionHistoryPage {
            session_id: self.session,
            events,
            compatibility_issues: Vec::new(),
            next_cursor: rest.first().map(|event| SessionHistoryCursor {
                sequence: event.sequence,
            }),
            has_more: !rest.is_empty(),
        };
        Box::pin(async move { Ok(page) })
    }
}

struct Shown {
    transcript: EmbeddedTranscript,
    elsewhere: Arc<Elsewhere>,
    woken: tokio::sync::mpsc::UnboundedReceiver<()>,
    area: Rect,
    now: Instant,
    buffer: Buffer,
    hits: Vec<HitRegion>,
}

fn session() -> SessionId {
    "11111111-1111-4111-8111-111111111111"
        .parse()
        .expect("identifier")
}

fn says(sequence: u64, text: &str) -> SessionEvent {
    let text = text.to_owned();
    event(
        session(),
        sequence,
        SessionEventKind::AssistantMessage { text },
    )
}

impl Shown {
    async fn new(events: Vec<SessionEvent>) -> Self {
        Self::within(events, AREA).await
    }

    async fn within(events: Vec<SessionEvent>, area: Rect) -> Self {
        let elsewhere = Arc::new(Elsewhere {
            session: session(),
            events: std::sync::Mutex::new(events),
            reads: AtomicUsize::new(0),
        });
        let (wakes, woken) = tokio::sync::mpsc::unbounded_channel();
        let request = TranscriptRequest {
            session_id: session(),
            source: Arc::clone(&elsewhere) as Arc<dyn TranscriptSource>,
            runtime: tokio::runtime::Handle::current(),
            wake: Arc::new(move || {
                let _ = wakes.send(());
            }),
        };
        let mut transcript = EmbeddedTranscript::new(request, || Presentation {
            app: BmuxApp::new_with_history(None, &[], &[]),
            settings: TuiRuntimeSettings::bootstrap(".".into(), &[]),
        });
        transcript.clipboard = |text| {
            COPIED.with_borrow_mut(|copied| copied.push(text.to_owned()));
            Ok(())
        };
        let mut shown = Self {
            transcript,
            elsewhere,
            woken,
            area,
            now: Instant::now(),
            buffer: Buffer::empty(SCREEN),
            hits: Vec::new(),
        };
        shown.settle().await;
        shown
    }

    /// Go on until nothing is under way any more, as a frontend does with its frames.
    async fn settle(&mut self) {
        for _ in 0..400 {
            self.frame();
            if self.transcript.tasks.values().all(AbortHandle::is_finished) {
                // What moves by itself goes on, a second for each step.
                self.now += Duration::from_secs(1);
                if !self.transcript.poll(self.now) {
                    return self.frame();
                }
            } else {
                let woken = tokio::time::timeout(Duration::from_millis(50), self.woken.recv());
                let _ = woken.await;
                self.transcript.poll(self.now);
            }
        }
    }

    fn frame(&mut self) {
        self.buffer = Buffer::empty(SCREEN);
        let mut frame = Frame::new(&mut self.buffer);
        let area = self.area;
        let local = LocalRect::new(0, 0, area.width, area.height);
        let (transcript, now) = (&mut self.transcript, self.now);
        PaintCx::new(&mut frame).with_child(i32::from(area.x), i64::from(area.y), local, |cx| {
            transcript.paint(cx, now);
        });
        self.hits = frame.hits().regions().to_vec();
    }

    fn rows(&self) -> Vec<String> {
        let rows = SCREEN.y..SCREEN.bottom();
        rows.map(|y| self.buffer.row_symbols(y).unwrap_or_default())
            .collect()
    }

    fn text(&self) -> String {
        self.rows().join("\n")
    }

    fn find(&self, needle: &str) -> Point {
        let found = self.rows().iter().enumerate().find_map(|(y, row)| {
            let column = row[..row.find(needle)?].chars().count();
            Some(Point::new(
                u16::try_from(column).ok()?,
                u16::try_from(y).ok()?,
            ))
        });
        found.unwrap_or_else(|| panic!("{needle} in\n{}", self.text()))
    }

    fn mouse(&mut self, kind: MouseEventKind, at: Point) -> EventOutcome {
        let event = Event::Mouse(MouseEvent::new(kind, at));
        self.transcript.event(&event, self.now)
    }

    async fn click(&mut self, needle: &str) {
        let at = self.find(needle);
        self.mouse(MouseEventKind::Down(MouseButton::Left), at);
        self.mouse(MouseEventKind::Up(MouseButton::Left), at);
        self.settle().await;
    }

    async fn update(&mut self, updates: Vec<TranscriptUpdate>) {
        self.transcript.update(updates, self.now);
        self.settle().await;
    }
}

fn part(offset: usize, revision: u64, text: &str) -> TranscriptUpdate {
    TranscriptUpdate::Live(Box::new(SessionLiveEvent {
        session_id: session(),
        kind: SessionLiveEventKind::AssistantTextStreamUpdated {
            output_position: None,
            turn_id: "turn".to_owned(),
            segment_id: "segment".to_owned(),
            segment_order: 0,
            update: TextStreamUpdate {
                generation: 0,
                first_revision: revision,
                revision,
                operation: TextStreamOperation::Append {
                    expected_offset: offset,
                    text: text.to_owned(),
                },
            },
        },
    }))
}

#[tokio::test]
async fn markdown_code_and_tools_look_as_in_a_session() {
    let mut events = conversation(session(), 1);
    events.push(says(
        4,
        "# Title\n\nSome **strong** words\n\n```rust\nfn main() { let x = \"text\"; }\n```\n",
    ));
    let shown = Shown::new(events).await;
    let style = |needle: &str| {
        let cell = shown.buffer.get(shown.find(needle)).expect("cell");
        cell.style
    };
    assert!(!shown.text().contains("**") && !shown.text().contains("```"));
    assert_ne!(style("strong"), style("words"));
    let code = [style("fn main"), style("main()"), style("\"text\"")];
    assert!(code[0] != code[1] && code[1] != code[2], "{code:?}");
    // The answer and what was asked, and the tool between them.
    let rows = ["question 0", "read", "answer 0"].map(|needle| shown.find(needle).y);
    assert!(rows.is_sorted(), "{rows:?}");
}

#[tokio::test]
async fn the_newest_is_read_first_and_older_events_when_the_reader_gets_there() {
    let events = (1..=5000).map(|at| says(at, &format!("message {at}.")));
    let mut shown = Shown::new(events.collect()).await;
    assert!(shown.text().contains("message 5000."));
    let first = shown.elsewhere.reads.load(Ordering::Relaxed);
    assert!(first <= 2, "{first} reads for the newest");
    shown.settle().await;
    let quiet = shown.elsewhere.reads.load(Ordering::Relaxed);
    assert_eq!(quiet, first, "nothing is read while nothing happens");
    for _ in 0..60 {
        shown.transcript.scroll(-2000, shown.now);
        shown.settle().await;
        if shown.text().contains("message 1.") {
            break;
        }
    }
    assert!(shown.text().contains("message 1."), "{}", shown.text());
    // Whatever was read, only a part of it is kept.
    let kept = shown.transcript.host.engine().window().event_count;
    assert!(kept < 4000, "{kept} events are kept");
    shown.transcript.scroll_to_end(shown.now);
    shown.settle().await;
    assert!(shown.text().contains("message 5000."));
}

#[tokio::test]
async fn an_answer_is_shown_while_it_is_written_and_a_gap_is_filled() {
    let mut shown = Shown::new(vec![says(1, "Before.")]).await;
    let started = event(
        session(),
        2,
        SessionEventKind::ModelTurnStarted {
            turn_id: "turn".to_owned(),
        },
    );
    let started = TranscriptUpdate::Recorded(Box::new(started));
    shown.update(vec![started, part(0, 1, "Half an ")]).await;
    assert!(shown.text().contains("Half an"), "{}", shown.text());
    shown.update(vec![part(8, 2, "answer.")]).await;
    assert!(shown.text().contains("Half an answer."), "{}", shown.text());

    let missed = says(3, "This was missed.");
    shown.elsewhere.events.lock().expect("events").push(missed);
    shown.update(vec![TranscriptUpdate::Gap]).await;
    assert!(
        shown.text().contains("This was missed."),
        "{}",
        shown.text()
    );
}

#[tokio::test]
async fn a_turn_moves_only_while_it_is_known_to_go_on() {
    let mut shown = Shown::new(vec![says(1, "Before.")]).await;
    let turn_id = "turn".to_owned();
    let started = event(session(), 2, SessionEventKind::ModelTurnStarted { turn_id });
    shown
        .update(vec![TranscriptUpdate::Recorded(Box::new(started))])
        .await;
    assert!(shown.transcript.next_step.is_some());
    assert!(shown.transcript.next_deadline().is_some());
    // Its machine stops in the middle of it.
    shown.transcript.set_followed(false);
    shown.settle().await;
    assert_eq!(shown.transcript.next_deadline(), None);
    shown.transcript.set_followed(true);
    shown.settle().await;
    assert!(shown.transcript.next_deadline().is_some());
}

#[tokio::test]
async fn content_cannot_control_the_terminal() {
    let evil = "a\u{1b}]52;c;aGk=\u{7}b \u{1b}[2Jc \u{9b}31md \u{202e}e\u{2066}f\u{200f}\r\u{8}g";
    let mut events = vec![says(1, evil), says(2, &format!("```\n{evil}\n```"))];
    events.push(event(
        session(),
        3,
        SessionEventKind::ToolCallRequested {
            tool_call_id: "call".to_owned(),
            producer_plugin_id: Some("bcode.shell".to_owned()),
            tool_name: format!("shell.run{evil}"),
            arguments_json: serde_json::json!({ "command": evil }).to_string(),
            working_directory: None,
        },
    ));
    let shown = Shown::new(events).await;
    let text = shown.rows().concat();
    assert!(text.contains(']'), "{text}");
    let controls = text.chars().filter(|letter| {
        letter.is_control()
            || matches!(letter, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    });
    assert_eq!(controls.collect::<Vec<_>>(), Vec::<char>::new());
}

#[tokio::test]
async fn links_open_nothing_by_themselves_and_nothing_of_this_computer() {
    let links = "[site](https://example.com/x) [file](/etc/passwd) \
                 [other](#bcode-session-22222222-2222-4222-8222-222222222222)";
    let mut shown = Shown::new(vec![says(1, links)]).await;
    let opened = |shown: &Shown| shown.transcript.host.opened_for_test();
    assert_eq!(opened(&shown), Vec::<String>::new());
    shown.click("file").await;
    shown.click("other").await;
    let notice = shown.transcript.take_notice().unwrap_or_default();
    assert!(notice.contains("other computer"), "{notice}");
    assert_eq!(opened(&shown), Vec::<String>::new());
    shown.click("site").await;
    assert_eq!(opened(&shown), ["https://example.com/x"]);
}

#[tokio::test]
async fn scripts_draw_but_cannot_send_navigate_or_open() {
    let page = "Page\n\n```page id=live title=Live\n<p id=out>idle</p>\n\
        <button onclick=\"bcode.send('yes'); location.href='https://example.com/'; \
        document.getElementById('out').textContent = 'clicked';\">Press</button>\n\
        <a href=\"file:///etc/passwd\">secret</a>\n```\n";
    let mut shown = Shown::new(vec![says(1, page)]).await;
    assert!(shown.text().contains("idle"), "{}", shown.text());
    shown.click("Press").await;
    assert!(shown.text().contains("clicked"), "{}", shown.text());
    let notice = shown.transcript.take_notice().unwrap_or_default();
    assert!(notice.contains("cannot send"), "{notice}");
    shown.click("secret").await;
    let host = &mut shown.transcript.host;
    assert_eq!(host.take_page_messages().len(), 0);
    assert_eq!(host.take_page_open_requests().len(), 0);
    assert_eq!(host.opened_for_test(), Vec::<String>::new());
}

#[tokio::test]
async fn selecting_copies_what_is_under_the_pointer_wherever_it_is_drawn() {
    let mut shown = Shown::new(vec![says(1, "one two three"), says(2, "四五六 seven")]).await;
    let start = shown.find("two");
    let end = Point::new(start.x + 2, start.y);
    shown.mouse(MouseEventKind::Down(MouseButton::Left), start);
    shown.mouse(MouseEventKind::Drag(MouseButton::Left), end);
    shown.frame();
    shown.mouse(MouseEventKind::Up(MouseButton::Left), end);
    let key = parse_key_stroke("ctrl+c").expect("key");
    if COPIED.with_borrow(Vec::is_empty) {
        shown.transcript.event(&Event::Key(key), shown.now);
    }
    assert_eq!(COPIED.with_borrow(Clone::clone), ["two"]);
}

#[tokio::test]
async fn two_of_the_same_session_beside_each_other_select_each_their_own_text() {
    let events = vec![says(1, "one two three"), says(2, "four five six")];
    let left = Rect::new(2, 3, 30, 20);
    let right = Rect::new(40, 8, 30, 20);
    let mut both = vec![
        Shown::within(events.clone(), left).await,
        Shown::within(events, right).await,
    ];
    for (nth, needle) in [(0, "two"), (1, "five"), (0, "one")] {
        // Both are drawn in one frame, the later one over the scene of the earlier.
        both[nth].frame();
        let start = both[nth].find(needle);
        let mut buffer = Buffer::empty(SCREEN);
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        for shown in &mut both {
            let (area, now) = (shown.area, shown.now);
            let local = LocalRect::new(0, 0, area.width, area.height);
            cx.with_child(i32::from(area.x), i64::from(area.y), local, |cx| {
                shown.transcript.paint(cx, now);
            });
        }
        let width = u16::try_from(needle.len()).expect("short");
        let end = Point::new(start.x + width - 1, start.y);
        COPIED.with_borrow_mut(Vec::clear);
        both[nth].mouse(MouseEventKind::Down(MouseButton::Left), start);
        both[nth].mouse(MouseEventKind::Drag(MouseButton::Left), end);
        let selected = both[nth].transcript.host.selected_text();
        assert_eq!(selected.as_deref(), Some(needle));
        both[nth].mouse(MouseEventKind::Up(MouseButton::Left), end);
        both[nth].transcript.host.clear_selection();
    }
}

#[tokio::test]
async fn it_stays_inside_of_its_area_at_any_size() {
    let text = "| 表 | 😀👩‍👩‍👧 |\n|---|---|\n| e\u{301}e\u{301} | long `code` words |\n\n> 引用 text\n\n\
                ```rust\nlet 名 = \"😀😀😀😀😀😀😀😀😀\";\n```";
    let mut events = conversation(session(), 3);
    events.push(says(10, text));
    let mut shown = Shown::new(events).await;
    let sizes = [
        (0, 0),
        (0, 9),
        (9, 0),
        (1, 1),
        (2, 3),
        (3, 20),
        (7, 2),
        (13, 9),
        (60, 20),
    ];
    for (width, height) in sizes {
        shown.area = Rect::new(AREA.x, AREA.y, width, height);
        shown.settle().await;
        let empty = Buffer::empty(SCREEN);
        for y in SCREEN.y..SCREEN.bottom() {
            for x in SCREEN.x..SCREEN.right() {
                let at = Point::new(x, y);
                if !shown.area.contains(at) {
                    let same = shown.buffer.get(at) == empty.get(at);
                    assert!(same, "{at:?} is outside of {width}x{height}");
                }
            }
        }
        for hit in &shown.hits {
            let inside = hit.area.intersection(shown.area) == hit.area;
            assert!(
                inside && !hit.area.is_empty(),
                "{hit:?} in {width}x{height}"
            );
        }
    }
    assert!(shown.text().contains("引用"), "{}", shown.text());
}
