//! Behaviour tests of the whole plane: nested frames, flights, snap and lock, resizes, Esc
//! chains, wheel routing, pins, typing at any zoom, prefetch and search.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bcode_atlas::graph::WorldUpdate;
use bcode_atlas_models::{ChildPlacementPolicy, DetailBand, FrameId as AtlasFrame, NodeId};
use bcode_session_models::SessionId;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::plane::FrameId;

use crate::app::{AppMessage, Atlas, FRAME};
use crate::feed::FeedUpdate;
use crate::keymap::AtlasKeymap;
use crate::tests::{RecordingHost, now, summary, world};

fn id(n: u128) -> SessionId {
    format!("00000000-0000-4000-8000-{n:012x}")
        .parse()
        .expect("session id")
}

const ROOT: u128 = 1;
const CHILD: u128 = 2;
const GRANDCHILD: u128 = 3;
const OTHER: u128 = 4;

/// A root session with a child and a grandchild, and one unrelated session; the root is open.
fn nested() -> Atlas<RecordingHost> {
    let mut atlas = Atlas::new(
        RecordingHost::default(),
        AtlasKeymap::default(),
        world(),
        now(),
    );
    let _ = atlas.open(id(ROOT), Some(summary(id(ROOT), None, 1)));
    for (session, parent, created) in [
        (CHILD, Some(ROOT), 2),
        (GRANDCHILD, Some(CHILD), 3),
        (OTHER, None, 4),
    ] {
        atlas.world_mut().apply(WorldUpdate::Known(Box::new(summary(
            id(session),
            parent.map(id),
            created,
        ))));
    }
    atlas
}

fn paint(atlas: &mut Atlas<RecordingHost>, area: Rect) -> Vec<String> {
    let mut buffer = Buffer::empty(area);
    {
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        atlas.render(&mut cx, area);
    }
    (0..area.height)
        .map(|y| buffer.row_symbols(y).unwrap_or_default())
        .collect()
}

/// Paint and step frames until nothing moves; returns the instant reached.
fn settle(atlas: &mut Atlas<RecordingHost>, area: Rect, mut at: Instant) -> Instant {
    for _ in 0..400 {
        let _ = paint(atlas, area);
        at += FRAME;
        let outcome = atlas.frame(at);
        if outcome.next_frame.is_none() && !atlas.animating() {
            break;
        }
    }
    let _ = paint(atlas, area);
    at
}

fn node(n: u128) -> NodeId {
    NodeId::Session(id(n))
}

fn frame_of(atlas: &Atlas<RecordingHost>, n: u128) -> FrameId {
    FrameId(atlas.world().ids.get(&node(n)).expect("numbered"))
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

fn alt(code: KeyCode) -> Event {
    Event::Key(KeyStroke::with_modifiers(
        code,
        Modifiers {
            alt: true,
            ..Modifiers::NONE
        },
    ))
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
    Event::Mouse(MouseEvent::new(kind, Point::new(x, y)))
}

/// Whether `node` fills `area` exactly.
fn fills(atlas: &Atlas<RecordingHost>, n: u128, area: Rect) -> bool {
    let Some((x, y, width, height)) = atlas.drawn_rect(&node(n)) else {
        return false;
    };
    let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
    close(x, 0.0)
        && close(y, 0.0)
        && close(width, f64::from(area.width))
        && close(height, f64::from(area.height))
}

const AREA: Rect = Rect::new(0, 0, 140, 45);

#[test]
fn the_opened_session_is_snapped_at_one_to_one() {
    let mut atlas = nested();
    let _ = settle(&mut atlas, AREA, now());
    assert_eq!(atlas.snapped(), Some(&node(ROOT)));
    assert!(atlas.plane().is_lock_engaged());
    assert!(fills(&atlas, ROOT, AREA));
    assert_eq!(atlas.stack().anchor(), frame_of(&atlas, ROOT));
}

#[test]
fn flights_reroot_through_nested_frames_and_esc_climbs_back_recursively() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    // Two levels down: the flight re-roots through the child into the grandchild.
    let _ = atlas.snap_to(&node(GRANDCHILD));
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(GRANDCHILD)));
    assert_eq!(atlas.stack().anchor(), frame_of(&atlas, GRANDCHILD));
    assert!(atlas.plane().is_lock_engaged());
    assert!(
        fills(&atlas, GRANDCHILD, AREA),
        "{:?}",
        atlas.drawn_rect(&node(GRANDCHILD))
    );
    assert!((atlas.plane().camera().zoom - 1.0).abs() < 1e-9);
    assert_eq!(atlas.selected(), Some(&node(GRANDCHILD)));
    // Esc: the parent, then its parent, each snapped.
    let _ = atlas.handle_event(&key(KeyCode::Escape), at);
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(CHILD)));
    assert!(fills(&atlas, CHILD, AREA));
    let _ = atlas.handle_event(&key(KeyCode::Escape), at);
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(ROOT)));
    assert!(fills(&atlas, ROOT, AREA));
    // At the top: the zone, then everything (both top-level sessions visible).
    let _ = atlas.handle_event(&key(KeyCode::Escape), at);
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), None);
    assert!(atlas.drawn_rect(&node(ROOT)).is_some());
    let _ = atlas.handle_event(&key(KeyCode::Escape), at);
    let _ = settle(&mut atlas, AREA, at);
    let (x, y, width, height) = atlas.drawn_rect(&node(OTHER)).expect("other drawn");
    assert!(x >= 0.0 && y >= 0.0 && x + width <= 140.0 && y + height <= 45.0);
    let root = atlas.drawn_rect(&node(ROOT)).expect("root drawn");
    assert!(root.2 < 140.0, "zoomed out: {root:?}");
}

#[test]
fn a_resize_mid_flight_and_while_snapped_lands_exactly() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.snap_to(&node(CHILD));
    for _ in 0..5 {
        let _ = paint(&mut atlas, AREA);
        at += FRAME;
        let _ = atlas.frame(at);
    }
    let smaller = Rect::new(0, 0, 90, 30);
    let _ = atlas.handle_event(&Event::Resize(bmux_tui::geometry::Size::new(90, 30)), at);
    at = settle(&mut atlas, smaller, at);
    assert!(
        fills(&atlas, CHILD, smaller),
        "{:?}",
        atlas.drawn_rect(&node(CHILD))
    );
    for (width, height) in [(200, 60), (41, 13), (140, 45)] {
        let area = Rect::new(0, 0, width, height);
        let _ = paint(&mut atlas, area);
        assert!(
            !atlas.plane().is_animating(),
            "a snapped resize does not animate"
        );
        assert!(fills(&atlas, CHILD, area), "{width}x{height}");
    }
    let _ = at;
}

#[test]
fn a_manual_zoom_releases_the_lock_and_the_panel_eases_back() {
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('-')), at);
    let _ = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), None);
    assert!(!atlas.plane().is_lock_engaged());
    let (_, _, width, _) = atlas.drawn_rect(&node(ROOT)).expect("root");
    let natural = atlas.world().natural(&node(ROOT)).width;
    let zoom = atlas.plane().camera().zoom;
    assert!(
        natural.mul_add(-zoom, width).abs() < 1e-6,
        "back to its natural extent"
    );
}

#[test]
fn magnetic_zoom_snaps_near_the_fill_zoom() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('-')), at);
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), None);
    let _ = atlas.handle_event(&alt(KeyCode::Char('=')), at);
    let _ = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(ROOT)), "zooming back in snaps");
    assert!(fills(&atlas, ROOT, AREA));
}

fn long_snapshot() -> Box<bcode_session_view_models::SessionViewSnapshot> {
    let mut snapshot = bcode_session_view::SessionView::new().snapshot().clone();
    snapshot.transcript.items = (0..60)
        .map(|index| bcode_session_view_models::TranscriptViewItem {
            id: bcode_session_view_models::TranscriptViewItemId::new(format!("u{index}")),
            revision: 1,
            sequence: Some(index + 1),
            timestamp_ms: None,
            output_location: None,
            streaming: false,
            kind: bcode_session_view_models::TranscriptViewItemKind::UserMessage {
                message: bcode_session_view_models::ChatMessageView::plain(format!(
                    "message {index}"
                )),
            },
        })
        .collect();
    Box::new(snapshot)
}

#[test]
fn the_wheel_scrolls_a_live_transcript_and_ctrl_wheel_zooms() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(long_snapshot()),
    });
    let at = settle(&mut atlas, AREA, now());
    assert_eq!(atlas.drawn_band(&node(ROOT)), Some(DetailBand::Live));
    assert!(atlas.panel(panel).expect("panel").transcript.following());
    let zoom = atlas.plane().camera().zoom;
    let _ = atlas.handle_event(&mouse(MouseEventKind::ScrollUp, 40, 10), at);
    assert!(
        !atlas.panel(panel).expect("panel").transcript.following(),
        "the wheel scrolled the transcript"
    );
    assert!(atlas.plane().is_lock_engaged(), "and did not zoom");
    assert!((atlas.plane().camera().zoom - zoom).abs() < 1e-12);
    let mut ctrl = MouseEvent::new(MouseEventKind::ScrollDown, Point::new(40, 10));
    ctrl.modifiers = MouseModifiers {
        ctrl: true,
        ..MouseModifiers::default()
    };
    let _ = atlas.handle_event(&Event::Mouse(ctrl), at);
    let _ = settle(&mut atlas, AREA, at);
    assert!(atlas.plane().camera().zoom < zoom, "ctrl+wheel zoomed out");
    assert_eq!(atlas.snapped(), None, "and released the lock");
}

#[test]
fn the_wheel_zooms_over_panels_without_a_transcript() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('0')), at);
    at = settle(&mut atlas, AREA, at);
    let zoom = atlas.plane().camera().zoom;
    let _ = atlas.handle_event(&mouse(MouseEventKind::ScrollDown, 70, 20), at);
    let _ = settle(&mut atlas, AREA, at);
    assert!(atlas.plane().camera().zoom < zoom);
}

#[test]
fn dragging_a_title_pins_the_panel_in_the_view() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('0')), at);
    at = settle(&mut atlas, AREA, at);
    let (x, y, _, _) = atlas.drawn_rect(&node(OTHER)).expect("other");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (px, py) = ((x + 3.0) as u16, y.ceil() as u16);
    for event in [
        mouse(MouseEventKind::Move, px, py),
        mouse(MouseEventKind::Down(MouseButton::Left), px, py),
        mouse(MouseEventKind::Drag(MouseButton::Left), px + 4, py + 3),
        mouse(MouseEventKind::Drag(MouseButton::Left), px + 8, py + 6),
        mouse(MouseEventKind::Up(MouseButton::Left), px + 8, py + 6),
    ] {
        let _ = atlas.handle_event(&event, at);
        let _ = paint(&mut atlas, AREA);
    }
    let pin = atlas
        .world()
        .view()
        .pin(&node(OTHER), ChildPlacementPolicy::InlineAtSpawn)
        .cloned()
        .expect("pinned");
    assert_eq!(pin.frame, AtlasFrame::Root);
    let _ = settle(&mut atlas, AREA, at);
    let (moved_x, moved_y, _, _) = atlas.drawn_rect(&node(OTHER)).expect("other");
    assert!(moved_x > x && moved_y > y, "drawn where dropped");
}

#[test]
fn typing_goes_to_the_selected_composer_at_any_zoom() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('0')), at);
    at = settle(&mut atlas, AREA, at);
    let (x, y, width, height) = atlas.drawn_rect(&node(OTHER)).expect("other");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (px, py) = ((x + width / 2.0) as u16, (y + height / 2.0) as u16);
    let _ = atlas.handle_event(&mouse(MouseEventKind::Down(MouseButton::Left), px, py), at);
    let _ = atlas.handle_event(&mouse(MouseEventKind::Up(MouseButton::Left), px, py), at);
    assert_eq!(atlas.selected(), Some(&node(OTHER)));
    for character in "hi there".chars() {
        let _ = atlas.handle_event(&key(KeyCode::Char(character)), at);
    }
    let panel = atlas.panel_of(id(OTHER)).expect("panel");
    assert_eq!(
        atlas.panel(panel).expect("panel").composer_text(),
        "hi there"
    );
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(rows.contains("✎"), "a floating composer strip: {rows}");
    assert!(rows.contains("hi there"), "{rows}");
}

#[test]
fn a_flight_prefetches_what_it_will_land_on() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.snap_to(&node(CHILD));
    // One frame into the flight, the child (still small on screen) is followed already.
    let _ = paint(&mut atlas, AREA);
    at += FRAME;
    let _ = atlas.frame(at);
    let _ = paint(&mut atlas, AREA);
    let child = atlas.panel_of(id(CHILD)).expect("panel");
    assert!(
        atlas
            .host()
            .followed
            .borrow()
            .iter()
            .any(|(panel, _, live)| *panel == child && *live),
        "the landing panel's window opened during the flight"
    );
    let (_, _, _, height) = atlas.drawn_rect(&node(CHILD)).expect("child");
    assert!(height < 45.0 - 1.0, "before landing");
    let _ = at + Duration::from_secs(1);
}

#[test]
fn search_flies_to_a_session() {
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&key(KeyCode::Char('/')), at);
    assert!(atlas.overlay().is_some());
    for character in "session 4".chars() {
        let _ = atlas.handle_event(&key(KeyCode::Char(character)), at);
    }
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(rows.contains("session 4"), "{rows}");
    let _ = atlas.handle_event(&key(KeyCode::Enter), at);
    let _ = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(OTHER)));
    assert!(fills(&atlas, OTHER, AREA));
}

#[test]
fn search_finds_unloaded_sessions_and_resolves_their_ancestry_to_fly_there() {
    const DEEP: u128 = 50;
    const MIDDLE: u128 = 51;
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&key(KeyCode::Char('/')), at);
    for character in "session 50".chars() {
        let _ = atlas.handle_event(&key(KeyCode::Char(character)), at);
    }
    // Every keystroke asks the daemon's catalog; only the latest answer counts.
    let (serial, text) = atlas
        .host()
        .searches
        .borrow()
        .last()
        .cloned()
        .expect("searched");
    assert_eq!(text, "session 50");
    let _ = atlas.handle_message(AppMessage::SearchResults {
        serial: serial - 1,
        result: Ok(vec![summary(id(OTHER), None, 4)]),
    });
    let _ = atlas.handle_message(AppMessage::SearchResults {
        serial,
        result: Ok(vec![summary(id(DEEP), Some(id(MIDDLE)), 50)]),
    });
    // The hit's unknown parent is looked up; meanwhile its ancestry shows it is pending.
    assert_eq!(atlas.host().resolves.borrow().as_slice(), &[id(MIDDLE)]);
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(rows.contains("session 50  in …"), "{rows}");
    assert!(
        !rows.contains("session 4 "),
        "a stale answer is ignored: {rows}"
    );
    // Enter before the ancestry is known: the flight waits for it.
    let _ = atlas.handle_event(&key(KeyCode::Enter), at);
    assert!(
        atlas.world().graph.session(id(DEEP)).is_none(),
        "nothing added yet"
    );
    let _ = atlas.handle_message(AppMessage::Resolved {
        session: id(MIDDLE),
        result: Ok(Box::new(summary(id(MIDDLE), Some(id(ROOT)), 51))),
    });
    assert_eq!(
        atlas.host().resolves.borrow().len(),
        1,
        "the walk stops at a loaded ancestor"
    );
    let _ = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(DEEP)));
    assert!(fills(&atlas, DEEP, AREA));
    let middle = atlas
        .stack()
        .frame(frame_of(&atlas, DEEP))
        .and_then(|f| f.parent);
    assert_eq!(
        middle,
        Some(frame_of(&atlas, MIDDLE)),
        "nested under its parent"
    );
}

#[test]
fn search_shows_the_ancestry_of_its_hits() {
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&key(KeyCode::Char('/')), at);
    for character in "session 3".chars() {
        let _ = atlas.handle_event(&key(KeyCode::Char(character)), at);
    }
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(
        rows.contains("session 3  in session 1 › session 2"),
        "{rows}"
    );
    // A failed daemon search keeps the loaded sessions searchable and says so.
    let serial = atlas.host().searches.borrow().last().expect("searched").0;
    let _ = atlas.handle_message(AppMessage::SearchResults {
        serial,
        result: Err("daemon unavailable".to_owned()),
    });
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(rows.contains("only loaded sessions searched"), "{rows}");
    assert!(rows.contains("session 3  in session 1"), "{rows}");
}

#[test]
fn a_slash_in_a_draft_is_typed_not_a_search() {
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&key(KeyCode::Char('a')), at);
    let _ = atlas.handle_event(&key(KeyCode::Char('/')), at);
    assert!(atlas.overlay().is_none());
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    assert_eq!(atlas.panel(panel).expect("panel").composer_text(), "a/");
}

#[test]
fn inline_children_sit_in_slots_measured_from_the_parent_transcript() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(long_snapshot()),
    });
    // The child was spawned at the 58th item: its card sits right after it, on screen.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Children(vec![(id(CHILD), 58)]),
    });
    let at = settle(&mut atlas, AREA, now());
    let _ = settle(&mut atlas, AREA, at);
    let slot = atlas
        .world()
        .slots
        .get(&(id(ROOT), id(CHILD)))
        .copied()
        .expect("measured slot");
    let rows = paint(&mut atlas, AREA);
    let (_, child_y, _, child_height) = atlas.drawn_rect(&node(CHILD)).expect("child drawn");
    let below = rows
        .iter()
        .position(|row| row.contains("message 57"))
        .expect("spawning item visible");
    #[allow(clippy::cast_precision_loss)]
    let below = below as f64;
    assert!(
        child_y >= below,
        "the card follows its spawn item: {child_y} vs {below}"
    );
    assert!(child_height > 0.0 && slot.height > 0.0);
    assert!(
        rows.iter().any(|row| row.contains("session 2")),
        "the child card is drawn inline"
    );
}

#[test]
fn changed_bands_crossfade_and_the_crossfade_ends() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    assert!(!atlas.fading(), "nothing fades at rest");
    let before = atlas.drawn_band(&node(CHILD));
    let _ = atlas.snap_to(&node(CHILD));
    let mut faded = false;
    for _ in 0..400 {
        let _ = paint(&mut atlas, AREA);
        faded |= atlas.fading();
        at += FRAME;
        let outcome = atlas.frame(at);
        if outcome.next_frame.is_none() && !atlas.animating() {
            break;
        }
    }
    assert_ne!(atlas.drawn_band(&node(CHILD)), before, "the band changed");
    assert!(faded, "a band that changed crossfades");
    assert!(!atlas.fading(), "the crossfade ends");
}

/// Whether `node`'s zone lies wholly inside `area` and fills it along one axis (less the fit
/// margin): framed, neither cropped nor left small.
fn zone_framed(atlas: &Atlas<RecordingHost>, n: u128, area: Rect) -> Result<(), String> {
    let (x, y, width, height) = atlas.drawn_zone(&node(n)).ok_or("no zone")?;
    let eps = 1e-3;
    let inside = x >= -eps
        && y >= -eps
        && x + width <= f64::from(area.width) + eps
        && y + height <= f64::from(area.height) + eps;
    let margin = atlas.plane().config.fit_margin;
    let fits = width >= f64::from(area.width.saturating_sub(margin.columns)) - 1.0
        || height >= f64::from(area.height.saturating_sub(margin.rows)) - 1.0;
    if inside && fits {
        Ok(())
    } else {
        Err(format!("zone drawn at {:?}", (x, y, width, height)))
    }
}

/// A change that relayouts the world: a new top-level session, a new child of the root, a
/// grandchild deeper down, or a terminal resize.
#[derive(Debug, Clone, Copy)]
enum Disturbance {
    TopLevel,
    RootChild,
    DeepChild,
    Resize,
}

fn disturb(
    atlas: &mut Atlas<RecordingHost>,
    what: Disturbance,
    serial: &mut u128,
    area: &mut Rect,
) {
    *serial += 1;
    let session = 100 + *serial;
    let parent = match what {
        Disturbance::TopLevel => None,
        Disturbance::RootChild => Some(id(ROOT)),
        Disturbance::DeepChild => Some(id(GRANDCHILD)),
        Disturbance::Resize => {
            *area = if area.width == AREA.width {
                Rect::new(0, 0, 110, 36)
            } else {
                AREA
            };
            return;
        }
    };
    #[allow(clippy::cast_possible_truncation)]
    let created = 10 + *serial as u64;
    atlas.world_mut().apply(WorldUpdate::Known(Box::new(summary(
        id(session),
        parent,
        created,
    ))));
}

#[test]
fn esc_chains_frame_the_zone_exactly_whatever_relayouts_happen_mid_flight() {
    let kinds = [
        Disturbance::TopLevel,
        Disturbance::RootChild,
        Disturbance::DeepChild,
        Disturbance::Resize,
    ];
    let mut failures = Vec::new();
    for kind in kinds {
        for delay in [0_usize, 1, 2, 4, 8, 16] {
            let mut atlas = nested();
            let mut area = AREA;
            let mut serial = 0;
            let mut at = settle(&mut atlas, area, now());
            let _ = atlas.snap_to(&node(GRANDCHILD));
            at = settle(&mut atlas, area, at);
            // Esc up through the child and the root to the zone, disturbing each flight.
            for _ in 0..3 {
                let _ = atlas.handle_event(&key(KeyCode::Escape), at);
                for _ in 0..delay {
                    let _ = paint(&mut atlas, area);
                    at += FRAME;
                    let _ = atlas.frame(at);
                }
                disturb(&mut atlas, kind, &mut serial, &mut area);
                at = settle(&mut atlas, area, at);
            }
            assert_eq!(atlas.snapped(), None, "{kind:?} after {delay}");
            if let Err(error) = zone_framed(&atlas, ROOT, area) {
                failures.push(format!("{kind:?} after {delay} frames: {error}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn a_manual_camera_change_ends_the_esc_framing() {
    let mut atlas = nested();
    let mut area = AREA;
    let mut serial = 0;
    let mut at = settle(&mut atlas, area, now());
    let _ = atlas.handle_event(&key(KeyCode::Escape), at);
    at = settle(&mut atlas, area, at);
    assert!(zone_framed(&atlas, ROOT, area).is_ok());
    let _ = atlas.handle_event(&alt(KeyCode::Char('=')), at);
    at = settle(&mut atlas, area, at);
    let (anchor, camera) = (atlas.stack().anchor(), atlas.plane().camera());
    disturb(&mut atlas, Disturbance::RootChild, &mut serial, &mut area);
    let _ = settle(&mut atlas, area, at);
    assert_eq!(atlas.stack().anchor(), anchor);
    assert_eq!(
        atlas.plane().camera(),
        camera,
        "the camera stays where the user put it"
    );
}

/// The cells (columns, rows) `band` needs at least, below its hysteresis, give or take the
/// frame the plan lags a moving panel by.
fn band_floor(band: DetailBand) -> (f64, f64) {
    let thresholds = bcode_atlas_models::BandThresholds::default();
    let keep = (1.0 - thresholds.hysteresis) * 0.9;
    let floor = match band {
        DetailBand::Live | DetailBand::Condensed => thresholds.condensed,
        DetailBand::Outline => thresholds.outline,
        DetailBand::Card => thresholds.card,
        DetailBand::Label => thresholds.label,
        DetailBand::Point => return (0.0, 0.0),
    };
    (floor.min_width * keep, floor.min_height * keep)
}

#[test]
fn panels_shrinking_in_a_flight_step_down_to_legible_bands() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(long_snapshot()),
    });
    let mut at = settle(&mut atlas, AREA, now());
    assert_eq!(atlas.drawn_band(&node(ROOT)), Some(DetailBand::Live));
    // A long zoom out: the root shrinks from the whole viewport to a few cells.
    for _ in 0..6 {
        let _ = atlas.handle_event(&alt(KeyCode::Char('-')), at);
    }
    let mut seen = BTreeSet::new();
    let dump = std::env::var_os("ATLAS_DUMP_FRAMES").is_some();
    for step in 0..400 {
        let rows = paint(&mut atlas, AREA);
        for n in [ROOT, CHILD, GRANDCHILD, OTHER] {
            let (Some(band), Some((x, y, width, height))) =
                (atlas.drawn_band(&node(n)), atlas.drawn_rect(&node(n)))
            else {
                continue;
            };
            // Inline children are carried with their morphing parent until their slots are
            // measured again; the band floor holds for panels placed on their own.
            let (min_width, min_height) = if matches!(n, ROOT | OTHER) {
                band_floor(band)
            } else {
                (0.0, 0.0)
            };
            assert!(
                width + 1e-6 >= min_width && height + 1e-6 >= min_height,
                "frame {step}: session {n} drawn {band:?} at {width:.1}x{height:.1}"
            );
            if n == ROOT {
                seen.insert(band);
                if dump {
                    eprintln!("frame {step}: {band:?} {width:.1}x{height:.1}");
                }
            }
            // Whatever the band, the transcript's words are drawn whole, never resampled.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let (top, bottom) = (y.max(0.0) as usize, (y + height).max(0.0) as usize);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let (left, right) = (x.max(0.0) as usize, (x + width).max(0.0) as usize);
            for row in rows.iter().take(bottom.min(rows.len())).skip(top) {
                let inside: String = row
                    .chars()
                    .skip(left)
                    .take(right.saturating_sub(left))
                    .collect();
                for word in inside.split_whitespace() {
                    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
                    assert!(
                        !word.starts_with("mes") || word.len() < 4 || word.starts_with("mess"),
                        "frame {step}: garbled {word:?} in {inside:?}"
                    );
                }
            }
        }
        if dump && step % 4 == 0 {
            eprintln!("{}", rows.join("\n"));
        }
        at += FRAME;
        let outcome = atlas.frame(at);
        if outcome.next_frame.is_none() && !atlas.animating() {
            break;
        }
    }
    assert!(
        seen.contains(&DetailBand::Outline) || seen.contains(&DetailBand::Card),
        "the root stepped down through the lower bands: {seen:?}"
    );
}

/// The cell where `needle` starts in `rows`.
fn cell_of(rows: &[String], needle: &str) -> Option<(u16, u16)> {
    rows.iter().enumerate().find_map(|(y, row)| {
        let byte = row.find(needle)?;
        Some((
            u16::try_from(row[..byte].chars().count()).ok()?,
            u16::try_from(y).ok()?,
        ))
    })
}

#[test]
fn a_selection_dragged_to_the_edge_scrolls_and_copies_rows_beyond_the_view() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(long_snapshot()),
    });
    let mut at = settle(&mut atlas, AREA, now());
    let rows = paint(&mut atlas, AREA);
    assert!(
        cell_of(&rows, "message 30").is_none(),
        "scrolled out at first"
    );
    let (x, y) = cell_of(&rows, "message 55").expect("shown");
    let mouse_at = |x: u16, y: u16, kind| Event::Mouse(MouseEvent::new(kind, Point::new(x, y)));
    let _ = atlas.handle_event(
        &mouse_at(x + 9, y, MouseEventKind::Down(MouseButton::Left)),
        at,
    );
    // Drag to the transcript's top edge and hold still: it keeps scrolling up.
    let outcome = atlas.handle_event(&mouse_at(x, 0, MouseEventKind::Drag(MouseButton::Left)), at);
    assert!(outcome.next_frame.is_some(), "an edge drag asks for frames");
    let mut seen = false;
    for _ in 0..200 {
        let rows = paint(&mut atlas, AREA);
        seen |= cell_of(&rows, "message 20").is_some();
        if seen {
            break;
        }
        at += FRAME;
        let _ = atlas.frame(at);
    }
    assert!(seen, "the drag scrolled the transcript up to message 20");
    let rows = paint(&mut atlas, AREA);
    assert!(
        cell_of(&rows, "message 55").is_none(),
        "the anchor scrolled out of view"
    );
    let _ = atlas.handle_event(&mouse_at(x, 0, MouseEventKind::Up(MouseButton::Left)), at);
    let copied = atlas
        .host()
        .copied
        .borrow()
        .last()
        .cloned()
        .expect("copied");
    for index in 21..55 {
        assert!(
            copied.contains(&format!("message {index}\n"))
                || copied.contains(&format!("message {index}")),
            "{index} in {copied:?}"
        );
    }
    // The press put the anchor before the cell it hit: the last "5" of "message 55".
    assert!(copied.ends_with("message 54\nmessage 5"), "{copied:?}");
    assert!(!copied.contains("message 56"), "{copied:?}");
    // Once the drag ends the transcript stops scrolling.
    let before = cell_of(&paint(&mut atlas, AREA), "message 21");
    at += Duration::from_millis(500);
    let _ = atlas.frame(at);
    assert_eq!(cell_of(&paint(&mut atlas, AREA), "message 21"), before);
}

#[test]
fn copy_item_copies_a_whole_message() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let mut snapshot = long_snapshot();
    let long = "a long line ".repeat(40);
    if let bcode_session_view_models::TranscriptViewItemKind::UserMessage { message } =
        &mut snapshot.transcript.items[59].kind
    {
        *message = bcode_session_view_models::ChatMessageView::plain(long.clone());
    }
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(snapshot),
    });
    let at = settle(&mut atlas, AREA, now());
    // Without a selection: the last message shown, whole (it wraps over several rows).
    let _ = atlas.handle_event(&alt(KeyCode::Char('y')), at);
    assert_eq!(atlas.host().copied.borrow().last(), Some(&long));
    // With one: the message the selection ends in.
    let rows = paint(&mut atlas, AREA);
    let (x, y) = cell_of(&rows, "message 50").expect("shown");
    let mouse_at = |x: u16, kind| Event::Mouse(MouseEvent::new(kind, Point::new(x, y)));
    let _ = atlas.handle_event(&mouse_at(x, MouseEventKind::Down(MouseButton::Left)), at);
    let _ = atlas.handle_event(
        &mouse_at(x + 3, MouseEventKind::Drag(MouseButton::Left)),
        at,
    );
    let _ = atlas.handle_event(&mouse_at(x + 3, MouseEventKind::Up(MouseButton::Left)), at);
    let _ = atlas.handle_event(&alt(KeyCode::Char('y')), at);
    assert_eq!(
        atlas.host().copied.borrow().last().map(String::as_str),
        Some("message 50")
    );
}
