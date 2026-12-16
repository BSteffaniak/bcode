use super::*;
use crate::test_support::{Call, FakeSource, permission, question, run};
use bcode_plugin_sdk::tui::PluginTask;
use bcode_plugin_sdk::tui::keymap::KeymapRegistry;
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Point;
use serde_json::json;

/// A host with the inbox's default bindings that queues spawned work for the test to run.
struct Host {
    keymap: KeymapRegistry,
    tasks: Mutex<Vec<PluginTask>>,
}

impl Host {
    fn new() -> Self {
        let mut keymap = KeymapRegistry::default();
        for action in crate::tui::keymap_actions() {
            keymap.register(action).unwrap();
        }
        Self {
            keymap,
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// Run every queued task (and any they queue) to completion.
    fn run_tasks(&self) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        loop {
            let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                runtime.block_on(task);
            }
        }
    }
}

impl PluginTuiHost for Host {
    fn spawn(&self, task: PluginTask) {
        self.tasks.lock().unwrap().push(task);
    }
    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) {
        task();
    }
    fn request_redraw(&self) {}
    fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
        self.keymap.action_for_key(scope, stroke).map(str::to_owned)
    }
    fn keymap_is_overridden(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> bool {
        self.keymap.is_overridden_key(scope, stroke)
    }
    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.keymap
            .keys_for_action(scope, action)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
}

fn key(stroke: &str) -> Event {
    Event::Key(bmux_keyboard::parse_key_stroke(stroke).unwrap())
}

/// A surface over `source` after its first read completed.
fn loaded(source: FakeSource, viewer: Option<SessionId>, host: &Host) -> InboxSurface {
    let mut surface = InboxSurface::new(Arc::new(source), viewer);
    surface.prepare_keymap(host);
    surface.poll(host);
    host.run_tasks();
    surface.poll(host);
    surface
}

fn render(surface: &mut InboxSurface, host: &Host, width: u16, height: u16) -> Buffer {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    surface.render_with_host(
        area,
        &mut PaintCx::new(&mut Frame::new(&mut buffer)),
        None,
        host,
    );
    buffer
}

fn text(buffer: &Buffer, height: u16) -> String {
    (0..height)
        .filter_map(|row| buffer.row_symbols(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn fixture() -> (FakeSource, SessionId) {
    let viewer = SessionId::new();
    let other = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(viewer, None, "Fix tests");
    source.permissions = vec![
        permission(
            "perm-1",
            other,
            "shell",
            &json!({ "command": "rm -rf build" }),
        ),
        permission(
            "perm-2",
            viewer,
            "shell",
            &json!({ "command": "cargo test" }),
        ),
    ];
    source.questions = vec![question("ex-1", other, json!({ "question": "Which one?" }))];
    source.runs = Some(vec![run(
        "run-1",
        None,
        1_000,
        None,
        &[(3, "answer", "k", "input", Some("Name?"), None)],
    )]);
    (source, viewer)
}

fn assert_within(regions: Regions, area: Rect) {
    for region in [regions.list, regions.detail, regions.answer, regions.hints] {
        if region.is_empty() {
            continue;
        }
        assert!(
            region.x >= area.x && region.right() <= area.right(),
            "{region:?} in {area:?}"
        );
        assert!(
            region.y >= area.y && region.bottom() <= area.bottom(),
            "{region:?} in {area:?}"
        );
    }
}

#[test]
fn empty_inbox_says_nothing_is_waiting() {
    let host = Host::new();
    let mut surface = loaded(FakeSource::new(), None, &host);
    let buffer = render(&mut surface, &host, 80, 12);
    assert!(text(&buffer, 12).contains("Nothing is waiting on you"));
    assert!(
        surface.regions().list.is_empty(),
        "no list, so no list hit region"
    );
}

#[test]
fn groups_mine_first_and_selects_the_first_item() {
    let (source, viewer) = fixture();
    let host = Host::new();
    let mut surface = loaded(source, Some(viewer), &host);
    let buffer = render(&mut surface, &host, 120, 20);
    let screen = text(&buffer, 20);
    let mine = screen.find("Related to this session (1)").expect(&screen);
    let rest = screen.find("Everything else (3)").expect(&screen);
    assert!(mine < rest, "{screen}");
    assert_eq!(surface.selected_item().unwrap().id, "perm:perm-2");
    // The detail pane shows the selected item's full arguments.
    assert!(screen.contains("\"command\": \"cargo test\""), "{screen}");
    // Hints show only what applies to the selection, with effective keys.
    assert!(screen.contains("a Approve"), "{screen}");
    assert!(!screen.contains("Answer"), "{screen}");
}

#[test]
fn renders_within_bounds_at_every_size() {
    let (source, viewer) = fixture();
    let host = Host::new();
    let mut surface = loaded(source, Some(viewer), &host);
    for (width, height) in [
        (0, 0),
        (0, 10),
        (10, 0),
        (1, 1),
        (3, 2),
        (12, 4),
        (30, 6),
        (59, 9),
        (60, 10),
        (99, 30),
        (100, 30),
        (240, 60),
    ] {
        let area = Rect::new(0, 0, width, height);
        render(&mut surface, &host, width, height);
        assert_within(surface.regions(), area);
        if width == 0 || height == 0 {
            assert_eq!(surface.regions(), Regions::default(), "{width}x{height}");
        }
    }
    // Narrow layouts stack the panes; short ones drop the detail pane.
    render(&mut surface, &host, 60, 30);
    let regions = surface.regions();
    assert!(regions.detail.y > regions.list.y);
    render(&mut surface, &host, 60, 8);
    assert!(surface.regions().detail.is_empty());
    render(&mut surface, &host, 120, 30);
    let regions = surface.regions();
    assert!(regions.detail.x > regions.list.x);
}

#[test]
fn wide_and_combining_text_stays_contained() {
    let session = SessionId::new();
    let mut source = FakeSource::new();
    source.permissions = vec![
        permission(
            "cjk",
            session,
            "shell",
            &json!({ "command": "echo 你好世界你好世界你好世界" }),
        ),
        permission(
            "emoji",
            session,
            "shell",
            &json!({ "command": "echo 🚀👩‍👩‍👧 done" }),
        ),
        permission(
            "mark",
            session,
            "shell",
            &json!({ "command": "echo cafe\u{301} e\u{301}" }),
        ),
    ];
    let host = Host::new();
    let mut surface = loaded(source, None, &host);
    for width in [1, 2, 5, 9, 17, 40, 61, 120] {
        let buffer = render(&mut surface, &host, width, 14);
        assert_within(surface.regions(), Rect::new(0, 0, width, 14));
        for row in 0..14 {
            if let Some(symbols) = buffer.row_symbols(row) {
                assert!(
                    bmux_tui::text_width::display_width(&symbols) <= usize::from(width),
                    "row {row} overflows {width}: {symbols}"
                );
            }
        }
    }
    let buffer = render(&mut surface, &host, 120, 14);
    assert!(text(&buffer, 14).contains("你好世界"));
}

#[test]
fn navigation_skips_headings_and_follows_identity_across_refreshes() {
    let (source, viewer) = fixture();
    let host = Host::new();
    let mut surface = loaded(source, Some(viewer), &host);
    render(&mut surface, &host, 120, 20);
    surface.handle_event(&key("down"), &host);
    assert_eq!(surface.selected_item().unwrap().id, "gate:run-1:3:answer/k");
    surface.handle_event(&key("j"), &host);
    surface.handle_event(&key("end"), &host);
    assert_eq!(surface.selected_item().unwrap().id, "ask:ex-1");
    surface.handle_event(&key("home"), &host);
    surface.handle_event(&key("up"), &host);
    assert_eq!(surface.selected_item().unwrap().id, "perm:perm-2");

    surface.handle_event(&key("j"), &host);
    surface.handle_event(&key("j"), &host);
    assert_eq!(surface.selected_item().unwrap().id, "perm:perm-1");
    // perm-1 moves when the gate goes away: the selection follows it.
    let mut snapshot = surface.snapshot.clone().unwrap();
    snapshot.items.retain(|item| !item.id.starts_with("gate:"));
    surface.apply_snapshot(snapshot.clone());
    assert_eq!(surface.selected_item().unwrap().id, "perm:perm-1");
    // When it is resolved elsewhere, the selection keeps its position.
    snapshot.items.retain(|item| item.id != "perm:perm-1");
    surface.apply_snapshot(snapshot);
    assert_eq!(surface.selected_item().unwrap().id, "ask:ex-1");
}

#[test]
fn clicking_a_painted_row_selects_that_item() {
    let (source, viewer) = fixture();
    let host = Host::new();
    let mut surface = loaded(source, Some(viewer), &host);
    for (width, height) in [(120, 20), (50, 20)] {
        let buffer = render(&mut surface, &host, width, height);
        let list = surface.regions().list;
        let row = (list.y..list.bottom())
            .find(|row| {
                buffer
                    .row_symbols(*row)
                    .is_some_and(|symbols| symbols.contains("Which one?"))
            })
            .expect("question row painted");
        let at = Point::new(list.x + 2, row);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            surface.handle_event(&Event::Mouse(MouseEvent::new(kind, at)), &host);
        }
        assert_eq!(surface.selected_item().unwrap().id, "ask:ex-1", "{width}");
        surface.handle_event(&key("home"), &host);
        // A click outside every region does nothing.
        let outside = Point::new(width + 5, height + 5);
        surface.handle_event(
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                outside,
            )),
            &host,
        );
        assert_eq!(surface.selected_item().unwrap().id, "perm:perm-2");
    }
}

#[test]
fn one_key_actions_route_to_the_source_and_refresh() {
    let (source, viewer) = fixture();
    let source = Arc::new(source);
    let host = Host::new();
    let mut surface = InboxSurface::new(Arc::clone(&source) as Arc<dyn InboxSource>, Some(viewer));
    surface.prepare_keymap(&host);
    surface.poll(&host);
    host.run_tasks();
    surface.poll(&host);
    render(&mut surface, &host, 120, 20);

    surface.handle_event(&key("m"), &host);
    host.run_tasks();
    surface.poll(&host);
    assert_eq!(
        source.calls(),
        [Call::Permission {
            permission_id: "perm-2".into(),
            approved: true,
            remember: true,
        }]
    );
    let (status, error) = surface.status.clone().unwrap();
    assert!(!error && status.contains("Approved"), "{status}");
    assert!(surface.fetching, "an action triggers a refresh");
    host.run_tasks();
    surface.poll(&host);

    assert!(matches!(
        surface.handle_event(&key("o"), &host),
        PluginTuiAction::OpenSession { session_id } if session_id == viewer
    ));
    // Questions cannot be approved here: nothing reaches a source.
    surface.handle_event(&key("end"), &host);
    surface.handle_event(&key("a"), &host);
    host.run_tasks();
    assert_eq!(source.calls().len(), 1);
    assert!(surface.status.clone().unwrap().1);

    surface.handle_event(&key("home"), &host);
    surface.handle_event(&key("j"), &host);
    assert!(matches!(
        surface.handle_event(&key("w"), &host),
        PluginTuiAction::OpenSurface { plugin_id, surface_id, options }
            if plugin_id == "bcode.workflow" && surface_id == "workflows"
                && options["target"] == "run-1"
    ));
    assert!(matches!(
        surface.handle_event(&key("q"), &host),
        PluginTuiAction::Close { .. }
    ));
}

#[test]
fn input_gates_are_answered_from_the_answer_field() {
    let (source, viewer) = fixture();
    let source = Arc::new(source);
    let host = Host::new();
    let mut surface = InboxSurface::new(Arc::clone(&source) as Arc<dyn InboxSource>, Some(viewer));
    surface.prepare_keymap(&host);
    surface.poll(&host);
    host.run_tasks();
    surface.poll(&host);
    surface.handle_event(&key("j"), &host);
    surface.handle_event(&key("i"), &host);
    for stroke in ["shift+a", "d", "a"] {
        surface.handle_event(&key(stroke), &host);
    }
    let buffer = render(&mut surface, &host, 80, 20);
    assert!(text(&buffer, 20).contains("Answer gate:run-1:3:answer/k"));
    assert!(!surface.regions().answer.is_empty());
    surface.handle_event(&key("enter"), &host);
    host.run_tasks();
    assert!(matches!(
        source.calls().as_slice(),
        [Call::Signal { value, .. }] if value == &json!("Ada")
    ));
    assert!(surface.answer.is_none());

    // Escape cancels without sending.
    surface.handle_event(&key("i"), &host);
    surface.handle_event(&key("x"), &host);
    surface.handle_event(&key("escape"), &host);
    host.run_tasks();
    assert_eq!(source.calls().len(), 1);
}

#[test]
fn answers_to_structured_gates_must_be_json() {
    let schema = json!({ "type": "object" });
    assert_eq!(
        answer_value("{\"a\":1}", Some(&schema)),
        Ok(json!({ "a": 1 }))
    );
    assert!(answer_value("plain", Some(&schema)).is_err());
    assert_eq!(answer_value("plain", None), Ok(json!("plain")));
    assert_eq!(
        answer_value("{\"a\":1}", Some(&json!({ "type": "string" }))),
        Ok(json!("{\"a\":1}"))
    );
}

#[test]
fn read_failures_keep_the_last_inbox_and_say_why() {
    let host = Host::new();
    let source = FakeSource {
        unreachable: true,
        ..FakeSource::new()
    };
    let mut surface = loaded(source, None, &host);
    let buffer = render(&mut surface, &host, 120, 10);
    let screen = text(&buffer, 10);
    assert!(screen.contains("loading"), "{screen}");
    assert!(
        surface
            .status
            .clone()
            .unwrap()
            .0
            .contains("bcode server status")
    );
}
