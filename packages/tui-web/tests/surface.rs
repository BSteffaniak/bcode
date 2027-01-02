//! Browser surface behaviour over the V2 transcript engine: the transcript is fed bounded
//! history pages and live batches (answered here by an in-memory canonical event log), the
//! non-transcript state arrives as snapshots without transcript items, and every assertion
//! goes through the committed frame, its hit regions, its selection scene and the intents the
//! surface emits.
use bcode_session_models::{SessionEvent, SessionHistoryDirection, SessionHistoryQuery, SessionId};
use bcode_session_view_models::{SessionViewSnapshot, TranscriptViewItemId};
use bcode_tui_components::answer_guard::READ_TIME;
use bcode_tui_web::SessionSurface;
use bmux_tui::geometry::Rect;

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const EPOCH: &str = "00000000-0000-4000-8000-000000000002";
const FEED_EPOCH: &str = "00000000-0000-4000-8000-000000000003";
const ITEM_HIT: &str = "bcode-web/transcript-item:";
const LATEST: &str = "bcode-web/latest";

fn session_id() -> SessionId {
    SESSION.parse().unwrap()
}

/// One canonical event of the test session.
fn event(sequence: u64, kind: serde_json::Value) -> SessionEvent {
    serde_json::from_value(serde_json::json!({
        "schema_version": bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        "sequence": sequence, "timestamp_ms": sequence, "session_id": SESSION, "kind": kind,
    }))
    .unwrap()
}

fn user(sequence: u64, text: &str) -> SessionEvent {
    event(
        sequence,
        serde_json::json!({"user_message": {"client_id": EPOCH, "text": text}}),
    )
}

fn assistant(sequence: u64, text: &str) -> SessionEvent {
    event(
        sequence,
        serde_json::json!({"assistant_message": {"text": text}}),
    )
}

/// A finished tool call whose result is `artifact`.
fn tool(first: u64, call: &str, producer: &str, artifact: serde_json::Value) -> Vec<SessionEvent> {
    vec![
        event(
            first,
            serde_json::json!({"tool_call_requested": {"tool_call_id": call,
                "producer_plugin_id": producer, "tool_name": "tool", "arguments_json": "{}"}}),
        ),
        event(
            first + 1,
            serde_json::json!({"tool_invocation_result_recorded": {"record": {
                "invocation_id": call, "model_output": "", "is_error": false,
                "result": {"type": "artifact", "artifact": artifact["artifact"]}}}}),
        ),
    ]
}

/// The snapshot envelope of `snapshot` (the variant without transcript items).
fn envelope(
    revision: u64,
    snapshot: &SessionViewSnapshot,
    policy: Option<&serde_json::Value>,
) -> String {
    let mut value = serde_json::json!({
        "schema_version": 1, "epoch": EPOCH, "revision": revision, "snapshot": snapshot,
    });
    if let Some(policy) = policy {
        value["policy"] = policy.clone();
    }
    value.to_string()
}

fn empty_snapshot() -> SessionViewSnapshot {
    let mut snapshot = SessionViewSnapshot::empty();
    snapshot.session_id = Some(session_id());
    snapshot
}

fn visual_policy(revision: &str, plugin: &str) -> serde_json::Value {
    serde_json::json!({"schema_version":1,"revision":revision,"styles":{},"bindings":[],
        "visual_policy":{"enabled_plugins":[plugin],"preferred":[],"disabled":[]}})
}

/// The in-memory canonical log the feed routes answer from.
struct Log {
    events: Vec<SessionEvent>,
    offset: u64,
}

impl Log {
    const fn new(events: Vec<SessionEvent>) -> Self {
        Self { events, offset: 0 }
    }

    /// Answer one bounded history read exactly as the daemon's indexed read does.
    fn page(&self, query: SessionHistoryQuery) -> serde_json::Value {
        let (events, has_more): (Vec<&SessionEvent>, bool) = match query.direction {
            SessionHistoryDirection::Backward => {
                let cursor = query.cursor.map_or(u64::MAX, |cursor| cursor.sequence);
                let before = self
                    .events
                    .iter()
                    .filter(|event| event.sequence <= cursor)
                    .collect::<Vec<_>>();
                let skip = before.len().saturating_sub(query.limit);
                (before[skip..].to_vec(), skip > 0)
            }
            SessionHistoryDirection::Forward => {
                let cursor = query.cursor.map_or(0, |cursor| cursor.sequence);
                let after = self
                    .events
                    .iter()
                    .filter(|event| event.sequence >= cursor)
                    .collect::<Vec<_>>();
                let more = after.len() > query.limit;
                (after.into_iter().take(query.limit).collect(), more)
            }
        };
        serde_json::json!({"schema_version": 1, "page": {
            "session_id": SESSION, "events": events, "has_more": has_more}})
    }

    /// A live batch of `events` (appended to the log) after the current cursor.
    fn live(&mut self, continuity: &str, events: Vec<SessionEvent>) -> String {
        self.offset += events.len() as u64;
        let body = serde_json::json!({
            "schema_version": 1, "continuity": continuity,
            "cursor": {"epoch": FEED_EPOCH, "offset": self.offset},
            "events": events.iter().map(|event| serde_json::json!({"type": "durable", "event": event})).collect::<Vec<_>>(),
            "more": false,
        })
        .to_string();
        self.events.extend(events);
        body
    }
}

/// Answer every history read the surface claims from `log`. Returns the queries answered.
fn pump(surface: &mut SessionSurface, log: &Log) -> Vec<SessionHistoryQuery> {
    let mut answered = Vec::new();
    while let Some(claim) = surface.next_host_request().unwrap() {
        let claim: serde_json::Value = serde_json::from_str(&claim).unwrap();
        assert_eq!(claim["route"], "/api/session-view/history-page");
        let body: serde_json::Value =
            serde_json::from_str(claim["body"].as_str().unwrap()).unwrap();
        assert_eq!(body["session_id"], SESSION);
        let query: SessionHistoryQuery = serde_json::from_value(body["query"].clone()).unwrap();
        answered.push(query);
        surface
            .accept_history_page(
                claim["claim"].as_str().unwrap(),
                &log.page(query).to_string(),
            )
            .unwrap();
        assert!(answered.len() < 64, "bounded reads");
    }
    answered
}

/// A surface subscribed to the live feed and attached to `log`'s tail window.
fn mounted(
    width: u16,
    height: u16,
    log: &mut Log,
    policy: Option<&serde_json::Value>,
) -> SessionSurface {
    let mut surface = SessionSurface::new(SESSION.into(), width, height).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), policy))
        .unwrap();
    let subscription: serde_json::Value =
        serde_json::from_str(&surface.live_request().unwrap()).unwrap();
    assert_eq!(subscription, serde_json::json!({"session_id": SESSION}));
    surface.accept_live(&log.live("start", Vec::new())).unwrap();
    assert!(
        !pump(&mut surface, log).is_empty(),
        "attach loads the tail window"
    );
    surface
}

#[derive(Default)]
struct Frame {
    rows: Vec<String>,
    hits: Vec<(String, Rect)>,
    images: Vec<bmux_tui::image::ImagePlacement>,
}

impl Frame {
    fn text(&self) -> String {
        self.rows.join("\n")
    }

    fn hit(&self, id: &str) -> Option<Rect> {
        self.hits
            .iter()
            .find(|(hit, _)| hit == id)
            .map(|(_, area)| *area)
    }

    /// The smallest item hit containing cell (`x`, `y`).
    fn item_hit_at(&self, x: u16, y: u16) -> Option<Rect> {
        self.item_hits()
            .into_iter()
            .filter(|area| area.contains(bmux_tui::geometry::Point::new(x, y)))
            .min_by_key(|area| u32::from(area.width) * u32::from(area.height))
    }

    fn item_hits(&self) -> Vec<Rect> {
        self.hits
            .iter()
            .filter(|(id, _)| id.starts_with(ITEM_HIT))
            .map(|(_, area)| *area)
            .collect()
    }

    /// Cell of the first occurrence of `text`.
    fn find(&self, text: &str) -> Option<(u16, u16)> {
        self.rows.iter().enumerate().find_map(|(y, row)| {
            let byte = row.find(text)?;
            let column = row[..byte].chars().count();
            Some((u16::try_from(column).ok()?, u16::try_from(y).ok()?))
        })
    }
}

fn present(surface: &mut SessionSurface) -> Frame {
    let mut frame = Frame::default();
    surface
        .present::<()>(|prepared| {
            frame.rows = (0..prepared.buffer().area().height)
                .map(|y| prepared.buffer().row_symbols(y).unwrap_or_default())
                .collect();
            frame.hits = prepared
                .hits()
                .regions()
                .iter()
                .map(|hit| (hit.id.as_str().to_owned(), hit.area))
                .collect();
            frame.images = prepared.image_scene().placements().cloned().collect();
            Ok(())
        })
        .unwrap();
    frame
}

fn pointer(surface: &mut SessionSurface, action: &str, x: u16, y: u16, buttons: u8) {
    surface
        .input(
            &serde_json::json!({"type":"pointer","action":action,"x":x,"y":y,"button":0,"buttons":buttons})
                .to_string(),
        )
        .unwrap();
}

fn click(surface: &mut SessionSurface, area: Rect) {
    pointer(surface, "down", area.x, area.y, 1);
    pointer(surface, "up", area.x, area.y, 0);
}

fn intents(surface: &mut SessionSurface) -> serde_json::Value {
    serde_json::from_str(&surface.take_intents().unwrap()).unwrap()
}

fn key(surface: &mut SessionSurface, key: &str, ctrl: bool) -> bool {
    surface
        .input(&serde_json::json!({"type":"key","key":key,"code":key,"ctrl":ctrl}).to_string())
        .unwrap()
}

/// Answer reads and fire timers (motion frames, paced text) until the transcript is idle.
fn settle(surface: &mut SessionSurface, log: &Log) {
    for _ in 0..200 {
        let reads = pump(surface, log);
        let _ = present(surface);
        match surface.next_deadline_ms() {
            Some(wait) => {
                std::thread::sleep(std::time::Duration::from_secs_f64(wait.min(50.0) / 1000.0));
                let _ = surface.advance();
            }
            None if reads.is_empty() => return,
            None => {}
        }
    }
    panic!("the transcript did not settle");
}

/// A long conversation: `turns` user/assistant pairs with tall Markdown replies.
fn conversation(turns: u64) -> Vec<SessionEvent> {
    (0..turns)
        .flat_map(|turn| {
            [
                user(turn * 2 + 1, &format!("question {turn}")),
                assistant(
                    turn * 2 + 2,
                    &format!("{}Window {turn} reply", "content\n\n".repeat(3)),
                ),
            ]
        })
        .collect()
}

#[test]
fn history_traversal_pages_older_turns_then_returns_to_the_tail() {
    let mut log = Log::new(conversation(400));
    let mut surface = mounted(40, 12, &mut log, None);
    let frame = present(&mut surface);
    assert!(
        frame.text().contains("Window 399 reply"),
        "{}",
        frame.text()
    );
    // Reading upward pages older history through the shared loader: each read is bounded
    // and strictly before the resident window.
    let mut older = Vec::new();
    for _ in 0..2000 {
        key(&mut surface, "PageUp", false);
        older.extend(pump(&mut surface, &log));
        if present(&mut surface).text().contains("question 0 ") {
            break;
        }
    }
    let frame = present(&mut surface);
    assert!(frame.text().contains("question 0 "), "{}", frame.text());
    assert!(!older.is_empty());
    for query in &older {
        assert!(query.limit <= 512);
        if query.limit > 1 {
            assert_eq!(query.direction, SessionHistoryDirection::Backward);
            assert!(query.cursor.is_some_and(|cursor| cursor.sequence < 800));
        }
    }
    // The latest content is one jump away, loading the tail when it was evicted.
    let bar = frame
        .hit(LATEST)
        .expect("the latest bar while reading history");
    click(&mut surface, bar);
    settle(&mut surface, &log);
    let frame = present(&mut surface);
    assert!(
        frame.text().contains("Window 399 reply"),
        "{}",
        frame.text()
    );
    assert!(frame.hit(LATEST).is_none(), "following again");
}

#[test]
fn foreign_history_pages_are_rejected_and_the_read_is_retried() {
    let mut log = Log::new(conversation(4));
    let mut surface = SessionSurface::new(SESSION.into(), 40, 12).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    surface.accept_live(&log.live("start", Vec::new())).unwrap();
    let claim: serde_json::Value =
        serde_json::from_str(&surface.next_host_request().unwrap().unwrap()).unwrap();
    let claim = claim["claim"].as_str().unwrap().to_owned();
    let foreign = serde_json::json!({"schema_version": 1, "page": {
        "session_id": FEED_EPOCH, "events": [], "has_more": false}});
    assert!(
        !surface
            .accept_history_page(&claim, &foreign.to_string())
            .unwrap()
    );
    assert!(
        surface
            .accept_history_page(&claim, &foreign.to_string())
            .is_err(),
        "an answered claim is stale"
    );
    assert!(
        surface.next_host_request().unwrap().is_none(),
        "backing off"
    );
    let wait = surface.next_deadline_ms().expect("retry scheduled");
    assert!(wait > 0.0 && wait <= 250.0, "{wait}");
    std::thread::sleep(std::time::Duration::from_millis(260));
    assert!(surface.advance());
    assert!(
        !pump(&mut surface, &log).is_empty(),
        "the window is re-read"
    );
    assert!(present(&mut surface).text().contains("Window 3 reply"));
}

#[test]
fn live_batches_apply_in_order_and_a_gap_reloads_the_tail() {
    let mut log = Log::new(conversation(2));
    let mut surface = mounted(60, 16, &mut log, None);
    assert!(present(&mut surface).text().contains("Window 1 reply"));
    let request: serde_json::Value =
        serde_json::from_str(&surface.live_request().unwrap()).unwrap();
    assert_eq!(
        request["cursor"],
        serde_json::json!({"epoch": FEED_EPOCH, "offset": 0})
    );
    let batch = log.live(
        "continuous",
        vec![user(5, "live question"), assistant(6, "live answer")],
    );
    assert!(surface.accept_live(&batch).unwrap());
    assert!(
        pump(&mut surface, &log).is_empty(),
        "a live window needs no read"
    );
    let frame = present(&mut surface);
    assert!(frame.text().contains("live answer"), "{}", frame.text());
    // Re-delivered durable events are duplicates, never applied twice.
    let replay = serde_json::json!({"schema_version":1,"continuity":"continuous",
        "cursor":{"epoch":FEED_EPOCH,"offset":2},
        "events":[{"type":"durable","event":assistant(6, "live answer")}],"more":false});
    let _ = surface.accept_live(&replay.to_string()).unwrap();
    assert_eq!(
        present(&mut surface).text().matches("live answer").count(),
        1
    );
    // A gap reloads the tail window, which brings the missed events.
    log.events.push(assistant(7, "missed while detached"));
    let gap = log.live("gap", Vec::new());
    assert!(surface.accept_live(&gap).unwrap());
    let reads = pump(&mut surface, &log);
    assert_eq!(reads[0].direction, SessionHistoryDirection::Backward);
    assert!(reads[0].cursor.is_none(), "the tail");
    assert!(
        present(&mut surface)
            .text()
            .contains("missed while detached")
    );
    assert!(
        surface
            .accept_live(r#"{"schema_version":1,"error":"browser_busy"}"#)
            .is_err()
    );
    assert!(
        surface
            .accept_live(r#"{"schema_version":2,"error":"x"}"#)
            .is_err()
    );
}

#[test]
fn canonical_artifact_image_is_admitted_to_real_bmux_scene_and_stale_resize_is_rejected() {
    let image = serde_json::json!({"artifact":{"artifact_id":"image-artifact","producer_plugin_id":"image","schema":"image","schema_version":1,
        "refs":[{"key":"image","content_type":"image/png","byte_len":4}]},"generic_payload":{}});
    let diff = serde_json::json!({"artifact":{"artifact_id":"diff-b-artifact","producer_plugin_id":"bcode.filesystem","schema":"bcode.filesystem.batch","schema_version":1,
        "refs":[{"key":"file-0-old","content_type":"application/octet-stream","byte_len":4}]},
        "generic_payload":{"path":"b.rs","old_text":"old","new_text":"new"}});
    let mut events = vec![user(1, "show it")];
    events.extend(tool(2, "call", "image", image));
    let mut log = Log::new(events);
    let mut surface = mounted(80, 20, &mut log, None);
    let item = TranscriptViewItemId::tool("call");
    let item = item.get();
    assert!(surface.prepare_image(item, "image"));
    surface.resize(40, 20).unwrap();
    assert!(
        !surface.accept_image(vec![255, 0, 0, 255], 1, 1),
        "stale width"
    );
    assert!(surface.prepare_image(item, "image"));
    assert!(!surface.accept_image(vec![255], 1, 1), "malformed pixels");
    assert!(surface.prepare_image(item, "image"));
    assert!(surface.accept_image(vec![255, 0, 0, 255], 1, 1));
    let frame = present(&mut surface);
    assert_eq!(frame.images.len(), 1, "{}", frame.text());
    assert!(
        !surface.accept_image(vec![255, 0, 0, 255], 1, 1),
        "consumed"
    );
    // Accepting an unrelated producer artifact must not evict decoded image A.
    let batch = log.live(
        "continuous",
        tool(4, "diff-b-call", "bcode.filesystem", diff),
    );
    surface.accept_live(&batch).unwrap();
    surface.resize(40, 60).unwrap();
    let policy = visual_policy("image-plus-diff", "bcode.filesystem");
    surface
        .accept_snapshot(&envelope(2, &empty_snapshot(), Some(&policy)))
        .unwrap();
    // Policy installation re-routes visuals; decode A against that exact policy.
    assert!(surface.prepare_image(item, "image"));
    assert!(surface.accept_image(vec![255, 0, 0, 255], 1, 1));
    let before = present(&mut surface).images;
    assert_eq!(before.len(), 1);
    let claim: serde_json::Value =
        serde_json::from_str(&surface.next_visual_artifact(0).unwrap().unwrap()).unwrap();
    let request: serde_json::Value =
        serde_json::from_str(claim["request_json"].as_str().unwrap()).unwrap();
    assert_eq!(request["artifact_id"], "diff-b-artifact");
    let response = serde_json::json!({"artifact_id":"diff-b-artifact","reference_key":"file-0-old","content_type":"application/octet-stream",
        "offset":0,"total_bytes":4,"bytes":[111,108,100,10],"reference_revision":1,"finalized":true}).to_string();
    assert!(
        surface
            .accept_visual_artifact_claim(claim["claim"].as_str().unwrap(), &response, 1)
            .unwrap()
    );
    assert_eq!(present(&mut surface).images, before);
    // Preservation is not blanket validity: the decode belongs to one body width, so a
    // resize that changes it removes the decoded projection until a fresh decode is admitted.
    surface.resize(60, 60).unwrap();
    assert!(present(&mut surface).images.is_empty());
    surface.resize(40, 60).unwrap();
    assert!(present(&mut surface).images.is_empty(), "never resurrected");
    surface.resize(0, 0).unwrap();
    assert!(present(&mut surface).images.is_empty());
}

#[test]
fn committed_markdown_links_and_selected_code_copy_emit_narrow_platform_intents() {
    let mut log = Log::new(vec![
        user(1, "links"),
        // The code block follows the link (and its inserted readable destination) in one
        // message: copy still maps to the code's own source bytes.
        assistant(2, "[safe](https://example.com)\n\n```\nlet x = 1;\n```"),
    ]);
    let mut surface = mounted(80, 20, &mut log, None);
    let frame = present(&mut surface);
    let (x, y) = frame.find("safe").expect("link painted");
    let link = frame.item_hit_at(x, y).expect("link region");
    click(&mut surface, link);
    let sent = intents(&mut surface);
    assert_eq!(sent[0]["type"], "navigate");
    assert_eq!(sent[0]["url"], "https://example.com/");
    // Copy is the logical source of a selection over the code block.
    let frame = present(&mut surface);
    let (x, y) = frame.find("let x = 1;").expect("code painted");
    pointer(&mut surface, "down", x, y, 1);
    pointer(&mut surface, "move", x + 9, y, 1);
    pointer(&mut surface, "up", x + 9, y, 0);
    assert_eq!(surface.selected_text().as_deref(), Some("let x = 1;"));
    surface
        .input(r#"{"type":"key","key":"C","code":"KeyC","ctrl":true,"shift":true}"#)
        .unwrap();
    assert!(
        surface
            .take_clipboard()
            .is_some_and(|text| text.contains("let x = 1;"))
    );
    let frame = present(&mut surface);
    let (x, y) = frame.find("safe").expect("link painted");
    let link = frame.item_hit_at(x, y).expect("link region");
    // Even unchanged items cannot reuse controls after a new local preparation until its
    // geometry has successfully committed.
    surface.resize(80, 20).unwrap();
    click(&mut surface, link);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert!(surface.present(|_| Err::<(), _>("output failed")).is_err());
    click(&mut surface, link);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    click(&mut surface, link);
    assert_eq!(intents(&mut surface)[0]["type"], "navigate");
}

#[test]
fn resolved_policy_editor_chord_and_unknown_enter_are_admitted_without_default_fallback() {
    use bcode_tui_web::{
        BrowserBinding, BrowserEditorCommand, BrowserMotion, BrowserPolicy, BrowserResolvedBinding,
        BrowserStroke,
    };
    let stroke = |key: &str, ctrl| BrowserStroke {
        key: key.into(),
        ctrl,
        alt: false,
        shift: false,
        meta: false,
    };
    let mut policy = BrowserPolicy {
        schema_version: 1,
        revision: "native-1".into(),
        ..BrowserPolicy::default()
    };
    policy.bindings = vec![
        BrowserBinding {
            scope: "chat".into(),
            chord: vec![stroke("Enter", false)],
            multi_tap: None,
            binding: BrowserResolvedBinding::Host {
                action: "unknown.action".into(),
            },
        },
        BrowserBinding {
            scope: "chat".into(),
            chord: vec![stroke("ArrowLeft", false)],
            multi_tap: None,
            binding: BrowserResolvedBinding::Editor {
                command: BrowserEditorCommand::Move(BrowserMotion::Left),
            },
        },
        BrowserBinding {
            scope: "chat".into(),
            chord: vec![stroke("x", true), stroke("s", true)],
            multi_tap: None,
            binding: BrowserResolvedBinding::Host {
                action: "tui.input.submitSteering".into(),
            },
        },
    ];
    let mut surface = SessionSurface::new(SESSION.into(), 80, 12).unwrap();
    let policy = serde_json::to_value(&policy).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), Some(&policy)))
        .unwrap();
    let _ = present(&mut surface);
    surface.input(r#"{"type":"text","text":"abc"}"#).unwrap();
    assert!(!key(&mut surface, "Enter", false));
    assert_eq!(surface.draft(), "abc");
    surface
        .input(r#"{"type":"key","key":"ArrowLeft","code":"ArrowLeft"}"#)
        .unwrap();
    surface.input(r#"{"type":"text","text":"X"}"#).unwrap();
    assert_eq!(surface.draft(), "abXc");
    assert!(!key(&mut surface, "x", true));
    assert!(key(&mut surface, "s", true));
}

#[test]
fn a_message_fills_only_an_empty_composer_and_is_not_submitted() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 12).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    let _ = present(&mut surface);
    assert!(surface.fill_composer("[page ask sent]\nship it\n"));
    assert_eq!(surface.draft(), "[page ask sent]\nship it\n");
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert!(!surface.fill_composer("another"));
    assert_eq!(surface.draft(), "[page ask sent]\nship it\n");
}

fn question_interaction(
    id: &str,
    question: &str,
) -> bcode_session_view_models::InteractionViewSummary {
    let request = bcode_question_plugin::parse_question_request(serde_json::json!({
        "questions": [{"question": question, "options":[{"label":"One","value":"one"}], "custom":false}]
    }))
    .unwrap();
    let controller =
        bcode_question_plugin::presentation::QuestionInteractionController::new(request);
    serde_json::from_value(serde_json::json!({
        "interaction_id": id, "producer_id": "bcode.question", "exchange_schema": "bcode.question.request",
        "exchange_schema_version": 1, "kind": "bcode.question", "tool_call_id": null, "title": null,
        "required": true, "snapshot": controller.snapshot(), "resolved": false, "resolution": null
    }))
    .unwrap()
}

#[test]
fn shared_question_requires_committed_snapshot_and_emits_only_canonical_semantic_input() {
    let mut snapshot = empty_snapshot();
    snapshot
        .interactions
        .push(question_interaction("q1", "Choose 日本語🦀é"));
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let activate = r#"{"type":"key","key":"Enter","code":"Enter"}"#;
    surface.input(activate).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let shown = web_time::Instant::now();
    surface.set_question_clock(shown);
    let _ = present(&mut surface);
    surface.set_question_clock(shown + READ_TIME);
    // A failed repaint of the same checkpoint must not revoke the input
    // authority of the still-visible committed question.
    assert!(
        surface
            .present(|_| Err::<(), _>("same-scene output failed"))
            .is_err()
    );
    assert!(!surface.input(activate).unwrap());
    let sent = intents(&mut surface);
    assert_eq!(sent.as_array().unwrap().len(), 1);
    let action: serde_json::Value =
        serde_json::from_str(sent[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(action["type"], "interaction");
    assert_eq!(action["interaction_id"], "q1");
    assert_eq!(action["input"]["type"], "activate");
    surface.input(activate).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    snapshot.interactions[0].interaction_id = "q2".into();
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    assert!(surface.present(|_| Err::<(), _>("output failed")).is_err());
    surface.input(activate).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    for (width, height) in [(0, 0), (1, 1), (2, 2), (80, 20)] {
        surface.resize(width, height).unwrap();
        let _ = present(&mut surface);
    }
    snapshot.interactions[0].resolved = true;
    surface
        .accept_snapshot(&envelope(3, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    surface
        .input(r#"{"type":"text","text":"composer restored"}"#)
        .unwrap();
    assert_eq!(surface.draft(), "composer restored");
}

#[test]
fn input_in_flight_does_not_answer_a_question_that_was_not_read() {
    let mut snapshot = empty_snapshot();
    snapshot
        .interactions
        .push(question_interaction("q1", "Delete it?"));
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let shown = web_time::Instant::now();
    surface.set_question_clock(shown);
    let (x, y) = present(&mut surface).find("One").expect("option painted");
    let option = Rect::new(x, y, 1, 1);

    // What is being typed goes on in the composer, and starts the time over.
    surface.input(r#"{"type":"text","text":"fix it"}"#).unwrap();
    surface.set_question_clock(shown + READ_TIME * 2 / 3);
    surface.input(r#"{"type":"text","text":" now"}"#).unwrap();
    surface.set_question_clock(shown + READ_TIME * 4 / 3);
    click(&mut surface, option);
    assert_eq!(surface.draft(), "fix it now");
    assert_eq!(surface.take_intents().unwrap(), "[]");

    // Another question in its place has to be read first as well.
    surface.set_question_clock(shown + READ_TIME * 3);
    snapshot.interactions[0].interaction_id = "q2".into();
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    click(&mut surface, option);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    surface.set_question_clock(shown + READ_TIME * 4);
    click(&mut surface, option);
    assert_eq!(intents(&mut surface).as_array().unwrap().len(), 1);
}

#[test]
fn committed_semantics_are_visible_bounded_and_cleared_on_zero_size() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 12).unwrap();
    let _ = present(&mut surface);
    let metadata: serde_json::Value =
        serde_json::from_str(&surface.accessibility().unwrap()).unwrap();
    let regions = metadata["regions"].as_array().unwrap();
    assert!(regions.len() <= 256);
    for region in regions {
        let area = &region["area"];
        assert!(area["width"].as_u64().unwrap() > 0);
        assert!(area["height"].as_u64().unwrap() > 0);
        assert!(area["x"].as_u64().unwrap() + area["width"].as_u64().unwrap() <= 80);
        assert!(area["y"].as_u64().unwrap() + area["height"].as_u64().unwrap() <= 12);
    }
    let committed = surface.accessibility().unwrap();
    assert!(surface.present(|_| Err::<(), _>("failed output")).is_err());
    assert_eq!(surface.accessibility().unwrap(), committed);
    surface.resize(0, 0).unwrap();
    let _ = present(&mut surface);
    let metadata: serde_json::Value =
        serde_json::from_str(&surface.accessibility().unwrap()).unwrap();
    assert!(metadata["regions"].as_array().unwrap().is_empty());
}

/// Scroll up until the latest bar shows; returns its area in the committed frame.
fn read_upward(surface: &mut SessionSurface, log: &Log) -> Rect {
    for _ in 0..8 {
        key(surface, "PageUp", false);
        pump(surface, log);
        if let Some(bar) = present(surface).hit(LATEST) {
            return bar;
        }
    }
    panic!("the latest bar shows while reading above the latest content");
}

#[test]
fn committed_latest_bar_click_keyboard_and_failed_output_share_one_scene() {
    let mut log = Log::new(conversation(20));
    let mut surface = mounted(100, 12, &mut log, None);
    let bar = read_upward(&mut surface, &log);
    let accessibility = surface.accessibility().unwrap();
    assert!(
        accessibility.contains("return to latest"),
        "{accessibility}"
    );
    click(&mut surface, bar);
    assert!(
        present(&mut surface).hit(LATEST).is_none(),
        "following again"
    );
    // A configured key returns to the latest content too.
    surface
        .configure_bindings(r#"{"ctrl+l":"latest"}"#)
        .unwrap();
    let _ = read_upward(&mut surface, &log);
    key(&mut surface, "l", true);
    pump(&mut surface, &log);
    assert!(present(&mut surface).hit(LATEST).is_none());
    // Failed output keeps the committed metadata; a zero-sized surface registers nothing.
    let _ = read_upward(&mut surface, &log);
    let committed = surface.accessibility().unwrap();
    let batch = log.live("continuous", vec![assistant(41, "more below")]);
    surface.accept_live(&batch).unwrap();
    assert!(surface.present(|_| Err::<(), _>("output failed")).is_err());
    assert_eq!(surface.accessibility().unwrap(), committed);
    surface.resize(0, 0).unwrap();
    assert!(present(&mut surface).hits.is_empty());
    assert!(
        !surface
            .accessibility()
            .unwrap()
            .contains("return to latest")
    );
    surface.resize(100, 12).unwrap();
    assert!(present(&mut surface).hit("bcode-web/editor").is_some());
}

#[test]
fn stale_latest_bar_hit_cannot_navigate_after_output_failure() {
    let mut log = Log::new(conversation(20));
    let mut surface = mounted(100, 12, &mut log, None);
    let bar = read_upward(&mut surface, &log);
    // A transcript change prepares a new frame; its output fails, so the old hit is stale.
    let batch = log.live("continuous", vec![assistant(41, "more below")]);
    surface.accept_live(&batch).unwrap();
    assert!(surface.present(|_| Err::<(), _>("output failed")).is_err());
    click(&mut surface, bar);
    assert!(
        present(&mut surface).hit(LATEST).is_some(),
        "the stale click did not jump"
    );
}

#[test]
fn page_permission_is_worded_for_the_page() {
    let mut snapshot = empty_snapshot();
    snapshot
        .permissions
        .push(bcode_session_view_models::PermissionView {
            permission_id: "page-1".into(),
            session_id: snapshot.session_id,
            tool_call_id: String::new(),
            tool_name: "page".into(),
            producer_plugin_id: Some("bcode.page".into()),
            arguments_json: "{}".into(),
            batch: None,
            agent_id: "build".into(),
            title: Some("Permission requested: page".into()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: true,
            resources: vec!["https://cdn.jsdelivr.net/npm/chart.js".into()],
            remember_options: Vec::new(),
            owner: Some(bcode_session_models::PermissionOwner::Page {
                page_id: "chart".into(),
                source_digest: "digest".into(),
                message_sequence: 1,
            }),
            settlement: None,
        });
    let mut surface = SessionSurface::new(SESSION.into(), 100, 30).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let text = present(&mut surface).text();
    assert!(
        text.contains("This page wants to load 1 external resource from cdn.jsdelivr.net"),
        "{text}"
    );
    assert!(text.contains("page chart reaches:"), "{text}");
    assert!(!text.contains("Permission requested: page"), "{text}");
}

#[test]
fn permission_uses_shared_decisions_and_never_activates_uncommitted_identity() {
    let mut snapshot = empty_snapshot();
    let permission = bcode_session_view_models::PermissionView {
        permission_id: "p1".into(),
        session_id: snapshot.session_id,
        tool_call_id: "call".into(),
        tool_name: "tool".into(),
        producer_plugin_id: None,
        arguments_json: "{}".into(),
        batch: Some(bcode_session_view_models::PermissionBatchView {
            batch_id: "batch".into(),
            call_index: 0,
            call_count: 1,
        }),
        agent_id: "build".into(),
        title: None,
        policy_source: None,
        detail: None,
        resolved: false,
        approved: None,
        can_remember: false,
        resources: Vec::new(),
        remember_options: Vec::new(),
        owner: None,
        settlement: None,
    };
    snapshot.permissions.push(permission);
    let mut surface = SessionSurface::new(SESSION.into(), 100, 30).unwrap();
    surface
        .configure_bindings(
            r#"{"ctrl+y":"permission_approve","ctrl+n":"permission_deny","enter":"select_confirm","escape":"select_cancel"}"#,
        )
        .unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    key(&mut surface, "y", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let frame = present(&mut surface);
    let decisions = frame
        .hits
        .iter()
        .filter(|(id, _)| id.starts_with("bcode-web/permission/"))
        .collect::<Vec<_>>();
    assert_eq!(decisions.len(), 2); // Only complete-batch CAS choices are actionable.
    let area = decisions[0].1;
    let accessibility: serde_json::Value =
        serde_json::from_str(&surface.accessibility().unwrap()).unwrap();
    let labels: Vec<_> = accessibility["regions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|region| {
            region["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("bcode-web/permission/"))
        })
        .map(|region| region["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["approve batch", "deny batch"]);
    click(&mut surface, area);
    let sent = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(sent[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        action,
        serde_json::json!({"type":"permission_batch","batch_id":"batch","approved":true})
    );
    key(&mut surface, "y", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    // Individual shortcuts must never silently expand authority to the batch.
    key(&mut surface, "n", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    snapshot.permissions[0].permission_id = "p2".into();
    // This replacement is an individual checkpoint, so the shared deny shortcut below can
    // resolve it.
    snapshot.permissions[0].batch = None;
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    assert!(surface.present(|_| Err::<(), _>("output failed")).is_err());
    key(&mut surface, "y", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    // Single deny shortcut enters confirmation rather than immediately declining.
    key(&mut surface, "n", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    key(&mut surface, "Enter", false);
    let sent = intents(&mut surface);
    assert!(sent[0]["action_json"].as_str().unwrap().contains("p2"));
}

#[test]
fn web_approvals_offer_and_send_the_policy_remember_choices() {
    use bcode_session_models::{
        PermissionRememberOption, PermissionRememberScope, PermissionRuleProposal,
    };
    let mut snapshot = empty_snapshot();
    let rule = |pattern: &str| PermissionRuleProposal {
        category: "web".into(),
        pattern: pattern.into(),
        action: "allow".into(),
    };
    snapshot
        .permissions
        .push(bcode_session_view_models::PermissionView {
            permission_id: "web".into(),
            session_id: snapshot.session_id,
            tool_call_id: "call".into(),
            tool_name: "page_create".into(),
            producer_plugin_id: None,
            arguments_json: "{}".into(),
            batch: None,
            agent_id: "build".into(),
            title: None,
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: vec!["https://cdn.example/a.js".into()],
            remember_options: vec![
                PermissionRememberOption {
                    scope: PermissionRememberScope::ExactUrls,
                    rules: vec![rule("https://cdn.example/a.js")],
                },
                PermissionRememberOption {
                    scope: PermissionRememberScope::Hosts,
                    rules: vec![rule("https://cdn.example/*")],
                },
            ],
            owner: None,
            settlement: None,
        });
    let mut surface = SessionSurface::new(SESSION.into(), 100, 30).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let frame = present(&mut surface);
    assert!(
        frame.text().contains("https://cdn.example/a.js"),
        "{}",
        frame.text()
    );
    let accessibility: serde_json::Value =
        serde_json::from_str(&surface.accessibility().unwrap()).unwrap();
    let labels: Vec<_> = accessibility["regions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|region| {
            region["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("bcode-web/permission/"))
        })
        .map(|region| region["label"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        labels,
        [
            "approve once",
            "always allow this URL",
            "always allow this host",
            "deny once"
        ]
    );
    let hosts = frame
        .hits
        .iter()
        .find(|(id, _)| id.as_str() == "bcode-web/permission/2")
        .map(|(_, area)| *area)
        .expect("the hosts choice is actionable");
    click(&mut surface, hosts);
    let sent = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(sent[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        action,
        serde_json::json!({"type":"permission","permission_id":"web","approved":true,
            "remember":false,"remember_scope":"hosts"})
    );
}

fn shell_artifact() -> serde_json::Value {
    serde_json::json!({"artifact":{"artifact_id":"shell-result","producer_plugin_id":"bcode.shell","schema":"bcode.shell.run","schema_version":1,
        "refs":[{"key":"clean_output","content_type":"text/plain","metadata":{"semantic_preview":{"version":1,"command":"printf hello","text":"界🙂 hello\n","bytes":17,"truncated":false}}}]},
        "generic_payload":{}})
}

/// The smallest item hit of `frame`: a producer action cell rather than a header.
fn smallest_item_hit(frame: &Frame) -> Option<Rect> {
    frame
        .item_hits()
        .into_iter()
        .min_by_key(|area| u32::from(area.width) * u32::from(area.height))
}

#[test]
fn producer_copy_action_requires_current_successfully_committed_scene() {
    let mut events = vec![user(1, "run")];
    events.extend(tool(2, "shell-call", "bcode.shell", shell_artifact()));
    let mut log = Log::new(events);
    let policy = visual_policy("shell-actions", "bcode.shell");
    let mut surface = mounted(80, 30, &mut log, Some(&policy));
    let frame = present(&mut surface);
    assert!(frame.text().contains("hello"), "{}", frame.text());
    let area = smallest_item_hit(&frame).expect("a source-backed producer action");
    click(&mut surface, area);
    let sent = intents(&mut surface);
    assert_eq!(sent[0]["type"], "clipboard", "{sent}");
    assert!(!sent[0]["text"].as_str().unwrap().is_empty());
    // Any transcript change revokes the committed actions until the next commit.
    let batch = log.live("continuous", vec![assistant(4, "after the tool")]);
    surface.accept_live(&batch).unwrap();
    click(&mut surface, area);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert!(
        surface
            .present(|_| Err::<(), _>("failed producer output"))
            .is_err()
    );
    click(&mut surface, area);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let frame = present(&mut surface);
    click(&mut surface, smallest_item_hit(&frame).unwrap());
    assert_eq!(intents(&mut surface)[0]["type"], "clipboard");
}

fn filesystem_artifact(id: &str, byte_len: u64) -> serde_json::Value {
    serde_json::json!({"artifact":{"artifact_id":id,"producer_plugin_id":"bcode.filesystem","schema":"bcode.filesystem.batch","schema_version":1,
        "refs":[{"key":"file-0-old","content_type":"application/octet-stream","byte_len":byte_len}]},
        "generic_payload":{"path":"src/lib.rs","old_text":"old","new_text":"new"}})
}

#[test]
fn producer_artifact_pages_pin_versions_and_stop_at_producer_budget() {
    for mismatch in [None, Some("reference_revision"), Some("finalized")] {
        let mut events = vec![user(1, "edit")];
        events.extend(tool(
            2,
            "budget-call",
            "bcode.filesystem",
            filesystem_artifact("budget-artifact", 1_000_000),
        ));
        let mut log = Log::new(events);
        let policy = visual_policy("budget", "bcode.filesystem");
        let mut surface = mounted(80, 20, &mut log, Some(&policy));
        let mut accepted = 0;
        for page in 0..2 {
            let claim: serde_json::Value =
                serde_json::from_str(&surface.next_visual_artifact(page).unwrap().unwrap())
                    .unwrap();
            let request: serde_json::Value =
                serde_json::from_str(claim["request_json"].as_str().unwrap()).unwrap();
            assert_eq!(request["offset"], page * 4096);
            assert_eq!(request["length"], 4096);
            let mut response = serde_json::json!({"artifact_id":"budget-artifact","reference_key":"file-0-old","content_type":"application/octet-stream",
                "offset":page*4096,"total_bytes":1000000,"bytes":vec![b'x';4096],"reference_revision":1,"finalized":true});
            if page == 1
                && let Some(field) = mismatch
            {
                response[field] = if field == "finalized" {
                    serde_json::json!(false)
                } else {
                    serde_json::json!(2)
                };
            }
            let result = surface.accept_visual_artifact_claim(
                claim["claim"].as_str().unwrap(),
                &response.to_string(),
                page,
            );
            if page == 1 && mismatch.is_some() {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap());
                accepted += 1;
            }
        }
        assert_eq!(accepted, if mismatch.is_some() { 1 } else { 2 });
        assert!(surface.next_visual_artifact(10000).unwrap().is_none());
    }
}

#[test]
fn visual_discovery_has_exact_claims_bounded_retries_and_resize_fences() {
    let mut events = vec![user(1, "edit")];
    events.extend(tool(
        2,
        "diff-call",
        "bcode.filesystem",
        filesystem_artifact("diff-artifact", 4),
    ));
    let mut log = Log::new(events);
    let policy = visual_policy("visual-policy", "bcode.filesystem");
    let mut surface = mounted(80, 20, &mut log, Some(&policy));
    let claim: serde_json::Value = serde_json::from_str(
        &surface
            .next_visual_artifact(0)
            .unwrap()
            .expect("real filesystem adapter selects artifact"),
    )
    .unwrap();
    let request: serde_json::Value =
        serde_json::from_str(claim["request_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        request["item_id"],
        TranscriptViewItemId::tool("diff-call").get()
    );
    assert_eq!(request["artifact_id"], "diff-artifact");
    assert_eq!(request["reference_key"], "file-0-old");
    assert_eq!(request["offset"], 0);
    assert!(surface.next_visual_artifact(1).unwrap().is_none());
    surface.fail_visual_artifact("foreign", 2);
    assert!(surface.next_visual_artifact(3).unwrap().is_none());
    surface.fail_visual_artifact(claim["claim"].as_str().unwrap(), 4);
    assert!(surface.next_visual_artifact(1003).unwrap().is_none());
    let retry: serde_json::Value =
        serde_json::from_str(&surface.next_visual_artifact(1004).unwrap().unwrap()).unwrap();
    assert_ne!(retry["claim"], claim["claim"]);
    assert_eq!(retry["request_json"], claim["request_json"]);
    surface.resize(40, 20).unwrap();
    let response = serde_json::json!({"artifact_id":"diff-artifact","reference_key":"file-0-old","content_type":"text/plain",
        "offset":0,"total_bytes":4,"bytes":[111,108,100,10],"reference_revision":1,"finalized":true}).to_string();
    assert!(
        surface
            .accept_visual_artifact_claim(retry["claim"].as_str().unwrap(), &response, 1005)
            .is_err()
    );
    assert!(surface.next_visual_artifact(100_000).unwrap().is_none());
}

#[test]
fn question_rejects_malformed_producer_checkpoint_and_cannot_submit_it() {
    let mut interaction = question_interaction("malformed", "Required");
    interaction.snapshot.as_mut().unwrap()["answers"] = serde_json::json!([]);
    let mut snapshot = empty_snapshot();
    snapshot.interactions.push(interaction);
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    key(&mut surface, "Enter", false);
    assert_eq!(surface.take_intents().unwrap(), "[]");
}

#[test]
fn inline_and_pinned_questions_share_root_geometry_with_composer() {
    use bcode_tui_web::{BrowserInteraction, BrowserPolicy, InteractionPlacement, OffscreenFocus};
    let interaction = question_interaction("placement", "Placement fixture");
    for (placement, inline) in [
        (InteractionPlacement::Transcript, true),
        (InteractionPlacement::Pinned, false),
    ] {
        let mut snapshot = empty_snapshot();
        snapshot.interactions.push(interaction.clone());
        let mut log = Log::new(vec![
            user(1, "ask me"),
            event(
                2,
                serde_json::json!({"tool_call_requested": {"tool_call_id": "ask",
                    "producer_plugin_id": "bcode.question", "tool_name": "question",
                    "arguments_json": "{}"}}),
            ),
            event(
                3,
                serde_json::json!({"tool_exchange_requested": {"request": {
                    "invocation_id": "ask", "exchange_id": "placement",
                    "producer_id": "bcode.question", "schema": "bcode.question.request",
                    "schema_version": 1, "payload": {}, "response_policy": "required"}}}),
            ),
        ]);
        let policy = serde_json::to_value(BrowserPolicy {
            schema_version: 1,
            revision: format!("{placement:?}"),
            interaction: BrowserInteraction {
                placement,
                offscreen_focus: OffscreenFocus::Suspend,
            },
            ..BrowserPolicy::default()
        })
        .unwrap();
        let mut surface = SessionSurface::new(SESSION.into(), 80, 30).unwrap();
        surface
            .accept_snapshot(&envelope(1, &snapshot, Some(&policy)))
            .unwrap();
        surface.accept_live(&log.live("start", Vec::new())).unwrap();
        pump(&mut surface, &log);
        let frame = present(&mut surface);
        let editor = frame.hit("bcode-web/editor").expect("composer");
        let (_, row) = frame.find("Placement fixture").expect("question painted");
        assert!(
            row < editor.y,
            "{placement:?}: the question is above the composer"
        );
        let (_, user_row) = frame.find("ask me").expect("transcript painted");
        assert!(row > user_row, "{placement:?}: below the asking turn");
        if inline {
            // Inline: the question occupies reserved transcript rows, so the transcript
            // region still reaches the composer.
            assert!(frame.text().contains("Placement fixture"));
        }
        for (_, hit) in &frame.hits {
            assert!(hit.right() <= 80 && hit.bottom() <= 30);
        }
    }
}

#[test]
fn cancel_uses_configured_binding_and_only_committed_active_turn() {
    use bcode_tui_web::{BrowserBinding, BrowserPolicy, BrowserResolvedBinding, BrowserStroke};
    let policy = serde_json::to_value(BrowserPolicy {
        schema_version: 1,
        revision: "cancel-remapped".into(),
        bindings: vec![BrowserBinding {
            scope: "chat".into(),
            multi_tap: None,
            chord: vec![BrowserStroke {
                key: "k".into(),
                ctrl: true,
                alt: false,
                shift: false,
                meta: false,
            }],
            binding: BrowserResolvedBinding::Host {
                action: "app.interrupt".into(),
            },
        }],
        ..BrowserPolicy::default()
    })
    .unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.runtime.active_turn_id = Some("turn-1".into());
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, Some(&policy)))
        .unwrap();
    key(&mut surface, "k", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    key(&mut surface, "Escape", false);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    key(&mut surface, "k", true);
    let sent = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(sent[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        action,
        serde_json::json!({"type":"cancel_turn","turn_id":"turn-1"})
    );
    let _ = present(&mut surface);
    key(&mut surface, "k", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    snapshot.runtime.active_turn_id = Some("turn-2".into());
    surface
        .accept_snapshot(&envelope(2, &snapshot, Some(&policy)))
        .unwrap();
    assert!(surface.present(|_| Err::<(), _>("failed output")).is_err());
    key(&mut surface, "k", true);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    key(&mut surface, "k", true);
    let sent = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(sent[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(action["turn_id"], "turn-2");
}

#[test]
fn committed_disclosure_changes_local_scene_without_platform_intent() {
    let mut log = Log::new(vec![
        user(1, "reveal"),
        assistant(
            2,
            "<details>\n<summary>Reveal</summary>\n\nSecret payload\n\n</details>",
        ),
    ]);
    let mut surface = mounted(80, 20, &mut log, None);
    let frame = present(&mut surface);
    assert!(!frame.text().contains("Secret payload"));
    let (x, y) = frame.find("Reveal").expect("summary painted");
    let summary = frame
        .item_hit_at(x, y)
        .expect("visible disclosure must have a committed hit");
    click(&mut surface, summary);
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert!(present(&mut surface).text().contains("Secret payload"));
}

#[test]
fn blur_blocks_editor_and_submit_until_focus_returns() {
    let mut surface = SessionSurface::new(SESSION.into(), 40, 8).unwrap();
    let _ = present(&mut surface);
    surface
        .input(r#"{"type":"focus","focused":false}"#)
        .unwrap();
    surface.input(r#"{"type":"text","text":"hidden"}"#).unwrap();
    assert!(!key(&mut surface, "Enter", false));
    assert!(surface.draft().is_empty());
    surface.input(r#"{"type":"focus","focused":true}"#).unwrap();
    surface
        .input(r#"{"type":"text","text":"visible"}"#)
        .unwrap();
    assert_eq!(surface.draft(), "visible");
}

#[test]
fn markdown_transcript_and_configured_editor_share_a_local_surface() {
    let mut log = Log::new(vec![
        user(1, "hi"),
        assistant(2, "# Browser integration\n\nHello **world** 🦀"),
    ]);
    let mut surface = mounted(80, 20, &mut log, None);
    let frame = present(&mut surface);
    assert!(frame.text().contains("Hello world 🦀"), "{}", frame.text());
    let observation = envelope(1, &empty_snapshot(), None);
    assert!(!surface.accept_snapshot(&observation).unwrap());
    surface
        .configure_bindings(r#"{"enter":"newline","ctrl+enter":"submit"}"#)
        .unwrap();
    assert!(
        !surface
            .input(r#"{"type":"text","text":"日本語🦀é"}"#)
            .unwrap()
    );
    assert!(!key(&mut surface, "Backspace", false));
    assert_eq!(surface.draft(), "日本語🦀");
    assert!(!key(&mut surface, "Enter", false));
    assert_eq!(surface.draft(), "日本語🦀\n");
    assert!(key(&mut surface, "Enter", true));
    let recovery = surface.export_recovery().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&recovery).unwrap();
    assert!(parsed["editor"].get("content_area").is_none());
    let mut remounted = SessionSurface::new(SESSION.into(), 1, 1).unwrap();
    remounted.restore_recovery(&recovery).unwrap();
    assert_eq!(remounted.draft(), surface.draft());
    assert!(remounted.restore_recovery(&recovery).is_err());
    let mut malformed = parsed;
    malformed["editor"]["cursor"] = serde_json::json!(1);
    let mut fresh = SessionSurface::new(SESSION.into(), 1, 1).unwrap();
    assert!(fresh.restore_recovery(&malformed.to_string()).is_err());
    assert!(fresh.draft().is_empty());
    for (width, height) in [(0, 0), (1, 1), (2, 2), (80, 20)] {
        surface.resize(width, height).unwrap();
        let _ = present(&mut surface);
    }
}

#[test]
fn markdown_html_follows_the_installed_policy() {
    let reply = "Press <kbd>Enter</kbd> to <b>send</b>";
    let frame_with = |html: Option<&str>| {
        let mut log = Log::new(vec![user(1, "keys?"), assistant(2, reply)]);
        let policy = html.map(|html| {
            let mut policy = serde_json::to_value(bcode_tui_web::BrowserPolicy {
                schema_version: 1,
                revision: format!("html-{html}"),
                ..bcode_tui_web::BrowserPolicy::default()
            })
            .unwrap();
            policy["transcript"]["markdown_html"] = serde_json::json!(html);
            policy
        });
        let mut surface = mounted(80, 20, &mut log, policy.as_ref());
        present(&mut surface).text()
    };
    let rendered = frame_with(None);
    assert!(rendered.contains("send"), "{rendered}");
    assert!(!rendered.contains("<b>"), "{rendered}");
    let raw = frame_with(Some("raw"));
    assert!(raw.contains("<b>send</b>"), "{raw}");
    let stripped = frame_with(Some("strip"));
    assert!(stripped.contains("Press Enter to send"), "{stripped}");
}

#[test]
fn a_sent_submission_is_a_pending_row_until_its_message_is_incorporated() {
    let mut log = Log::new(conversation(1));
    let mut surface = mounted(60, 16, &mut log, None);
    surface
        .input(r#"{"type":"text","text":"browser prompt"}"#)
        .unwrap();
    let identity = "00000000-0000-4000-8000-000000000009";
    let body = surface.prepare_submission(identity.into()).unwrap();
    assert!(body.contains("browser prompt"));
    let frame = present(&mut surface);
    assert!(frame.text().contains("sending"), "{}", frame.text());
    let receipt = serde_json::json!({"schema_version":1,"outcome":{"type":"submission_accepted","session_id":SESSION,
        "receipt":{"submission_id":identity,"accepted_event_sequence":3}}});
    assert!(surface.settle_submission(&receipt.to_string()).unwrap());
    assert!(surface.draft().is_empty());
    assert!(
        present(&mut surface).text().contains("browser prompt"),
        "row kept until incorporated"
    );
    let batch = log.live("continuous", vec![user(3, "browser prompt")]);
    surface.accept_live(&batch).unwrap();
    let frame = present(&mut surface);
    assert_eq!(
        frame.text().matches("browser prompt").count(),
        1,
        "{}",
        frame.text()
    );
    assert!(!frame.text().contains("sending"));
}

#[test]
fn browser_lifecycle_summary_preserves_terminal_reply_and_late_continuation() {
    use bcode_session_view_models::execution::{
        ExecutionAttemptView, ExecutionItemView, ExecutionLifecycleView, ExecutionNotificationView,
        ExecutionStateView,
    };
    let item = |id: &str, state| ExecutionItemView {
        generation: 3,
        id: id.into(),
        native_id: None,
        origin: Some(ExecutionAttemptView {
            submission_id: "s".into(),
            attempt_id: "a".into(),
        }),
        source_work_id: None,
        label: "界 👩‍💻 task".into(),
        state,
        notification: ExecutionNotificationView::Pending,
    };
    let mut snapshot = empty_snapshot();
    snapshot.execution_lifecycle = ExecutionLifecycleView {
        session_id: Some(SESSION.into()),
        generation: Some(3),
        submissions: vec![item("reply", ExecutionStateView::Completed)],
        background: vec![
            item("one", ExecutionStateView::Running),
            item("two", ExecutionStateView::Running),
        ],
        ..ExecutionLifecycleView::default()
    };
    let mut surface = SessionSurface::new(SESSION.into(), 100, 8).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let frame = present(&mut surface);
    assert!(
        frame.hits.iter().all(|(id, _)| !id.contains("native-task")),
        "task observations never invent controls"
    );
    assert!(
        surface
            .accessibility()
            .unwrap()
            .contains("Reply complete + 2 background")
    );
    snapshot
        .execution_lifecycle
        .continuations
        .push(item("late", ExecutionStateView::Pending));
    snapshot.execution_lifecycle.uncertain = true;
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    let visible = surface.accessibility().unwrap();
    assert!(visible.contains("Reply complete + 2 background"));
    assert!(visible.contains("1 continuation pending"));
    assert!(visible.contains("coverage unknown"));
    let stale = envelope(1, &snapshot, None);
    assert!(surface.accept_snapshot(&stale).is_err());
}

#[test]
fn a_history_event_beyond_the_browser_bound_degrades_the_transcript_without_retrying() {
    let mut log = Log::new(conversation(2));
    let mut surface = SessionSurface::new(SESSION.into(), 80, 12).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    surface.accept_live(&log.live("start", Vec::new())).unwrap();
    let claim: serde_json::Value =
        serde_json::from_str(&surface.next_host_request().unwrap().unwrap()).unwrap();
    // The backend's typed error envelope reaches Rust as the response.
    assert!(
        surface
            .accept_history_page(
                claim["claim"].as_str().unwrap(),
                r#"{"schema_version":1,"error":"history_event_too_large"}"#,
            )
            .unwrap(),
        "the degraded state is shown"
    );
    assert!(surface.next_host_request().unwrap().is_none());
    assert!(
        surface.next_deadline_ms().is_none(),
        "no retry is scheduled for a read that cannot succeed"
    );
    let frame = present(&mut surface);
    assert!(
        frame.text().contains("Transcript history unavailable"),
        "{}",
        frame.text()
    );
    // A transient error is still retried.
    let gap = log.live("gap", Vec::new());
    let _ = surface.accept_live(&gap).unwrap();
    let mut surface = SessionSurface::new(SESSION.into(), 80, 12).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    surface.accept_live(&log.live("start", Vec::new())).unwrap();
    let claim: serde_json::Value =
        serde_json::from_str(&surface.next_host_request().unwrap().unwrap()).unwrap();
    assert!(
        !surface
            .accept_history_page(
                claim["claim"].as_str().unwrap(),
                r#"{"schema_version":1,"error":"browser_busy"}"#,
            )
            .unwrap()
    );
    assert!(surface.next_deadline_ms().is_some(), "busy reads back off");
}

#[test]
fn a_gap_while_the_last_newer_page_is_in_flight_rehydrates_the_missed_events() {
    let mut log = Log::new(conversation(700));
    let mut surface = mounted(40, 12, &mut log, None);
    // Read to the session start: the tail is evicted and the window detaches.
    for _ in 0..4000 {
        key(&mut surface, "PageUp", false);
        let _ = pump(&mut surface, &log);
        if present(&mut surface).text().contains("question 0 ") {
            break;
        }
    }
    assert!(present(&mut surface).text().contains("question 0 "));
    // Read down again. The page that reaches the tail is read by the backend, then the feed
    // skips an event (a gap) and delivers the next one before the page's answer arrives.
    let last = log.events.len() as u64;
    let mut reached = false;
    for _ in 0..8000 {
        key(&mut surface, "PageDown", false);
        while let Some(claim) = surface.next_host_request().unwrap() {
            let claim: serde_json::Value = serde_json::from_str(&claim).unwrap();
            let body: serde_json::Value =
                serde_json::from_str(claim["body"].as_str().unwrap()).unwrap();
            let query: SessionHistoryQuery = serde_json::from_value(body["query"].clone()).unwrap();
            let answer = log.page(query);
            if !reached
                && query.direction == SessionHistoryDirection::Forward
                && query.limit > 1
                && answer["page"]["has_more"] == false
            {
                reached = true;
                log.events.push(user(last + 1, "missed question"));
                let _ = surface.accept_live(&log.live("gap", Vec::new())).unwrap();
                let after = log.live("continuous", vec![assistant(last + 2, "after the gap")]);
                let _ = surface.accept_live(&after).unwrap();
            }
            surface
                .accept_history_page(claim["claim"].as_str().unwrap(), &answer.to_string())
                .unwrap();
        }
        let _ = present(&mut surface);
        if reached {
            break;
        }
    }
    assert!(reached, "the last newer page was requested");
    settle(&mut surface, &log);
    if let Some(bar) = present(&mut surface).hit(LATEST) {
        click(&mut surface, bar);
        settle(&mut surface, &log);
    }
    let frame = present(&mut surface);
    assert!(
        frame.text().contains("missed question") && frame.text().contains("after the gap"),
        "{}",
        frame.text()
    );
}

fn transcript_policy(revision: &str, transcript: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"schema_version":1,"revision":revision,"styles":{},"bindings":[],
        "transcript": transcript})
}

#[test]
fn exported_reasoning_visibility_applies_to_the_browser_transcript() {
    let events = vec![
        user(1, "why"),
        event(
            2,
            serde_json::json!({"assistant_reasoning_message": {"text": "pondering deeply"}}),
        ),
        assistant(3, "because"),
    ];
    let shown = transcript_policy("shown", serde_json::json!({"reasoning": "all"}));
    let mut log = Log::new(events.clone());
    let mut visible = mounted(60, 16, &mut log, Some(&shown));
    settle(&mut visible, &log);
    let visible = present(&mut visible).text();
    let hidden = transcript_policy(
        "hidden",
        serde_json::json!({"reasoning": "hidden", "reduce_motion": true,
            "streaming": {"enabled": false, "curve": "linear", "graphemes_per_second": 300, "max_lag_ms": 40}}),
    );
    let mut log = Log::new(events);
    let mut surface = mounted(60, 16, &mut log, Some(&hidden));
    settle(&mut surface, &log);
    let frame = present(&mut surface).text();
    assert!(frame.contains("because"), "{frame}");
    assert_ne!(visible, frame, "the reasoning unit is hidden: {visible}");
    assert!(frame.lines().count() <= visible.lines().count());
    assert!(
        !frame.contains("pondering") && !frame.to_lowercase().contains("thinking"),
        "{frame}"
    );
}

#[test]
fn an_omitted_policy_is_accepted_only_for_the_installed_revision() {
    let policy = transcript_policy("installed", serde_json::json!({}));
    let mut log = Log::new(conversation(1));
    let mut surface = mounted(60, 16, &mut log, Some(&policy));
    assert_eq!(surface.policy_revision(), Some("installed"));
    let slim = |revision: u64, named: &str| {
        serde_json::json!({"schema_version": 1, "epoch": EPOCH, "revision": revision,
            "snapshot": empty_snapshot(), "policy_revision": named})
        .to_string()
    };
    // The unchanged observation without its policy is the same observation.
    assert!(!surface.accept_snapshot(&slim(1, "installed")).unwrap());
    let mut changed = empty_snapshot();
    changed.title = Some("next".into());
    let next = serde_json::json!({"schema_version": 1, "epoch": EPOCH, "revision": 2,
        "snapshot": changed, "policy_revision": "installed"});
    assert!(surface.accept_snapshot(&next.to_string()).unwrap());
    assert_eq!(surface.policy_revision(), Some("installed"));
    assert!(surface.accept_snapshot(&slim(3, "other")).is_err());
    assert!(
        surface
            .accept_snapshot(&envelope(4, &empty_snapshot(), None))
            .is_err(),
        "a policy in effect cannot silently disappear"
    );
}

#[test]
fn footnotes_jump_both_ways_and_a_mermaid_block_takes_no_clicks() {
    let mut log = Log::new(vec![
        user(1, "x"),
        assistant(
            2,
            &format!(
                "```mermaid\ngraph TD\n  NODEA --> NODEB\n```\n\nclaim[^1]\n\n{}[^1]: the definition\n",
                "filler\n\n".repeat(40)
            ),
        ),
    ]);
    let mut surface = mounted(80, 20, &mut log, None);
    settle(&mut surface, &log);
    for _ in 0..20 {
        if present(&mut surface).find("NODEA").is_some() {
            break;
        }
        key(&mut surface, "PageUp", false);
        settle(&mut surface, &log);
    }
    let frame = present(&mut surface);
    let (x, y) = frame.find("NODEA").expect("the source is shown");
    assert_eq!(frame.item_hit_at(x, y), None, "{}", frame.text());
    let (x, y) = frame.find("claim").expect("the reference is shown");
    let reference = frame.item_hit_at(x + 6, y).expect("a footnote reference");
    assert!(frame.find("the definition").is_none());
    click(&mut surface, reference);
    settle(&mut surface, &log);
    let frame = present(&mut surface);
    let (x, y) = frame.find("the definition").expect("the definition");
    // Its number is the way back.
    let definition = frame.item_hit_at(x - 4, y).expect("a footnote definition");
    click(&mut surface, definition);
    settle(&mut surface, &log);
    assert!(present(&mut surface).find("claim").is_some());
    assert_eq!(surface.take_intents().unwrap(), "[]");
}

#[test]
fn large_shell_output_keeps_its_rich_view_and_copy() {
    let mut artifact = shell_artifact();
    let output = (0..400).fold(String::new(), |text, line| {
        text + &format!("a line of output {line}\n")
    });
    let preview = &mut artifact["artifact"]["refs"][0]["metadata"]["semantic_preview"];
    preview["bytes"] = serde_json::json!(output.len());
    preview["text"] = serde_json::json!(output);
    let mut events = vec![user(1, "run")];
    events.extend(tool(2, "shell-call", "bcode.shell", artifact));
    let mut log = Log::new(events);
    let policy = visual_policy("shell-large", "bcode.shell");
    let mut surface = mounted(80, 30, &mut log, Some(&policy));
    let frame = present(&mut surface);
    let (x, y) = frame.find("a line of output 399").expect("the last row");
    let area = frame.item_hit_at(x, y).expect("a copy action");
    click(&mut surface, area);
    let sent = intents(&mut surface);
    assert_eq!(sent[0]["type"], "clipboard");
    let copied = sent[0]["text"].as_str().unwrap();
    assert!(copied.ends_with("a line of output 399"), "{copied:?}");
}

fn typed(text: &str) -> String {
    serde_json::json!({"type":"text","text":text}).to_string()
}

const ENTER: &str = r#"{"type":"key","key":"Enter","code":"Enter"}"#;

#[test]
fn input_made_for_the_composer_never_answers_a_dialog_that_took_its_place() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    let mut snapshot = empty_snapshot();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    let composer = surface.input_context().unwrap();
    snapshot.interactions.push(question_interaction("q1", "?"));
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    let read = present_until_read(&mut surface, web_time::Instant::now());
    let first = surface.input_context().unwrap();
    assert_ne!(first, composer);
    // What was typed before the dialog was shown still belongs to the message.
    surface.input_from(&typed("ship it"), &composer).unwrap();
    assert_eq!(surface.draft(), "ship it");
    assert!(surface.input_from(ENTER, &composer).unwrap(), "submits");
    assert_eq!(surface.take_intents().unwrap(), "[]");
    // A key made for one dialog does not answer the next, nor submit the draft.
    snapshot.interactions[0] = question_interaction("q2", "?");
    surface
        .accept_snapshot(&envelope(3, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    assert!(!surface.input_from(ENTER, &first).unwrap());
    assert_eq!(surface.take_intents().unwrap(), "[]");
    // The dialog that was read takes its own.
    present_until_read(&mut surface, read);
    let second = surface.input_context().unwrap();
    surface.input_from(ENTER, &second).unwrap();
    assert_eq!(intents(&mut surface)[0]["type"], "control");
    // Once it is gone, text goes on in the composer.
    snapshot.interactions.clear();
    surface
        .accept_snapshot(&envelope(4, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    assert!(!surface.input_from(ENTER, &second).unwrap());
    surface.input_from(&typed(" now"), &second).unwrap();
    assert_eq!(surface.draft(), "ship it now");
    assert!(surface.input_from(ENTER, "{}").is_err());
}

#[test]
fn a_cancel_key_never_cancels_a_turn_that_was_not_shown() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .configure_bindings(r#"{"ctrl+q":"cancel_turn"}"#)
        .unwrap();
    let mut snapshot = empty_snapshot();
    let mut show = |surface: &mut SessionSurface, revision, turn: &str| {
        snapshot.runtime.active_turn_id = Some(turn.into());
        surface
            .accept_snapshot(&envelope(revision, &snapshot, None))
            .unwrap();
        let _ = present(surface);
        surface.input_context().unwrap()
    };
    let cancel = r#"{"type":"key","key":"q","code":"KeyQ","ctrl":true}"#;
    let first = show(&mut surface, 1, "one");
    let second = show(&mut surface, 2, "two");
    surface.input_from(cancel, &first).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    surface.input_from(cancel, &second).unwrap();
    assert_eq!(intents(&mut surface)[0]["type"], "control");
}

#[test]
fn only_keys_of_supported_commands_are_captured() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    let captures = |surface: &SessionSurface, key: &str, modifiers: &[&str]| {
        let mut event = serde_json::json!({"type":"key","key":key,"code":key});
        for modifier in modifiers {
            event[*modifier] = serde_json::json!(true);
        }
        surface.captures_key(&event.to_string())
    };
    let host = |key: &str, action: &str| {
        serde_json::json!({"scope":"chat","chord":[{"key":key,"ctrl":true,"alt":false,"shift":false,"meta":false}],
            "binding":{"type":"host","action":action}})
    };
    let mut policy = visual_policy("captured", "bcode.shell");
    policy["bindings"] = serde_json::json!([
        host("v", "clipboard.pasteImage"),
        host("b", "transcript.bottom"),
        {"scope":"chat","chord":[{"key":"w","ctrl":true,"alt":false,"shift":false,"meta":false}],
            "binding":{"type":"editor","command":{"Delete":"WordBackward"}}},
        {"scope":"chat","chord":[{"key":"t","ctrl":true,"alt":false,"shift":false,"meta":false}],
            "binding":{"type":"ignored"}},
        {"scope":"chat","chord":[{"key":"ArrowLeft","ctrl":false,"alt":true,"shift":false,"meta":false}],
            "binding":{"type":"editor","command":{"Move":"WordLeft"}}},
    ]);
    for (revision, policy) in [(1, None), (2, Some(&policy))] {
        surface
            .accept_snapshot(&envelope(revision, &empty_snapshot(), policy))
            .unwrap();
        let _ = present(&mut surface);
        for modifier in ["ctrl", "meta"] {
            for key in ["v", "c", "r", "l", "t"] {
                assert!(!captures(&surface, key, &[modifier]), "{modifier}+{key}");
            }
        }
        assert!(!captures(&surface, "F5", &[]));
        assert!(!captures(&surface, "Insert", &["shift"]));
        assert!(captures(&surface, "w", &["ctrl"]));
        for key in ["Enter", "Backspace", "Delete"] {
            for modifiers in [&[][..], &["ctrl"], &["alt"], &["meta"], &["shift"]] {
                assert!(captures(&surface, key, modifiers), "{modifiers:?} {key}");
            }
        }
        for key in ["Tab", "Escape", "ArrowLeft", "PageUp"] {
            assert!(captures(&surface, key, &[]), "{key}");
        }
        assert_eq!(captures(&surface, "b", &["ctrl"]), policy.is_some());
    }

    // Under a permission dialog the editing keys are ignored, not left to leave the page.
    let mut snapshot = empty_snapshot();
    let permission = serde_json::json!({"permission_id":"p1","session_id":snapshot.session_id,"tool_call_id":"call",
        "tool_name":"tool","producer_plugin_id":null,"arguments_json":"{}","agent_id":"build","batch":null,
        "title":null,"policy_source":null,"detail":null,"resolved":false,"approved":null,"can_remember":false});
    snapshot
        .permissions
        .push(serde_json::from_value(permission).unwrap());
    surface
        .accept_snapshot(&envelope(3, &snapshot, Some(&policy)))
        .unwrap();
    let _ = present(&mut surface);
    surface.input(&typed("draft")).unwrap();
    for (key, modifiers) in [
        ("ArrowLeft", &["alt"][..]),
        ("w", &["ctrl"]),
        ("Enter", &[]),
    ] {
        assert!(captures(&surface, key, modifiers), "{modifiers:?} {key}");
    }
    assert!(!captures(&surface, "r", &["ctrl"]));
    let draft = surface.draft().to_owned();
    surface
        .input(r#"{"type":"key","key":"ArrowLeft","code":"ArrowLeft","alt":true}"#)
        .unwrap();
    key(&mut surface, "w", true);
    assert_eq!(surface.draft(), draft);
    assert_eq!(surface.take_intents().unwrap(), "[]");
}

#[test]
fn a_draft_leaves_the_composer_as_it_is_sent_and_returns_when_that_fails() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    let _ = present(&mut surface);
    surface.input(&typed("first")).unwrap();
    surface.prepare_submission(EPOCH.into()).unwrap();
    surface.detach_draft();
    assert_eq!(surface.draft(), "");
    assert!(surface.export_recovery().unwrap().contains("first"));
    surface.restore_draft();
    assert_eq!(surface.draft(), "first");
    // A message begun meanwhile stays.
    surface.detach_draft();
    surface.input(&typed("second")).unwrap();
    surface.restore_draft();
    assert_eq!(surface.draft(), "second");
}

#[test]
fn copy_takes_the_selection_of_the_editor_first() {
    let mut log = Log::new(vec![user(1, "x"), assistant(2, "reply text")]);
    let mut surface = mounted(80, 20, &mut log, None);
    let selection = |surface: &SessionSurface| {
        surface
            .selection()
            .map(|json| serde_json::from_str::<serde_json::Value>(&json).unwrap())
    };
    assert_eq!(selection(&surface), None);
    let frame = present(&mut surface);
    let (x, y) = frame.find("reply").unwrap();
    pointer(&mut surface, "down", x, y, 1);
    pointer(&mut surface, "move", x + 4, y, 1);
    pointer(&mut surface, "up", x + 4, y, 0);
    assert_eq!(
        selection(&surface),
        Some(serde_json::json!({"text":"reply","editable":false}))
    );
    surface.input(&typed("draft")).unwrap();
    surface
        .input(r#"{"type":"key","key":"ArrowLeft","code":"ArrowLeft","shift":true}"#)
        .unwrap();
    let _ = present(&mut surface);
    assert_eq!(
        selection(&surface),
        Some(serde_json::json!({"text":"t","editable":true}))
    );
    // Whatever the keymap binds, and only while the composer still has the input.
    let context = surface.input_context().unwrap();
    let elsewhere = context.replace("composer", "elsewhere");
    assert!(surface.delete_selection(&elsewhere).is_err());
    surface.delete_selection(&context).unwrap();
    assert_eq!(surface.draft(), "draf");
}

#[test]
fn copy_in_a_question_takes_the_selection_of_its_answer() {
    let request = bcode_question_plugin::parse_question_request(
        serde_json::json!({"questions":[{"question":"Describe","required":true}]}),
    )
    .unwrap();
    let controller =
        bcode_question_plugin::presentation::QuestionInteractionController::new(request);
    let mut checkpoint = serde_json::to_value(controller.snapshot()).unwrap();
    checkpoint["answers"][0]["custom"] = serde_json::json!("answer");
    let mut interaction = question_interaction("q1", "?");
    interaction.snapshot = Some(checkpoint);
    let mut snapshot = empty_snapshot();
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    let shift_left = r#"{"type":"key","key":"ArrowLeft","code":"ArrowLeft","shift":true}"#;
    surface.input(&typed("draft")).unwrap();
    surface.input(shift_left).unwrap();
    let composer = surface.input_context().unwrap();
    snapshot.interactions.push(interaction);
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    let shown = web_time::Instant::now();
    surface.set_question_clock(shown);
    let _ = present(&mut surface);
    // Until the question was read, the selection is still the one of the draft.
    let unread = surface.input_context().unwrap();
    assert_eq!(unread, composer);
    let selected = |surface: &SessionSurface| -> serde_json::Value {
        serde_json::from_str(&surface.selection().expect("a selection")).unwrap()
    };
    assert_eq!(
        selected(&surface),
        serde_json::json!({"text":"t","editable":true})
    );
    surface.delete_selection(&unread).unwrap();
    assert_eq!(surface.draft(), "draf");
    // The cut started the time over.
    surface.input(shift_left).unwrap();
    surface.set_question_clock(shown + READ_TIME);
    assert!(surface.advance(), "keys go to the question from now on");
    assert_ne!(surface.input_context().unwrap(), composer);
    // A cut in the draft that arrives only now takes nothing from the answer.
    surface.delete_selection(&unread).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert_eq!(surface.selection(), None, "not the one of the draft");
    key(&mut surface, "End", false);
    surface.input(shift_left).unwrap();
    assert_eq!(
        selected(&surface),
        serde_json::json!({"text":"r","editable":true})
    );

    let context = surface.input_context().unwrap();
    surface.delete_selection(&context).unwrap();
    let intents = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(intents[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(action["input"]["type"], "change");
    assert!(
        action["input"].to_string().contains("\"answe\""),
        "{action}"
    );
    assert_eq!(surface.draft(), "draf");
}

#[test]
fn a_draft_stays_within_what_can_be_kept_and_sent() {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    let _ = present(&mut surface);
    let paste = |text: &str| serde_json::json!({"type":"paste","text":text}).to_string();
    let half = "x".repeat(40_000);
    surface.input(&paste(&half)).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    surface.input(&paste(&half)).unwrap();
    assert_eq!(surface.draft(), half);
    assert!(
        intents(&mut surface)[0]["message"]
            .as_str()
            .unwrap()
            .contains("64 KiB")
    );
    assert!(surface.export_recovery().is_ok());
    // More than half of the request limit can be sent.
    assert!(surface.input(ENTER).unwrap());
    surface.input(&paste(&"y".repeat(24_000))).unwrap();
    assert!(!surface.input(ENTER).unwrap());
    assert!(
        intents(&mut surface)[0]["message"]
            .as_str()
            .unwrap()
            .contains("too long to send")
    );
}

/// The preparation of `text` in a managed session, which repeats it.
fn managed_preparation(text: &str) -> String {
    serde_json::json!({"schema_version":1,"outcome":{"type":"submission_prepared","managed":{
        "schema_version":1,"request_id":EPOCH,
        "instance":{"instance_id":"native","plugin_id":"native.plugin","executable":"/native","config_namespace":"isolated",
            "auth":{"provider_id":"native","profile":"work","credential_namespace":"isolated","custody":"native_managed"}},
        "kind":{"operation":"submit","request":{
            "target":{"state":"prepared","session":{"open_id":"open","session_id":SESSION,"instance_id":"native","generation":3,"native_version":"1","requested_native_session_id":null}},
            "submission":{"submission_id":EPOCH,"attempt_id":format!("attempt-{EPOCH}"),"session_id":SESSION,"generation":3,"text":text,"placement":{"kind":"next_turn"}}
        }}
    }}})
    .to_string()
}

#[test]
fn a_message_that_its_preparation_shows_to_be_too_long_is_a_draft_again() {
    let paste = |text: &str| serde_json::json!({"type":"paste","text":text}).to_string();
    let long = "x".repeat(40_000);
    for next in ["", "next"] {
        let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
        let snapshot = empty_snapshot();
        assert!(snapshot.runtime.managed_model.is_none());
        surface
            .accept_snapshot(&envelope(1, &snapshot, None))
            .unwrap();
        let _ = present(&mut surface);
        surface.input(&paste(&long)).unwrap();
        assert!(surface.input(ENTER).unwrap(), "nothing tells its size yet");
        surface.prepare_submission(EPOCH.into()).unwrap();
        surface.detach_draft();
        surface.input(&typed(next)).unwrap();
        assert!(
            !surface
                .accept_preparation(&managed_preparation(&long))
                .unwrap()
        );
        let expected = if next.is_empty() {
            long.clone()
        } else {
            format!("{long}\n\n{next}")
        };
        assert_eq!(surface.draft(), expected);
        let sent = intents(&mut surface);
        assert!(sent[0]["message"].as_str().unwrap().contains("too long"));
        let recovery: serde_json::Value =
            serde_json::from_str(&surface.export_recovery().unwrap()).unwrap();
        assert_eq!(recovery["editor"]["text"], expected);
        // What is typed goes on where it was.
        surface.input(&typed("!")).unwrap();
        assert_eq!(surface.draft(), format!("{expected}!"));
        // The refused submission no longer stands in the way of another.
        assert!(surface.prepare_submission(SESSION.into()).is_ok());
    }

    // A retry whose draft came back before does not repeat it.
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    assert!(surface.fill_composer(&long));
    surface.prepare_submission(EPOCH.into()).unwrap();
    surface.detach_draft();
    surface.restore_draft();
    assert!(
        !surface
            .accept_preparation(&managed_preparation(&long))
            .unwrap()
    );
    assert_eq!(surface.draft(), long);
}

/// A surface whose message left the composer to be prepared.
fn preparing(draft: &str) -> SessionSurface {
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface
        .accept_snapshot(&envelope(1, &empty_snapshot(), None))
        .unwrap();
    let _ = present(&mut surface);
    assert!(surface.fill_composer(draft));
    surface.prepare_submission(EPOCH.into()).unwrap();
    surface.detach_draft();
    surface
}

#[test]
fn a_returned_draft_that_was_edited_does_not_come_back_twice() {
    let long = "x".repeat(40_000);
    let mut surface = preparing(&long);
    surface.restore_draft();
    let backspace = r#"{"type":"key","key":"Backspace","code":"Backspace"}"#;
    surface.input(backspace).unwrap();
    let edited = surface.draft().to_owned();
    assert!(edited.len() < long.len());
    let accepted = surface.accept_preparation(&managed_preparation(&long));
    assert!(!accepted.unwrap());
    assert_eq!(surface.draft(), edited);

    // One that was removed meanwhile is the only copy of the text.
    let mut surface = preparing(&long);
    surface.restore_draft();
    surface
        .input(r#"{"type":"key","key":"u","code":"KeyU","ctrl":true}"#)
        .unwrap();
    assert_eq!(surface.draft(), "");
    let accepted = surface.accept_preparation(&managed_preparation(&long));
    assert!(!accepted.unwrap());
    assert_eq!(surface.draft(), long);
}

#[test]
fn a_returned_draft_that_was_replaced_comes_back_in_front() {
    let clear = r#"{"type":"key","key":"u","code":"KeyU","ctrl":true}"#;
    let select = r#"{"type":"key","key":"ArrowLeft","code":"ArrowLeft","shift":true}"#;
    let sent = "fix the build and tell what was wrong";
    for (remove, times) in [(clear, 1), (select, sent.len())] {
        // The first letter of what was sent proves nothing.
        for next in ["what now", "f", "fix the other one"] {
            let mut surface = preparing(sent);
            surface.restore_draft();
            for _ in 0..times {
                surface.input(remove).unwrap();
            }
            surface.input(&typed(next)).unwrap();
            assert_eq!(surface.draft(), next);
            assert!(surface.refuse_preparation("invalid_request").unwrap());
            assert_eq!(surface.draft(), format!("{sent}\n\n{next}"));
        }
    }
    // Nor does the same command with little else, however much of the new text that is.
    let long = format!("/native steer turn-0193 {}", "x".repeat(30_000));
    let next = "/native steer turn-0193 stop";
    let mut surface = preparing(&long);
    surface.restore_draft();
    surface.input(clear).unwrap();
    surface.input(&typed(next)).unwrap();
    assert_eq!(surface.draft(), next);
    assert!(surface.refuse_preparation("steering_unavailable").unwrap());
    assert_eq!(surface.draft(), format!("{long}\n\n{next}"));
    // An addition leaves it there.
    let mut surface = preparing(sent);
    surface.restore_draft();
    surface.input(&typed(" with it")).unwrap();
    assert!(surface.refuse_preparation("invalid_request").unwrap());
    assert_eq!(surface.draft(), format!("{sent} with it"));
}

#[test]
fn a_message_that_the_agent_refuses_is_a_draft_again() {
    let answer = |kind: serde_json::Value| {
        serde_json::json!({"schema_version":1,"outcome":{"type":"managed_submission_recorded","response":{
            "schema_version":1,"request_id":EPOCH,"operation":"submit","kind":kind
        }}})
        .to_string()
    };
    let receipt = |state: &str| {
        answer(serde_json::json!({"kind":"receipt","response":{
            "submission_id":EPOCH,"attempt_id":format!("attempt-{EPOCH}"),"session_id":SESSION,"generation":3,
            "state":state,"native_request_id":null
        }}))
    };
    let failure = |why: &str| answer(serde_json::json!({"kind":"failure","response":why}));
    for refusal in [receipt("rejected"), failure("authentication")] {
        let mut surface = preparing("hello");
        assert!(
            surface
                .accept_preparation(&managed_preparation("hello"))
                .unwrap()
        );
        surface.input(&typed("next")).unwrap();
        // It may have arrived, so it stays what it is.
        for uncertain in [receipt("uncertain"), failure("uncertain")] {
            surface.settle_submission(&uncertain).expect_err("no proof");
        }
        assert_eq!(surface.draft(), "next");
        assert!(!surface.settle_submission(&refusal).unwrap());
        assert_eq!(surface.draft(), "hello\n\nnext");
        let told = intents(&mut surface);
        assert!(told[0]["message"].as_str().unwrap().contains("not take"));
        assert!(!present(&mut surface).text().contains("sending"));
        assert!(surface.prepare_submission(SESSION.into()).is_ok());
    }
}

#[test]
fn a_returned_draft_is_told_from_the_next_one() {
    // The next draft has the text of the refused one in it.
    let mut surface = preparing("an");
    surface.input(&typed("banana")).unwrap();
    assert!(surface.refuse_preparation("invalid_request").unwrap());
    assert_eq!(surface.draft(), "an\n\nbanana");

    // After a reconnect, too.
    for (next, expected) in [("", "an"), ("banana", "an\n\nbanana")] {
        let mut surface = preparing("an");
        surface.input(&typed(next)).unwrap();
        let recovery = surface.export_recovery().unwrap();
        let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
        surface.restore_recovery(&recovery).unwrap();
        assert!(surface.refuse_preparation("invalid_request").unwrap());
        assert_eq!(surface.draft(), expected);
    }
}

#[test]
fn a_returned_draft_too_long_to_keep_comes_back_whole_after_a_switch() {
    let (sent, next) = ("x".repeat(40_000), "y".repeat(40_000));
    let mut surface = preparing(&sent);
    surface.input(&typed(&next)).unwrap();
    let kept = surface.export_recovery().unwrap();
    let whole = format!("{sent}\n\n{next}");
    assert!(surface.refuse_preparation("invalid_request").unwrap());
    assert_eq!(surface.draft(), whole);
    surface.export_recovery().expect_err("too long to keep");

    // The session starts again from what was kept last: the message is unresolved once more.
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    surface.restore_recovery(&kept).unwrap();
    assert_eq!(surface.draft(), next);
    assert!(surface.refuse_preparation("invalid_request").unwrap());
    assert_eq!(surface.draft(), whole);
}

#[test]
fn a_message_that_can_never_be_prepared_is_a_draft_again() {
    let draft = "/native steer turn-1 go on";
    let model = r#"{"schema_version":1,"outcome":{"type":"submission_prepared","managed":null}}"#;
    let refusals: [fn(&mut SessionSurface) -> bool; 4] = [
        |surface| {
            surface
                .refuse_preparation("native_backend_unavailable")
                .unwrap()
        },
        |surface| surface.refuse_preparation("steering_unavailable").unwrap(),
        |surface| surface.refuse_preparation("invalid_request").unwrap(),
        |surface| {
            let model =
                r#"{"schema_version":1,"outcome":{"type":"submission_prepared","managed":null}}"#;
            !surface.accept_preparation(model).unwrap()
        },
    ];
    for refuse in refusals {
        let mut surface = preparing(draft);
        surface.input(&typed("next")).unwrap();
        assert!(refuse(&mut surface));
        assert_eq!(surface.draft(), format!("{draft}\n\nnext"));
        assert_eq!(intents(&mut surface).as_array().unwrap().len(), 1);
        assert!(surface.prepare_submission(SESSION.into()).is_ok());
    }
    let mut surface = preparing(draft);
    surface
        .accept_preparation("{}")
        .expect_err("no preparation");
    assert!(!surface.accept_preparation(model).unwrap());
    let told = intents(&mut surface);
    let message = told[0]["message"].as_str().unwrap();
    assert!(message.contains("no native backend"));

    // Another try may work, so the exact submission stays.
    let mut surface = preparing("hello");
    assert!(!surface.refuse_preparation("browser_busy").unwrap());
    assert_eq!(surface.draft(), "");
    assert!(surface.accept_preparation(model).unwrap());
    // From then on it may have been sent.
    surface
        .refuse_preparation("invalid_request")
        .expect_err("prepared");
    surface.accept_preparation("{}").expect_err("prepared");
}

/// Show the next frame at `shown`, and leave it on the screen until a question in it was read.
/// Returns the time by then.
fn present_until_read(surface: &mut SessionSurface, shown: web_time::Instant) -> web_time::Instant {
    surface.set_question_clock(shown);
    let _ = present(surface);
    let read = shown + READ_TIME;
    surface.set_question_clock(read);
    let _ = surface.advance();
    read
}

/// A question that takes a typed answer.
fn typed_question(id: &str) -> bcode_session_view_models::InteractionViewSummary {
    let request = bcode_question_plugin::parse_question_request(
        serde_json::json!({"questions":[{"question":"Describe","required":false}]}),
    )
    .unwrap();
    let controller =
        bcode_question_plugin::presentation::QuestionInteractionController::new(request);
    let mut interaction = question_interaction(id, "?");
    interaction.snapshot = Some(serde_json::to_value(controller.snapshot()).unwrap());
    interaction
}

#[test]
fn an_answer_full_of_quotes_reaches_the_platform_and_a_longer_one_locks_nothing() {
    // What the platform takes from `take_intents`.
    const PLATFORM_LIMIT: usize = 256 * 1024;
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.interactions.push(typed_question("q1"));
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    present_until_read(&mut surface, web_time::Instant::now());
    let paste = |length| serde_json::json!({"type":"paste","text":"\"".repeat(length)}).to_string();
    surface.input(&paste(40_000)).unwrap();
    assert_eq!(intents(&mut surface)[0]["type"], "unavailable");
    let _ = present(&mut surface);
    surface.input(&paste(31_000)).unwrap();
    let sent = surface.take_intents().unwrap();
    assert!(sent.len() > 64 * 1024 && sent.len() <= PLATFORM_LIMIT);
    let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent[0]["type"], "control");
}

#[test]
fn a_held_key_answers_no_dialog_whatever_it_is_bound_to() {
    let stroke = |key: &str| serde_json::json!([{"key":key,"ctrl":true,"alt":false,"shift":false,"meta":false}]);
    let bind = |scope: &str, key: &str, action: &str| serde_json::json!({"scope":scope,"chord":stroke(key),"binding":{"type":"host","action":action}});
    let mut policy = visual_policy("held", "bcode.shell");
    policy["bindings"] = serde_json::json!([
        bind("question", "s", "question.submit"),
        bind("question", "x", "question.cancel"),
        bind("question", "o", "question.activate"),
        bind("question", "n", "question.next"),
        bind("permission", "y", "app.permission.approve"),
        bind("permission", "ArrowDown", "tui.select.confirm"),
    ]);
    let press = |surface: &mut SessionSurface, key: &str, repeat: bool| {
        surface
            .input(
                &serde_json::json!({"type":"key","key":key,"code":key,"ctrl":true,"repeat":repeat})
                    .to_string(),
            )
            .unwrap();
        intents(surface)
    };
    let mut surface = SessionSurface::new(SESSION.into(), 100, 30).unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.interactions.push(typed_question("q1"));
    surface
        .accept_snapshot(&envelope(1, &snapshot, Some(&policy)))
        .unwrap();
    present_until_read(&mut surface, web_time::Instant::now());
    for key in ["s", "x", "o"] {
        assert_eq!(
            press(&mut surface, key, true),
            serde_json::json!([]),
            "{key}"
        );
    }
    assert_eq!(
        press(&mut surface, "n", true)[0]["type"],
        "control",
        "moves"
    );
    surface.acknowledge_control();
    let _ = present(&mut surface);
    assert_eq!(press(&mut surface, "s", false)[0]["type"], "control");

    snapshot.interactions.clear();
    snapshot.permissions.push(permission("p1"));
    surface
        .accept_snapshot(&envelope(2, &snapshot, Some(&policy)))
        .unwrap();
    let _ = present(&mut surface);
    for key in ["y", "ArrowDown"] {
        assert_eq!(
            press(&mut surface, key, true),
            serde_json::json!([]),
            "{key}"
        );
    }
    assert_eq!(press(&mut surface, "y", false)[0]["type"], "control");
}

fn permission(id: &str) -> bcode_session_view_models::PermissionView {
    serde_json::from_value(serde_json::json!({"permission_id":id,"session_id":SESSION,"tool_call_id":"call",
        "tool_name":"tool","producer_plugin_id":null,"arguments_json":"{}","agent_id":"build","batch":null,
        "title":null,"policy_source":null,"detail":null,"resolved":false,"approved":null,"can_remember":false}))
    .unwrap()
}

#[test]
fn a_denial_is_confirmed_only_once_that_step_was_shown() {
    let mut surface = SessionSurface::new(SESSION.into(), 100, 30).unwrap();
    surface
        .configure_bindings(r#"{"ctrl+n":"permission_deny","enter":"select_confirm"}"#)
        .unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.permissions.push(permission("p1"));
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    let choices = surface.input_context().unwrap();
    key(&mut surface, "n", true);
    // In the same frame, and in a later one but made before it.
    surface.input_from(ENTER, &choices).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    let _ = present(&mut surface);
    surface.input_from(ENTER, &choices).unwrap();
    surface.input_from(&typed("y"), &choices).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    assert_eq!(surface.draft(), "", "it was meant for the dialog");
    let confirmation = surface.input_context().unwrap();
    assert_ne!(confirmation, choices);
    surface.input_from(ENTER, &confirmation).unwrap();
    assert_eq!(intents(&mut surface)[0]["type"], "control");
}

#[test]
fn a_blank_draft_and_a_held_key_submit_nothing() {
    let held = r#"{"type":"key","key":"Enter","code":"Enter","repeat":true}"#;
    let mut surface = SessionSurface::new(SESSION.into(), 80, 20).unwrap();
    let mut snapshot = empty_snapshot();
    surface
        .accept_snapshot(&envelope(1, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    assert!(!surface.input(ENTER).unwrap());
    surface.input(&typed(" ")).unwrap();
    assert!(!surface.input(ENTER).unwrap());
    surface.input(&typed("message")).unwrap();
    assert!(!surface.input(held).unwrap());
    // Nor does the key answer a dialog that appears while it is held.
    snapshot.interactions.push(question_interaction("q1", "?"));
    surface
        .accept_snapshot(&envelope(2, &snapshot, None))
        .unwrap();
    let _ = present(&mut surface);
    surface.input(held).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    present_until_read(&mut surface, web_time::Instant::now());
    surface.input(held).unwrap();
    assert_eq!(surface.take_intents().unwrap(), "[]");
    surface.input(ENTER).unwrap();
    assert_eq!(intents(&mut surface)[0]["type"], "control");
}

fn sample_controls() -> bcode_session_view_models::controls::SessionControlsCatalog {
    use bcode_session_view_models::controls::{
        AgentChoiceView, EffortChoiceView, ModelChoiceView, SessionControlsCatalog,
        WebCommandChoiceView, WebCommandSource,
    };
    SessionControlsCatalog {
        models: vec![
            ModelChoiceView {
                provider_plugin_id: "bcode.fake-provider".into(),
                provider_name: Some("Fake".into()),
                model_id: "fake-echo".into(),
                display_name: "Fake Echo".into(),
                account_reference: None,
                external_auth_binding: None,
                current: true,
                available: true,
                unavailable_reason: None,
            },
            ModelChoiceView {
                provider_plugin_id: "bcode.fake-provider".into(),
                provider_name: Some("Fake".into()),
                model_id: "fake-cache-explicit".into(),
                display_name: "Fake Cache".into(),
                account_reference: None,
                external_auth_binding: None,
                current: false,
                available: true,
                unavailable_reason: None,
            },
            ModelChoiceView {
                provider_plugin_id: "bcode.fake-provider".into(),
                provider_name: Some("Fake".into()),
                model_id: "denied-model".into(),
                display_name: "Denied".into(),
                account_reference: None,
                external_auth_binding: None,
                current: false,
                available: false,
                unavailable_reason: Some("Not available on this account.".into()),
            },
        ],
        agents: vec![
            AgentChoiceView {
                agent_id: "build".into(),
                name: "Build".into(),
                description: "Implementation".into(),
                aliases: vec!["build".into()],
                read_only: false,
                current: true,
                available: true,
                unavailable_reason: None,
            },
            AgentChoiceView {
                agent_id: "disabled-agent".into(),
                name: "Disabled".into(),
                description: String::new(),
                aliases: Vec::new(),
                read_only: false,
                current: false,
                available: false,
                unavailable_reason: Some("Disabled".into()),
            },
            AgentChoiceView {
                agent_id: "plan".into(),
                name: "Plan".into(),
                description: "Read-only".into(),
                aliases: vec!["plan".into()],
                read_only: true,
                current: false,
                available: true,
                unavailable_reason: None,
            },
        ],
        efforts: vec![
            EffortChoiceView {
                value: "low".into(),
                current: false,
                is_default: false,
                available: true,
                unavailable_reason: None,
            },
            EffortChoiceView {
                value: "high".into(),
                current: true,
                is_default: false,
                available: true,
                unavailable_reason: None,
            },
        ],
        default_effort: Some("medium".into()),
        can_compact: true,
        can_rename: true,
        commands: vec![
            WebCommandChoiceView {
                name: "compact".into(),
                aliases: Vec::new(),
                usage: "/compact".into(),
                description: "Compact the current session context".into(),
                takes_arguments: false,
                source: WebCommandSource::Builtin,
            },
            WebCommandChoiceView {
                name: "rename".into(),
                aliases: Vec::new(),
                usage: "/rename <title>".into(),
                description: "Rename this session".into(),
                takes_arguments: true,
                source: WebCommandSource::Builtin,
            },
            WebCommandChoiceView {
                name: "ping".into(),
                aliases: Vec::new(),
                usage: "/ping [msg]".into(),
                description: "Ping plugin command".into(),
                takes_arguments: true,
                source: WebCommandSource::Plugin,
            },
        ],
        ..SessionControlsCatalog::default()
    }
}

fn envelope_with_controls(
    revision: u64,
    snapshot: &SessionViewSnapshot,
    controls: &bcode_session_view_models::controls::SessionControlsCatalog,
    policy: Option<&serde_json::Value>,
) -> String {
    let mut value = serde_json::json!({
        "schema_version": 1,
        "epoch": EPOCH,
        "revision": revision,
        "controls": controls,
        "snapshot": snapshot,
    });
    if let Some(policy) = policy {
        value["policy"] = policy.clone();
    }
    value.to_string()
}

#[test]
fn session_controls_fencing_and_roundtrip() {
    let mut surface = SessionSurface::new(SESSION.into(), 100, 20).unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.title = Some("Initial Title".into());
    snapshot.runtime.requested_model_id = Some("fake-echo".into());
    snapshot.runtime.agent_id = Some("build".into());
    snapshot.runtime.reasoning_effort = Some("high".into());
    let controls = sample_controls();
    surface
        .accept_snapshot(&envelope_with_controls(1, &snapshot, &controls, None))
        .unwrap();
    let _ = present(&mut surface);

    // Chrome accessibility description reflects active model, agent, and effort.
    let a11y = surface.accessibility().unwrap();
    assert!(a11y.contains("model: fake-echo"), "{a11y}");
    assert!(a11y.contains("agent: build"), "{a11y}");
    assert!(a11y.contains("effort: high"), "{a11y}");

    // Exported controls JSON carries title and catalog.
    let exported: serde_json::Value =
        serde_json::from_str(&surface.session_controls().unwrap()).unwrap();
    assert_eq!(exported["title"], "Initial Title");
    assert_eq!(exported["controls"]["models"].as_array().unwrap().len(), 3);

    // Observation-fenced preparation admits only listed, available choices.
    let mut state = bcode_tui_web::SnapshotState::new(SESSION.into()).unwrap();
    state
        .accept(&envelope_with_controls(1, &snapshot, &controls, None))
        .unwrap();

    let set_model = r#"{"type":"set_model","provider_plugin_id":"bcode.fake-provider","model_id":"fake-cache-explicit"}"#;
    assert!(state.prepare_control(set_model).is_ok());
    assert!(
        state
            .accept_control(
                set_model,
                r#"{"schema_version":1,"outcome":{"type":"none"}}"#
            )
            .is_ok()
    );
    assert!(
        state
            .prepare_control(r#"{"type":"set_model","provider_plugin_id":"bcode.fake-provider","model_id":"denied-model"}"#)
            .is_err()
    );
    assert!(
        state
            .prepare_control(r#"{"type":"set_model","provider_plugin_id":"bcode.fake-provider","model_id":"unlisted"}"#)
            .is_err()
    );

    let set_agent = r#"{"type":"set_agent","agent_id":"plan"}"#;
    assert!(state.prepare_control(set_agent).is_ok());
    assert!(
        state
            .accept_control(
                set_agent,
                r#"{"schema_version":1,"outcome":{"type":"none"}}"#
            )
            .is_ok()
    );
    assert!(
        state
            .prepare_control(r#"{"type":"set_agent","agent_id":"disabled-agent"}"#)
            .is_err()
    );

    let set_effort = r#"{"type":"set_reasoning","effort":"low"}"#;
    assert!(state.prepare_control(set_effort).is_ok());
    assert!(
        state
            .accept_control(
                set_effort,
                r#"{"schema_version":1,"outcome":{"type":"none"}}"#
            )
            .is_ok()
    );
    assert!(
        state
            .prepare_control(r#"{"type":"set_reasoning","effort":"turbo"}"#)
            .is_err()
    );

    let compact = r#"{"type":"compact_context"}"#;
    assert!(state.prepare_control(compact).is_ok());
    assert!(
        state
            .accept_control(
                compact,
                r#"{"schema_version":1,"outcome":{"type":"context_compacted","message":"Compacted."}}"#
            )
            .is_ok()
    );

    let rename = r#"{"type":"rename_session","name":"Renamed"}"#;
    assert!(state.prepare_control(rename).is_ok());
    assert!(
        state
            .prepare_control(r#"{"type":"rename_session","name":"bad\nname"}"#)
            .is_err()
    );

    let run_cmd = r#"{"type":"run_command","input":"/ping hi"}"#;
    assert!(state.prepare_control(run_cmd).is_ok());
    assert!(
        state
            .accept_control(
                run_cmd,
                r#"{"schema_version":1,"outcome":{"type":"none"},"command":{"success":true,"message":"pong"}}"#
            )
            .is_ok()
    );
    assert!(
        state
            .accept_control(run_cmd, r#"{"schema_version":1,"outcome":{"type":"none"}}"#)
            .is_err(),
        "run_command requires a command result payload"
    );
    assert!(
        state
            .prepare_control(r#"{"type":"run_command","input":"/theme"}"#)
            .is_err()
    );
}

#[test]
fn slash_completion_execution_terminal_only_and_unknown_confirmation() {
    let mut surface = SessionSurface::new(SESSION.into(), 100, 20).unwrap();
    let snapshot = empty_snapshot();
    let controls = sample_controls();
    surface
        .accept_snapshot(&envelope_with_controls(1, &snapshot, &controls, None))
        .unwrap();
    let _ = present(&mut surface);

    // 1. Completion offers listed web commands and Tab completes the selected one.
    surface.input(&typed("/co")).unwrap();
    let frame = present(&mut surface);
    let rendered = frame.rows.join("\n");
    assert!(rendered.contains("/compact"), "{rendered}");
    assert!(!rendered.contains("/theme"), "{rendered}");
    surface
        .input(r#"{"type":"key","key":"Tab","code":"Tab"}"#)
        .unwrap();
    assert_eq!(surface.draft(), "/compact");

    // 2. Submitting a listed web command clears draft and emits run_command control (not submit).
    assert!(!surface.input(ENTER).unwrap());
    assert_eq!(surface.draft(), "");
    let emitted = intents(&mut surface);
    assert_eq!(emitted.as_array().unwrap().len(), 1);
    assert_eq!(emitted[0]["type"], "control");
    let action: serde_json::Value =
        serde_json::from_str(emitted[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(action["type"], "run_command");
    assert_eq!(action["input"], "/compact");

    // 3. Submitting a terminal-only command refuses without sending to the model.
    surface.input(&typed("/theme")).unwrap();
    assert!(!surface.input(ENTER).unwrap());
    let emitted = intents(&mut surface);
    assert_eq!(emitted.as_array().unwrap().len(), 1);
    assert_eq!(emitted[0]["type"], "unavailable");
    assert!(
        emitted[0]["message"].as_str().unwrap().contains("terminal"),
        "{emitted:?}"
    );
    assert_eq!(surface.draft(), "/theme");

    // Clear draft, then test an unknown slash command: never sent without confirmation.
    for _ in 0..6 {
        surface
            .input(r#"{"type":"key","key":"Backspace","code":"Backspace"}"#)
            .unwrap();
    }
    surface.input(&typed("/unknown-cmd hello")).unwrap();
    assert!(!surface.input(ENTER).unwrap());
    let emitted = intents(&mut surface);
    assert_eq!(emitted.as_array().unwrap().len(), 1);
    assert_eq!(emitted[0]["type"], "confirm_slash");
    assert_eq!(emitted[0]["command"], "/unknown-cmd");
    assert_eq!(emitted[0]["text"], "/unknown-cmd hello");

    // Explicit confirmation admits the exact draft; second confirmation without re-trigger fails.
    assert!(surface.confirm_slash_submission());
    assert!(!surface.confirm_slash_submission());
}

#[test]
fn bound_keys_cycle_agent_effort_rename_and_hint_on_unsupported_host_actions() {
    let mut surface = SessionSurface::new(SESSION.into(), 100, 20).unwrap();
    let mut snapshot = empty_snapshot();
    snapshot.title = Some("Old Name".into());
    snapshot.runtime.agent_id = Some("build".into());
    snapshot.runtime.reasoning_effort = Some("high".into());
    let controls = sample_controls();

    let host = |key: &str, ctrl: bool, alt: bool, shift: bool, action: &str| {
        serde_json::json!({
            "scope": "chat",
            "chord": [{"key": key, "ctrl": ctrl, "alt": alt, "shift": shift, "meta": false}],
            "binding": {"type": "host", "action": action},
        })
    };
    let mut policy = visual_policy("keys", "bcode.shell");
    policy["bindings"] = serde_json::json!([
        host("Tab", false, false, false, "tui.agent.cycle"),
        host("e", false, true, false, "tui.thinking.effort.cycle"),
        host("r", false, true, false, "tui.session.rename"),
        // BMUX typed notation: Ctrl+Shift+P normalizes to uppercase "P" with shift=true.
        host("P", true, false, true, "app.command_palette"),
        host("k", true, false, false, "tui.session.search"),
        host("v", false, true, false, "app.clipboard.pasteImage"),
        host("y", false, true, false, "tui.tools.expandAll"),
        host("v", true, false, false, "clipboard.pasteImage"),
    ]);
    surface
        .accept_snapshot(&envelope_with_controls(
            1,
            &snapshot,
            &controls,
            Some(&policy),
        ))
        .unwrap();
    let _ = present(&mut surface);

    // CycleAgent skips disabled-agent and picks plan.
    let tab_event = r#"{"type":"key","key":"Tab","code":"Tab"}"#;
    assert!(surface.captures_key(tab_event));
    surface.input(tab_event).unwrap();
    let emitted = intents(&mut surface);
    assert_eq!(emitted[0]["type"], "control");
    let action: serde_json::Value =
        serde_json::from_str(emitted[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        action,
        serde_json::json!({"type": "set_agent", "agent_id": "plan"})
    );

    // CycleEffort wraps from high to low.
    let effort_event = r#"{"type":"key","key":"e","code":"KeyE","alt":true}"#;
    assert!(surface.captures_key(effort_event));
    surface.input(effort_event).unwrap();
    let emitted = intents(&mut surface);
    let action: serde_json::Value =
        serde_json::from_str(emitted[0]["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        action,
        serde_json::json!({"type": "set_reasoning", "effort": "low"})
    );

    // RenameSession opens rename dialog with current title.
    let rename_event = r#"{"type":"key","key":"r","code":"KeyR","alt":true}"#;
    assert!(surface.captures_key(rename_event));
    surface.input(rename_event).unwrap();
    let emitted = intents(&mut surface);
    assert_eq!(
        emitted[0],
        serde_json::json!({"type": "open_rename", "current_title": "Old Name"})
    );

    // Browser-reserved Ctrl+V stays with the browser even when bound to an unsupported action.
    assert!(!surface.captures_key(r#"{"type":"key","key":"v","code":"KeyV","ctrl":true}"#));
    assert!(!surface.captures_key(r#"{"type":"key","key":"r","code":"KeyR","ctrl":true}"#));

    // Non-browser-reserved unsupported chat bindings ARE captured through captures_key and emit hints.
    for (event, expected_substring) in [
        (
            r#"{"type":"key","key":"P","code":"KeyP","ctrl":true,"shift":true}"#,
            "Command palette",
        ),
        (
            r#"{"type":"key","key":"k","code":"KeyK","ctrl":true}"#,
            "Sessions link",
        ),
        (
            r#"{"type":"key","key":"v","code":"KeyV","alt":true}"#,
            "Pasting images",
        ),
        (
            r#"{"type":"key","key":"y","code":"KeyY","alt":true}"#,
            "expand or collapse",
        ),
    ] {
        assert!(
            surface.captures_key(event),
            "expected captures_key to admit unsupported non-browser chord {event}"
        );
        surface.input(event).unwrap();
        let emitted = intents(&mut surface);
        assert_eq!(emitted[0]["type"], "unavailable");
        assert!(
            emitted[0]["message"]
                .as_str()
                .unwrap()
                .contains(expected_substring),
            "{emitted:?}"
        );
    }
}
