//! Behaviour and frame tests of the Atlas plane with one snapped session panel.

use std::cell::RefCell;
use std::path::PathBuf;

use bcode_session_models::{
    PermissionRememberOption, PermissionRememberScope, SessionId, ToolExchangeResolution,
};
use bcode_session_view::SessionView;
use bcode_session_view_models::{
    ChatMessageView, InteractionViewState, InteractionViewSummary, PermissionBatchView,
    PermissionView, PromptPlacementView, SessionViewAction, SessionViewSnapshot,
    ToolInvocationView, ToolInvocationViewStatus, ToolTimingView, TranscriptViewItem,
    TranscriptViewItemId, TranscriptViewItemKind,
};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::PaintCx;
use bmux_tui::snapshot::{check_snapshot, frame_snapshot};
use bmux_tui::style::Modifier;
use serde_json::json;

use std::time::Instant;

use bcode_atlas::coordinator::Command;
use bcode_atlas::plugins::PluginTask;
use bcode_atlas::source::SourceCapabilities;
use bcode_atlas_models::AtlasViewState;
use bcode_session_models::{SessionDiscoveryScope, SessionSummary, SessionTitleSource};

use crate::app::{AppMessage, Atlas, Host};
use crate::bands::live::PERMISSION_PRESS;
use crate::feed::{FeedCommand, FeedUpdate};
use crate::keymap::AtlasKeymap;
use crate::panel::{DOCK_GUARD, Dispatch, Focus, PanelId};
use crate::world::World;

#[derive(Default)]
pub struct RecordingHost {
    pub dispatched: RefCell<Vec<Dispatch>>,
    pub feeds: RefCell<Vec<FeedCommand>>,
    pub followed: RefCell<Vec<(PanelId, SessionId, bool)>>,
    pub unfollowed: RefCell<Vec<PanelId>>,
    pub submitted: RefCell<Vec<Command>>,
    pub visuals: RefCell<Vec<crate::visuals::VisualRequest>>,
    pub copied: RefCell<Vec<String>>,
    pub searches: RefCell<Vec<(u64, String)>>,
    pub resolves: RefCell<Vec<SessionId>>,
}

impl Host for RecordingHost {
    fn dispatch(&self, _panel: PanelId, dispatch: Dispatch) {
        self.dispatched.borrow_mut().push(dispatch);
    }

    fn feed(&self, _panel: PanelId, command: FeedCommand) {
        self.feeds.borrow_mut().push(command);
    }

    fn follow(&self, panel: PanelId, session: SessionId, live: bool) {
        self.followed.borrow_mut().push((panel, session, live));
    }

    fn unfollow(&self, panel: PanelId) {
        self.unfollowed.borrow_mut().push(panel);
    }

    fn submit(&self, commands: Vec<Command>) {
        self.submitted.borrow_mut().extend(commands);
    }

    fn plugin_tasks(&self, _tasks: Vec<PluginTask>) {}

    fn render_visual(&self, request: crate::visuals::VisualRequest) {
        self.visuals.borrow_mut().push(request);
    }

    fn copy(&self, text: String) {
        self.copied.borrow_mut().push(text);
    }

    fn search_sessions(
        &self,
        serial: u64,
        _scope: bcode_session_models::SessionDiscoveryScope,
        text: String,
        _limit: usize,
    ) {
        self.searches.borrow_mut().push((serial, text));
    }

    fn resolve_session(&self, session: SessionId) {
        self.resolves.borrow_mut().push(session);
    }
}

/// The instant tests start at.
pub fn now() -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// A catalog row of `id` (child of `parent`) created at `created`.
pub fn summary(id: SessionId, parent: Option<SessionId>, created: u64) -> SessionSummary {
    SessionSummary {
        parent_id: parent,
        id,
        name: Some(format!("session {created}")),
        explicit_name: None,
        derived_title: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        title_source: SessionTitleSource::default(),
        client_count: 0,
        created_at_ms: created,
        updated_at_ms: created,
        working_directory: "/repo".into(),
        import: None,
        execution: None,
        location: None,
        origin: None,
    }
}

/// An empty world over the current daemon's limits.
pub fn world() -> World {
    World::new(
        AtlasViewState::default(),
        SessionDiscoveryScope::AllWorkingDirectories,
        SourceCapabilities::CURRENT_DAEMON,
    )
}

fn session_id() -> SessionId {
    "00000000-0000-4000-8000-000000000001"
        .parse()
        .expect("session id")
}

fn snapshot(items: Vec<TranscriptViewItem>) -> SessionViewSnapshot {
    let mut snapshot = SessionView::new().snapshot().clone();
    snapshot.transcript.items = items;
    snapshot
}

fn item(id: &str, sequence: u64, kind: TranscriptViewItemKind) -> TranscriptViewItem {
    TranscriptViewItem {
        id: TranscriptViewItemId::new(id),
        revision: 1,
        sequence: Some(sequence),
        timestamp_ms: None,
        output_location: None,
        streaming: false,
        kind,
    }
}

fn user(id: &str, sequence: u64, text: &str) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::UserMessage {
            message: ChatMessageView::plain(text),
        },
    )
}

fn assistant(id: &str, sequence: u64, text: &str) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::AssistantMessage {
            message: ChatMessageView::markdown(text),
        },
    )
}

fn tool(id: &str, sequence: u64, command: &str) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::ToolInvocation {
            tool: Box::new(ToolInvocationView {
                tool_call_id: id.to_owned(),
                producer_plugin_id: None,
                tool_name: Some("shell".to_owned()),
                arguments_json: Some(json!({ "command": command }).to_string()),
                working_directory: None,
                request_draft: None,
                status: ToolInvocationViewStatus::Finished,
                result_text: Some(format!("ran {command}\nline two")),
                is_error: Some(false),
                result: None,
                presentation: None,
                timing: ToolTimingView::default(),
            }),
        },
    )
}

fn atlas_with(snapshot: SessionViewSnapshot) -> (Atlas<RecordingHost>, PanelId) {
    let mut atlas = Atlas::new(
        RecordingHost::default(),
        AtlasKeymap::default(),
        world(),
        now(),
    );
    let panel = atlas.open(session_id(), Some(summary(session_id(), None, 1)));
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(snapshot)),
    });
    (atlas, panel)
}

/// An atlas whose pending request has been on the screen long enough to decide it at [`now`].
fn asked_with(snapshot: SessionViewSnapshot) -> (Atlas<RecordingHost>, PanelId) {
    let (mut atlas, panel) = atlas_with(snapshot);
    let _ = paint(&mut atlas, 60, 20);
    let _ = atlas.frame_committed(now().checked_sub(DOCK_GUARD).expect("uptime"));
    (atlas, panel)
}

struct Painted {
    rows: Vec<String>,
    hits: Vec<HitRegion>,
    snapshot: String,
    buffer: Buffer,
}

fn paint(atlas: &mut Atlas<RecordingHost>, width: u16, height: u16) -> Painted {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    {
        let mut cx = PaintCx::new(&mut frame);
        atlas.render(&mut cx, area);
    }
    let hits = frame.hits().regions().to_vec();
    let snapshot = frame_snapshot(&frame);
    drop(frame);
    let rows = (0..height)
        .map(|y| buffer.row_symbols(y).unwrap_or_default())
        .collect();
    Painted {
        rows,
        hits,
        snapshot,
        buffer,
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

fn ctrl(character: char) -> Event {
    Event::Key(KeyStroke::with_modifiers(
        KeyCode::Char(character),
        Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    ))
}

fn type_text(atlas: &mut Atlas<RecordingHost>, text: &str) {
    for character in text.chars() {
        let _ = atlas.handle_event(&key(KeyCode::Char(character)), now());
    }
}

fn click(atlas: &mut Atlas<RecordingHost>, point: Point) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = atlas.handle_event(&Event::Mouse(MouseEvent::new(kind, point)), now());
    }
}

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/frame_snapshots")
        .join(format!("{name}.snap"))
}

fn conversation() -> SessionViewSnapshot {
    snapshot(vec![
        user("u1", 1, "Show me a greeting in Rust"),
        assistant(
            "a1",
            2,
            "Here is **one**:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```",
        ),
        tool("t1", 3, "cargo run"),
    ])
}

#[test]
fn a_conversation_is_drawn_at_one_to_one_cells() {
    let (mut atlas, _) = atlas_with(conversation());
    let painted = paint(&mut atlas, 60, 20);
    let text = painted.rows.join("\n");
    assert!(text.contains("› Show me a greeting in Rust"), "{text}");
    assert!(text.contains("● Here is one:"), "{text}");
    assert!(text.contains("println!(\"hi\");"), "{text}");
    assert!(text.contains("⏺ shell cargo run  done"), "{text}");
    assert!(
        painted
            .rows
            .last()
            .is_some_and(|row| row.starts_with("› Message")),
        "the composer is the last row: {text}"
    );
    check_snapshot(&snapshot_path("conversation_60x20"), &painted.snapshot);
}

#[test]
fn markdown_styles_reach_the_cells() {
    let (mut atlas, _) = atlas_with(conversation());
    let painted = paint(&mut atlas, 60, 20);
    let (y, row) = painted
        .rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.contains("Here is one"))
        .expect("assistant row");
    let x = row
        .split("one")
        .next()
        .map(|prefix| prefix.chars().count())
        .expect("prefix");
    let cell = painted
        .buffer
        .get(Point::new(
            u16::try_from(x).expect("x"),
            u16::try_from(y).expect("y"),
        ))
        .expect("cell");
    assert!(cell.style.modifiers.contains(Modifier::BOLD));
}

#[test]
fn tiny_and_zero_viewports_degrade_without_escaping_the_viewport() {
    let mut pending = conversation();
    pending.permissions.push(web_permission());
    for shown in [conversation(), pending] {
        let (mut atlas, panel) = atlas_with(shown);
        atlas.panel_mut(panel).expect("panel").notice = Some("a notice 漢字".to_owned());
        for (width, height) in [
            (0, 0),
            (1, 1),
            (2, 3),
            (3, 1),
            (5, 4),
            (0, 10),
            (10, 0),
            (9, 9),
        ] {
            let painted = paint(&mut atlas, width, height);
            let viewport = Rect::new(0, 0, width, height);
            for hit in &painted.hits {
                assert!(
                    hit.area.is_empty() || viewport.intersection(hit.area) == hit.area,
                    "{width}x{height}: {hit:?} escapes the viewport"
                );
            }
        }
    }
}

#[test]
fn wide_and_combining_text_wraps_inside_the_panel() {
    let text = "漢字のテスト 👩‍👩‍👧 e\u{301}clair 漢字漢字漢字漢字漢字";
    let (mut atlas, _) = atlas_with(snapshot(vec![user("u1", 1, text)]));
    for width in [6, 9, 13, 40] {
        let painted = paint(&mut atlas, width, 16);
        let joined: String = painted.rows.concat();
        assert!(joined.contains("漢字"), "{width}: {joined}");
        assert!(joined.contains("👩‍👩‍👧"), "{width}: {joined}");
        assert!(joined.contains("e\u{301}"), "{width}: {joined}");
    }
}

#[test]
fn a_resize_keeps_the_panel_filling_the_viewport() {
    let mut items: Vec<_> = (0..30)
        .map(|index| {
            user(
                &format!("u{index}"),
                index + 1,
                &format!("message number {index}"),
            )
        })
        .collect();
    items.push(assistant("last", 100, "the latest answer"));
    let (mut atlas, panel) = atlas_with(snapshot(items));
    for (width, height) in [(80, 24), (40, 12), (100, 40), (20, 8)] {
        let painted = paint(&mut atlas, width, height);
        let rect = atlas.plane().visible_world();
        assert!((rect.width() - f64::from(width)).abs() < 1e-9);
        assert!((rect.height() - f64::from(height)).abs() < 1e-9);
        let text = painted.rows.join("\n");
        assert!(
            text.contains("the latest answer"),
            "{width}x{height} follows the tail: {text}"
        );
        assert!(atlas.panel(panel).expect("panel").transcript.following());
    }
}

#[test]
fn tool_toggles_hit_exactly_where_they_are_painted() {
    let items: Vec<_> = (0..12)
        .map(|index| tool(&format!("t{index}"), index + 1, &format!("echo {index}")))
        .collect();
    let (mut atlas, panel) = atlas_with(snapshot(items));
    let painted = paint(&mut atlas, 50, 12);
    let toggles: Vec<&HitRegion> = painted
        .hits
        .iter()
        .filter(|hit| hit.id.as_str().starts_with("atlas.toggle."))
        .collect();
    assert_ne!(toggles.len(), 0);
    for hit in &toggles {
        let key = hit.id.as_str().trim_start_matches("atlas.toggle.");
        // The region covers the painted header row of exactly that tool.
        let row = &painted.rows[usize::from(hit.area.y)];
        let index = key.trim_start_matches('t');
        assert!(row.contains(&format!("echo {index}")), "{key}: {row}");
        // Clipped regions stay inside the transcript, above the rule, status and composer.
        assert!(hit.area.bottom() <= 12 - 3, "{hit:?}");
    }
    let target = toggles.last().expect("a toggle");
    let key = target
        .id
        .as_str()
        .trim_start_matches("atlas.toggle.")
        .to_owned();
    click(&mut atlas, Point::new(target.area.x + 1, target.area.y));
    assert!(
        atlas
            .panel(panel)
            .expect("panel")
            .transcript
            .toggled
            .contains(&key)
    );
    let expanded = paint(&mut atlas, 50, 12).rows.join("\n");
    assert!(expanded.contains("line two"), "{expanded}");
    // A click on the composer row toggles nothing.
    click(&mut atlas, Point::new(5, 11));
    assert_eq!(
        atlas.panel(panel).expect("panel").transcript.toggled.len(),
        1
    );
}

#[test]
fn enter_sends_and_steers_a_running_turn() {
    let (mut atlas, panel) = atlas_with(conversation());
    let _ = paint(&mut atlas, 60, 20);
    type_text(&mut atlas, "hello");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    let mut running = conversation();
    running.runtime.active_turn_id = Some("turn-1".to_owned());
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(running)),
    });
    type_text(&mut atlas, "faster");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    let placements: Vec<_> = atlas
        .host()
        .dispatched
        .borrow()
        .iter()
        .map(|dispatch| {
            // A send first captures a managed target, with the ordinary submission ready.
            assert!(matches!(
                dispatch.native.as_deref(),
                Some(SessionViewAction::SubmitMessage { .. })
            ));
            match &dispatch.action {
                SessionViewAction::PrepareComposerSubmission {
                    text, placement, ..
                } => (text.clone(), *placement),
                other => panic!("unexpected {other:?}"),
            }
        })
        .collect();
    assert_eq!(
        placements,
        [
            ("hello".to_owned(), PromptPlacementView::FollowUp),
            ("faster".to_owned(), PromptPlacementView::Steering),
        ]
    );
    assert_eq!(atlas.panel(panel).expect("panel").composer_text(), "");
}

#[test]
fn ctrl_j_adds_a_line_instead_of_sending() {
    let (mut atlas, panel) = atlas_with(conversation());
    type_text(&mut atlas, "one");
    let _ = atlas.handle_event(&ctrl('j'), now());
    type_text(&mut atlas, "two");
    assert_eq!(
        atlas.panel(panel).expect("panel").composer_text(),
        "one\ntwo"
    );
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
}

#[test]
fn ctrl_c_clears_then_cancels_and_ctrl_d_quits() {
    let mut running = conversation();
    running.runtime.active_turn_id = Some("turn-1".to_owned());
    let (mut atlas, panel) = atlas_with(running);
    type_text(&mut atlas, "draft");
    let _ = atlas.handle_event(&ctrl('c'), now());
    assert_eq!(atlas.panel(panel).expect("panel").composer_text(), "");
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    let _ = atlas.handle_event(&ctrl('c'), now());
    assert!(matches!(
        atlas.host().dispatched.borrow()[0].action,
        SessionViewAction::CancelTurn { .. }
    ));
    assert!(atlas.handle_event(&ctrl('d'), now()).quit);
}

#[test]
fn a_failed_send_restores_the_draft() {
    let (mut atlas, panel) = atlas_with(conversation());
    type_text(&mut atlas, "retry me");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    let _ = atlas.handle_message(AppMessage::Settled {
        panel,
        label: "send",
        request: None,
        error: Some("daemon unavailable".to_owned()),
    });
    let state = atlas.panel(panel).expect("panel");
    assert_eq!(state.composer_text(), "retry me");
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("daemon unavailable"))
    );
}

fn permission() -> PermissionView {
    PermissionView {
        permission_id: "p1".to_owned(),
        session_id: Some(session_id()),
        tool_call_id: "t9".to_owned(),
        tool_name: "shell".to_owned(),
        producer_plugin_id: None,
        arguments_json: json!({ "command": "rm -rf build" }).to_string(),
        batch: None,
        agent_id: "build".to_owned(),
        title: Some("Permission requested".to_owned()),
        policy_source: None,
        detail: None,
        resolved: false,
        approved: None,
        can_remember: false,
        resources: Vec::new(),
        remember_options: Vec::new(),
        owner: None,
        settlement: None,
    }
}

#[test]
fn a_pending_permission_takes_the_keyboard_and_is_approved_with_y() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = asked_with(pending);
    assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Dock);
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(text.contains("Allow shell? rm -rf build"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('y')), now());
    match &atlas.host().dispatched.borrow()[0].action {
        SessionViewAction::ResolvePermission {
            permission_id,
            approved,
            ..
        } => assert_eq!((permission_id.as_str(), *approved), ("p1", true)),
        other => panic!("unexpected {other:?}"),
    }
    // A key the dock does not bind goes to the composer.
    let _ = atlas.handle_event(&key(KeyCode::Char('x')), now());
    assert_eq!(atlas.panel(panel).expect("panel").composer_text(), "x");
}

/// A permission request offering to remember a URL or a host, one of a batch of two.
fn web_permission() -> PermissionView {
    let option = |scope| PermissionRememberOption {
        scope,
        rules: Vec::new(),
    };
    PermissionView {
        remember_options: vec![
            option(PermissionRememberScope::ExactUrls),
            option(PermissionRememberScope::Hosts),
        ],
        batch: Some(PermissionBatchView {
            batch_id: "b1".to_owned(),
            call_index: 0,
            call_count: 2,
        }),
        ..permission()
    }
}

/// What the last dispatched permission decision asks: approved, remember, scope; or the batch.
fn last_decision(atlas: &Atlas<RecordingHost>) -> String {
    match &atlas
        .host()
        .dispatched
        .borrow()
        .last()
        .expect("a decision")
        .action
    {
        SessionViewAction::ResolvePermission {
            approved,
            remember,
            remember_scope,
            ..
        } => format!("{approved} {remember} {remember_scope:?}"),
        SessionViewAction::ResolvePermissionBatch { batch_id, approved } => {
            format!("{batch_id} {approved}")
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn every_offered_permission_decision_has_a_key_and_a_button() {
    let mut pending = conversation();
    pending.permissions.push(web_permission());
    for (stroke, label, asks, confirm) in [
        ('y', "approve once", "true false None", None),
        (
            'a',
            "always allow this URL",
            "true false Some(ExactUrls)",
            None,
        ),
        (
            '3',
            "always allow this host",
            "true false Some(Hosts)",
            None,
        ),
        ('n', "deny once", "false false None", None),
        ('5', "approve batch", "b1 true", None),
        ('6', "deny batch", "b1 false", Some("confirm deny batch")),
    ] {
        let (mut atlas, _) = asked_with(pending.clone());
        let _ = atlas.handle_event(&key(KeyCode::Char(stroke)), now());
        if confirm.is_some() {
            let _ = atlas.handle_event(&key(KeyCode::Enter), now());
        }
        assert_eq!(last_decision(&atlas), asks, "{label}");
        // The buttons wrap: each is painted, and pressed where it is painted, at any width.
        for width in [60, 30] {
            let (mut atlas, _) = asked_with(pending.clone());
            let rows = paint(&mut atlas, width, 20).rows;
            press(&mut atlas, find_cell(&rows, &format!("{stroke} {label}")));
            if let Some(confirm) = confirm {
                let rows = paint(&mut atlas, width, 20).rows;
                press(&mut atlas, find_cell(&rows, confirm));
            }
            assert_eq!(last_decision(&atlas), asks, "{label} at {width}");
        }
    }
    // Nothing to remember: no such decision is shown, and its key asks nothing.
    let mut plain = conversation();
    plain.permissions.push(permission());
    let (mut atlas, _) = asked_with(plain);
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(!text.contains("always"), "{text}");
    for stroke in ['a', '3'] {
        let _ = atlas.handle_event(&key(KeyCode::Char(stroke)), now());
    }
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
}

#[test]
fn a_press_decides_only_the_request_it_was_drawn_for() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = asked_with(pending);
    let state = atlas.panel_mut(panel).expect("panel");
    for (id, asked) in [("p0", 0), ("p1", 1)] {
        state
            .dock_pressed
            .get_mut()
            .push(format!("{PERMISSION_PRESS}0.{id}"));
        assert_eq!(state.drain_dock(10, now()).effects.len(), asked, "{id}");
    }
}

#[test]
fn a_refused_decision_says_why_and_can_be_repeated() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = asked_with(pending);
    let _ = atlas.handle_event(&key(KeyCode::Char('y')), now());
    let _ = atlas.handle_message(AppMessage::Settled {
        panel,
        label: "approve",
        request: Some("p1".to_owned()),
        error: Some("the server refused it".to_owned()),
    });
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(
        text.contains("approve failed: the server refused it"),
        "{text}"
    );
    let _ = atlas.handle_event(&key(KeyCode::Char('y')), now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 2);
}

/// Milliseconds after [`now`].
fn after(millis: u64) -> Instant {
    now() + std::time::Duration::from_millis(millis)
}

fn press_key(atlas: &mut Atlas<RecordingHost>, character: char, at: Instant) {
    let _ = atlas.handle_event(&key(KeyCode::Char(character)), at);
}

#[test]
fn a_digit_with_a_modifier_decides_nothing() {
    let mut pending = conversation();
    pending.permissions.push(web_permission());
    let modifiers = [
        Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
        Modifiers {
            alt: true,
            ..Modifiers::NONE
        },
    ];
    for modifiers in modifiers {
        let (mut atlas, _) = asked_with(pending.clone());
        for digit in ['2', '3', '5'] {
            let stroke = KeyStroke::with_modifiers(KeyCode::Char(digit), modifiers);
            let _ = atlas.handle_event(&Event::Key(stroke), now());
        }
        assert_eq!(atlas.host().dispatched.borrow().len(), 0, "{modifiers:?}");
    }
}

#[test]
fn keys_decide_a_new_request_only_after_it_was_on_the_screen_for_a_while() {
    let request = |id: &str| {
        let mut pending = conversation();
        pending.permissions.push(PermissionView {
            permission_id: id.to_owned(),
            ..web_permission()
        });
        pending
    };
    let guard = u64::try_from(DOCK_GUARD.as_millis()).expect("guard");
    let (mut atlas, panel) = asked_with(request("a"));
    press_key(&mut atlas, 'y', now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 1);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(request("b"))),
    });
    // Not painted yet, however long that takes.
    for character in ['y', 'a', 'n', '2'] {
        press_key(&mut atlas, character, after(10 * guard));
    }
    let rows = paint(&mut atlas, 60, 20).rows;
    // Painted, but only just: neither the keys nor a click reach it.
    let shown = 20 * guard;
    let _ = atlas.frame_committed(after(shown));
    for character in ['y', 'a', 'n', '2'] {
        press_key(&mut atlas, character, after(shown + guard - 1));
    }
    let at = find_cell(&rows, "a always allow");
    let down = MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(at.0, at.1),
    );
    let _ = atlas.handle_event(&Event::Mouse(down), after(shown + guard - 1));
    // The ignored input started the time over.
    press_key(&mut atlas, 'y', after(shown + guard + 1));
    assert_eq!(atlas.host().dispatched.borrow().len(), 1);
    press_key(&mut atlas, '3', after(shown + 3 * guard));
    assert_eq!(last_decision(&atlas), "true false Some(Hosts)");
}

#[test]
fn a_message_typed_as_a_request_arrives_decides_nothing() {
    let mut pending = conversation();
    pending.permissions.push(web_permission());
    let (mut atlas, panel) = atlas_with(pending);
    let _ = paint(&mut atlas, 60, 20);
    let _ = atlas.frame_committed(now());
    for (index, character) in (1..).zip("2 nays, any 3".chars()) {
        press_key(&mut atlas, character, after(index * 150));
    }
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    let text = atlas.panel(panel).expect("panel").composer_text();
    assert!(text.ends_with("s, any 3"), "{text}");
}

#[test]
fn a_denial_that_is_remembered_or_takes_the_batch_asks_first() {
    let mut pending = conversation();
    pending.permissions.push(PermissionView {
        can_remember: true,
        remember_options: Vec::new(),
        ..web_permission()
    });
    for (digit, prompt, asks) in [
        ('4', "remember policy?", "false true None"),
        ('6', "1 remaining request in batch", "b1 false"),
    ] {
        let (mut atlas, panel) = asked_with(pending.clone());
        press_key(&mut atlas, digit, now());
        // Nothing but Enter or a cancellation counts now.
        for character in ['y', 'a', 'n', '1', digit] {
            press_key(&mut atlas, character, now());
        }
        assert_eq!(atlas.host().dispatched.borrow().len(), 0);
        let text = paint(&mut atlas, 100, 20).rows.join("\n");
        assert!(text.contains(prompt), "{text}");
        let _ = atlas.handle_event(&key(KeyCode::Escape), now());
        assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Dock);
        let _ = atlas.handle_event(&key(KeyCode::Enter), now());
        assert_eq!(atlas.host().dispatched.borrow().len(), 0, "cancelled");
        press_key(&mut atlas, digit, now());
        let _ = atlas.handle_event(&key(KeyCode::Enter), now());
        assert_eq!(last_decision(&atlas), asks);
    }
}

#[test]
fn a_decision_on_its_way_is_not_sent_again() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = asked_with(pending.clone());
    let sent = |atlas: &Atlas<RecordingHost>| atlas.host().dispatched.borrow().len();
    let settled = |request: &str, error: Option<&str>| AppMessage::Settled {
        panel,
        label: "approve",
        request: Some(request.to_owned()),
        error: error.map(str::to_owned),
    };
    press_key(&mut atlas, 'y', now());
    press_key(&mut atlas, 'y', now());
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(text.contains("sending…"), "{text}");
    // Another snapshot with the request, a late failure of an earlier one, and the success of
    // this one do not open it again.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(pending)),
    });
    for message in [settled("p0", Some("gone")), settled("p1", None)] {
        let _ = atlas.handle_message(message);
        press_key(&mut atlas, 'n', now());
    }
    assert_eq!(sent(&atlas), 1);
    let _ = atlas.handle_message(settled("p1", Some("refused")));
    press_key(&mut atlas, 'y', now());
    assert_eq!(sent(&atlas), 2);
}

/// A prompt of required `(question, choices, custom)`.
fn asking(questions: &[(&str, &[&str], bool)]) -> SessionViewSnapshot {
    let questions: Vec<_> = questions
        .iter()
        .map(|(question, choices, custom)| {
            let options: Vec<_> = choices
                .iter()
                .map(|label| json!({ "label": label }))
                .collect();
            json!({"question": question, "options": options, "custom": custom, "required": true})
        })
        .collect();
    let mut pending = conversation();
    pending
        .interactions
        .push(question_prompt(json!({ "questions": questions })));
    pending
}

/// The answers of the only response sent.
fn sent_answers(atlas: &Atlas<RecordingHost>) -> serde_json::Value {
    let dispatched = atlas.host().dispatched.borrow();
    assert_eq!(dispatched.len(), 1);
    match &dispatched[0].action {
        SessionViewAction::ResolveExchange {
            resolution: ToolExchangeResolution::Responded { payload },
            ..
        } => payload["questions"].clone(),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_typed_answer_is_sent_once_every_question_has_one() {
    let (mut atlas, panel) = asked_with(asking(&[
        ("Name?", &[], true),
        ("Color?", &["Red", "Blue"], true),
        ("Size?", &["Small"], true),
    ]));
    // Enter on a question without choices starts typing.
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    type_text(&mut atlas, "atlas");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    let state = atlas.panel(panel).expect("panel");
    assert_eq!(
        (state.focus, state.composer_text().as_str()),
        (Focus::Dock, "")
    );
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(text.contains("(2/3) Color?"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('2')), now());
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    let _ = atlas.handle_event(&key(KeyCode::Char('c')), now());
    type_text(&mut atlas, "tiny");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    assert_eq!(
        sent_answers(&atlas),
        json!([
            {"question_index": 0, "selected": [], "custom": "atlas"},
            {"question_index": 1, "selected": ["Blue"], "custom": null},
            {"question_index": 2, "selected": [], "custom": "tiny"},
        ])
    );
    // Refused: the answers are still there, and Enter sends them again.
    let _ = atlas.handle_message(AppMessage::Settled {
        panel,
        label: "answer",
        request: Some("q1".to_owned()),
        error: Some("unavailable".to_owned()),
    });
    let _ = atlas.handle_event(&key(KeyCode::Tab), now());
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 2);
}

/// [`asking`], with every question optional, long enough on the screen to answer.
fn asked_optional(questions: &[(&str, &[&str], bool)], multiple: bool) -> Atlas<RecordingHost> {
    let mut pending = asking(questions);
    let payload = pending.interactions[0].snapshot.as_mut().expect("payload");
    for question in payload["questions"].as_array_mut().expect("questions") {
        question["required"] = json!(false);
        if multiple {
            question["selection_mode"] = json!("multiple");
        }
    }
    asked_with(pending).0
}

#[test]
fn enter_takes_the_highlighted_choice_of_an_optional_question() {
    let (enter, down, space) = (KeyCode::Enter, KeyCode::Down, KeyCode::Space);
    let digit = KeyCode::Char;
    for (multiple, keys, selected) in [
        (false, vec![enter], vec!["Red"]),
        (false, vec![down, enter], vec!["Blue"]),
        // Moved on from the one selected before.
        (false, vec![digit('1'), down, enter], vec!["Blue"]),
        (true, vec![enter], vec!["Red"]),
        (true, vec![space, down, enter], vec!["Red", "Blue"]),
        // Enter does not bring back what was just unselected, nor unselect anything.
        (
            true,
            vec![digit('1'), digit('2'), digit('2'), enter],
            vec!["Red"],
        ),
        (true, vec![space, down, KeyCode::Up, enter], vec!["Red"]),
        (true, vec![space, space, enter], vec!["Red"]),
    ] {
        let mut atlas = asked_optional(&[("Color?", &["Red", "Blue"], true)], multiple);
        for code in &keys {
            let _ = atlas.handle_event(&key(*code), now());
        }
        assert_eq!(
            sent_answers(&atlas),
            json!([{"question_index": 0, "selected": selected, "custom": null}]),
            "{multiple} {keys:?}"
        );
    }
}

#[test]
fn only_the_skip_control_leaves_an_optional_question_blank() {
    let questions: &[(&str, &[&str], bool)] =
        &[("Color?", &["Red", "Blue"], true), ("Notes?", &[], true)];
    // Enter on a question without choices starts typing, and sends no empty text.
    let mut atlas = asked_optional(questions, false);
    for _ in 0..4 {
        let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    }
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    type_text(&mut atlas, "none");
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    assert_eq!(
        sent_answers(&atlas),
        json!([
            {"question_index": 0, "selected": ["Red"], "custom": null},
            {"question_index": 1, "selected": [], "custom": "none"},
        ])
    );
    // By its key, also after a choice was selected; then by its button.
    let mut atlas = asked_optional(questions, false);
    let text = paint(&mut atlas, 80, 20).rows.join("\n");
    assert!(text.contains("Color? (optional)"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('2')), now());
    let _ = atlas.handle_event(&key(KeyCode::Char('s')), now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    let rows = paint(&mut atlas, 80, 20).rows;
    assert!(rows.join("\n").contains("(2/2) Notes?"), "{rows:?}");
    press(&mut atlas, find_cell(&rows, "s skip"));
    assert_eq!(sent_answers(&atlas), json!([]));
}

#[test]
fn a_required_question_cannot_be_skipped() {
    let (mut atlas, panel) = asked_with(asking(&[("Color?", &["Red"], true)]));
    let text = paint(&mut atlas, 80, 20).rows.join("\n");
    assert!(!text.contains("skip"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('s')), now());
    assert_eq!(atlas.host().dispatched.borrow().len(), 0);
    let notice = &atlas.panel(panel).expect("panel").notice;
    assert!(notice.is_some(), "the user sees why");
}

#[test]
fn a_question_that_takes_only_choices_takes_no_typed_answer() {
    let (mut atlas, panel) = asked_with(asking(&[("Color?", &["Red", "Blue"], false)]));
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(!text.contains("type an answer"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('c')), now());
    let state = atlas.panel(panel).expect("panel");
    assert!(!state.typing_answer);
    assert_eq!(state.focus, Focus::Dock);
    assert!(state.notice.is_some(), "the user sees why");
    let _ = atlas.handle_event(&key(KeyCode::Char('1')), now());
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    assert_eq!(sent_answers(&atlas)[0]["selected"], json!(["Red"]));
}

fn question_prompt(payload: serde_json::Value) -> InteractionViewSummary {
    InteractionViewSummary {
        interaction_id: "q1".to_owned(),
        producer_id: Some("bcode.question".to_owned()),
        exchange_schema: Some(crate::interaction::QUESTION_SCHEMA.to_owned()),
        exchange_schema_version: Some(1),
        kind: "bcode.question".to_owned(),
        tool_call_id: Some("t10".to_owned()),
        title: Some("Question".to_owned()),
        required: true,
        snapshot: Some(payload),
        state: InteractionViewState::Pending,
        status_detail: None,
        resolved: false,
        resolution: None,
    }
}

#[test]
fn a_question_is_answered_from_the_dock() {
    let mut pending = conversation();
    pending.interactions.push(question_prompt(json!({
        "questions": [{
            "header": null,
            "question": "Deploy where?",
            "options": [
                {"label": "Staging", "value": "staging"},
                {"label": "Production", "value": "prod"}
            ],
            "control": "radio",
            "selection_mode": "single",
            "custom": true,
            "custom_mode": "exclusive",
            "required": true
        }],
        "submit_on_choice": false
    })));
    let (mut atlas, _) = asked_with(pending);
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(text.contains("Deploy where?"), "{text}");
    assert!(text.contains("2. Production"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::Char('2')), now());
    let _ = atlas.handle_event(&key(KeyCode::Enter), now());
    let dispatched = atlas.host().dispatched.borrow();
    let dispatch = &dispatched[0];
    assert!(
        dispatch.adapter.is_some(),
        "the resolution declares an adapter"
    );
    match &dispatch.action {
        SessionViewAction::ResolveExchange {
            interaction_id,
            resolution: ToolExchangeResolution::Responded { payload },
        } => {
            assert_eq!(interaction_id, "q1");
            assert_eq!(payload["questions"][0]["selected"], json!(["prod"]));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_native_agents_question_is_answered_with_its_choice_or_cancelled() {
    let mut pending = conversation();
    pending.interactions.push(InteractionViewSummary {
        interaction_id: "native-1".to_owned(),
        producer_id: Some("native agent".to_owned()),
        exchange_schema: Some(crate::interaction::NATIVE_SCHEMA.to_owned()),
        exchange_schema_version: Some(1),
        kind: crate::interaction::NATIVE_SCHEMA.to_owned(),
        tool_call_id: Some("request".to_owned()),
        title: None,
        required: true,
        snapshot: Some(json!({
            "question": "Deploy where?",
            "choices": [
                {"id": "a", "label": "Staging", "description": null},
                {"id": "b", "label": "Production", "description": null}
            ]
        })),
        state: InteractionViewState::Pending,
        status_detail: None,
        resolved: false,
        resolution: None,
    });
    let answered = |keys: &[KeyCode]| {
        let (mut atlas, _) = asked_with(pending.clone());
        let text = paint(&mut atlas, 60, 20).rows.join("\n");
        assert!(
            text.contains("Deploy where?") && text.contains("2. Production"),
            "{text}"
        );
        for code in keys {
            let _ = atlas.handle_event(&key(*code), now());
        }
        let dispatched = atlas.host().dispatched.borrow();
        let SessionViewAction::ResolveExchange { resolution, .. } = &dispatched[0].action else {
            panic!("unexpected {:?}", dispatched[0].action);
        };
        resolution.clone()
    };
    assert_eq!(
        answered(&[KeyCode::Char('2'), KeyCode::Enter]),
        ToolExchangeResolution::Responded {
            payload: json!({"choice": "b"})
        }
    );
    assert_eq!(
        answered(&[KeyCode::Char('d')]),
        ToolExchangeResolution::Cancelled
    );
}

#[test]
fn nearing_the_top_of_loaded_history_asks_for_one_older_page() {
    let mut older = snapshot(vec![
        user("u1", 10, "first resident"),
        assistant("a1", 11, "reply"),
    ]);
    older.transcript.has_older_history = true;
    let (mut atlas, panel) = atlas_with(older);
    let _ = paint(&mut atlas, 60, 20);
    let _ = atlas.request_pages();
    let _ = atlas.request_pages();
    assert_eq!(*atlas.host().feeds.borrow(), [FeedCommand::LoadOlder]);
    assert!(atlas.panel(panel).expect("panel").paging);
    // A page that brought items, settled while the reader is still near the top: the next
    // page is asked for.
    let mut grown = snapshot(vec![
        user("u0", 5, "older"),
        user("u1", 10, "first resident"),
        assistant("a1", 11, "reply"),
    ]);
    grown.transcript.has_older_history = true;
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(grown)),
    });
    let _ = paint(&mut atlas, 60, 20);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::PageSettled { error: None },
    });
    assert_eq!(atlas.host().feeds.borrow().len(), 2);
    // A page that brought nothing is not asked for again at once.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::PageSettled { error: None },
    });
    let _ = atlas.request_pages();
    assert_eq!(atlas.host().feeds.borrow().len(), 2);
    let _ = atlas.handle_event(&key(KeyCode::PageUp), now());
    assert_eq!(atlas.host().feeds.borrow().len(), 3);
    // A failed page is not retried until the reader scrolls up again.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::PageSettled {
            error: Some("unavailable".to_owned()),
        },
    });
    let _ = atlas.request_pages();
    assert_eq!(atlas.host().feeds.borrow().len(), 3);
    assert!(!atlas.panel(panel).expect("panel").paging);
    let text = paint(&mut atlas, 60, 20).rows.join("\n");
    assert!(text.contains("older history: unavailable"), "{text}");
    let _ = atlas.handle_event(&key(KeyCode::PageUp), now());
    assert_eq!(atlas.host().feeds.borrow().len(), 4);
    assert_eq!(atlas.panel(panel).expect("panel").notice, None);
    // The feed ended before it answered: the request does not stay open.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Failed {
            message: "gone".to_owned(),
        },
    });
    assert!(!atlas.panel(panel).expect("panel").paging);
}

#[test]
fn the_panel_is_live_content_of_the_plane() {
    let (mut atlas, panel) = atlas_with(conversation());
    let _ = paint(&mut atlas, 60, 20);
    let painted = atlas.painted().expect("painted");
    assert_eq!(painted.live.len(), 1);
    let live = &painted.live[0];
    assert_eq!(live.id.0, panel.0);
    assert_eq!(live.clip, Rect::new(0, 0, 60, 20));
    assert_eq!((live.x, live.y), (0, 0));
}

/// The cell where `needle` starts in `rows`.
fn find_cell(rows: &[String], needle: &str) -> (u16, u16) {
    rows.iter()
        .enumerate()
        .find_map(|(y, row)| {
            row.find(needle).map(|byte| {
                let x = row[..byte].chars().count();
                (
                    u16::try_from(x).expect("column"),
                    u16::try_from(y).expect("row"),
                )
            })
        })
        .unwrap_or_else(|| panic!("{needle:?} in {rows:#?}"))
}

fn press(atlas: &mut Atlas<RecordingHost>, (x, y): (u16, u16)) {
    click(atlas, Point::new(x, y));
}

#[test]
fn the_dock_takes_clicks_on_its_buttons_choices_and_the_composer() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = asked_with(pending);
    let rows = paint(&mut atlas, 60, 20).rows;
    // A click on the composer takes the keyboard from the dock; one on the dock gives it back.
    press(&mut atlas, find_cell(&rows, "Message"));
    assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Composer);
    let rows = paint(&mut atlas, 60, 20).rows;
    press(&mut atlas, find_cell(&rows, "Allow shell?"));
    assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Dock);
    let rows = paint(&mut atlas, 60, 20).rows;
    // The approve button is where it is painted.
    press(&mut atlas, find_cell(&rows, "approve"));
    match &atlas.host().dispatched.borrow()[0].action {
        SessionViewAction::ResolvePermission {
            permission_id,
            approved,
            ..
        } => assert_eq!((permission_id.as_str(), *approved), ("p1", true)),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_drag_over_transcript_text_selects_and_copies_it() {
    let (mut atlas, _) = atlas_with(conversation());
    let rows = paint(&mut atlas, 60, 20).rows;
    let (x, y) = find_cell(&rows, "Here is one:");
    let at = |x: u16, kind| Event::Mouse(MouseEvent::new(kind, Point::new(x, y)));
    let _ = atlas.handle_event(&at(x, MouseEventKind::Down(MouseButton::Left)), now());
    let _ = atlas.handle_event(&at(x + 6, MouseEventKind::Drag(MouseButton::Left)), now());
    let selected = paint(&mut atlas, 60, 20);
    let _ = atlas.handle_event(&at(x + 6, MouseEventKind::Up(MouseButton::Left)), now());
    let copied = atlas.host().copied.borrow().clone();
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!("Here is one:".starts_with(copied[0].as_str()), "{copied:?}");
    assert!(copied[0].len() >= 6, "{copied:?}");
    // The highlight is painted over exactly the selected cells.
    let cell = selected.buffer.get(Point::new(x, y)).expect("cell");
    assert!(cell.style.modifiers.contains(Modifier::REVERSED));
    let after = selected
        .buffer
        .get(Point::new(x + 12, y))
        .expect("cell after");
    assert!(!after.style.modifiers.contains(Modifier::REVERSED));
}

#[test]
fn leaving_the_dock_sticks_while_the_same_request_streams_on() {
    let mut pending = conversation();
    pending.permissions.push(permission());
    let (mut atlas, panel) = atlas_with(pending.clone());
    assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Dock);
    let _ = atlas.handle_event(&key(KeyCode::Tab), now());
    assert_eq!(atlas.panel(panel).expect("panel").focus, Focus::Composer);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(Box::new(pending)),
    });
    assert_eq!(
        atlas.panel(panel).expect("panel").focus,
        Focus::Composer,
        "a later snapshot of the same request does not take the keyboard back"
    );
}
