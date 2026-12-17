//! Scale checks: a synthetic world of about 2,000 sessions across many zones, with a deep child
//! chain and a wide fan-out, flown through, zoomed and resized. The checks count work (layouts,
//! planned nodes, indexed items, whole-graph scans, follow churn) rather than wall-clock time;
//! the budgets are documented in `docs/atlas-tui-plan.md` under "Scale budgets".

use std::time::{Duration, Instant};

use bcode_atlas::graph::WorldUpdate;
use bcode_atlas_models::NodeId;
use bcode_session_models::SessionId;
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::Event;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

use crate::app::{Atlas, FRAME};
use crate::keymap::AtlasKeymap;
use crate::tests::{RecordingHost, now, summary, world};

/// Zones (projects) of the synthetic world.
const ZONES: u128 = 40;
/// Top-level sessions spread across the zones.
const ROOTS: u128 = 1_500;
/// Roots with two children each.
const PARENTS: u128 = 150;
/// Depth of the deep child chain.
const DEPTH: u128 = 12;
/// Children of the wide parent.
const FAN_OUT: u128 = 150;

const FIRST_ROOT: u128 = 1;
const DEEP_ROOT: u128 = 100_000;
const WIDE_ROOT: u128 = 200_000;

fn id(n: u128) -> SessionId {
    format!("00000000-0000-4000-8000-{n:012x}")
        .parse()
        .expect("session id")
}

fn node(n: u128) -> NodeId {
    NodeId::Session(id(n))
}

#[allow(clippy::cast_possible_truncation)]
fn known(n: u128, parent: Option<u128>, zone: u128) -> WorldUpdate {
    let mut row = summary(id(n), parent.map(id), n as u64);
    row.working_directory = format!("/work/project-{zone:02}").into();
    WorldUpdate::Known(Box::new(row))
}

/// The synthetic world; the first root is open (snapped).
fn large() -> (Atlas<RecordingHost>, usize) {
    let mut atlas = Atlas::new(
        RecordingHost::default(),
        AtlasKeymap::default(),
        world(),
        now(),
    );
    let mut updates = Vec::new();
    for root in 0..ROOTS {
        let n = FIRST_ROOT + root;
        updates.push(known(n, None, root % ZONES));
        if root < PARENTS {
            for child in 0..2 {
                updates.push(known(10_000 + root * 2 + child, Some(n), root % ZONES));
            }
        }
    }
    updates.push(known(DEEP_ROOT, None, 0));
    for level in 1..=DEPTH {
        updates.push(known(DEEP_ROOT + level, Some(DEEP_ROOT + level - 1), 0));
    }
    updates.push(known(WIDE_ROOT, None, 1));
    for child in 1..=FAN_OUT {
        updates.push(known(WIDE_ROOT + child, Some(WIDE_ROOT), 1));
    }
    let sessions = updates.len();
    let _ = atlas.open(id(FIRST_ROOT), Some(summary(id(FIRST_ROOT), None, 1)));
    for update in updates {
        atlas.world_mut().apply(update);
    }
    (atlas, sessions)
}

fn paint(atlas: &mut Atlas<RecordingHost>, area: Rect) -> Duration {
    let mut buffer = Buffer::empty(area);
    let started = Instant::now();
    {
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        atlas.render(&mut cx, area);
    }
    started.elapsed()
}

/// Frames painted and the slowest paint while settling.
struct Settled {
    at: Instant,
    frames: usize,
    slowest: Duration,
    total: Duration,
    worst: crate::app::FrameTimings,
}

fn settle(atlas: &mut Atlas<RecordingHost>, area: Rect, mut at: Instant) -> Settled {
    let mut frames = 0;
    let mut slowest = Duration::ZERO;
    let mut total = Duration::ZERO;
    let mut worst = crate::app::FrameTimings::default();
    for _ in 0..400 {
        let took = paint(atlas, area);
        frames += 1;
        if took > slowest {
            worst = atlas.work().timings;
        }
        slowest = slowest.max(took);
        total += took;
        at += FRAME;
        let outcome = atlas.frame(at);
        if outcome.next_frame.is_none() && !atlas.animating() {
            break;
        }
    }
    let took = paint(atlas, area);
    Settled {
        at,
        frames: frames + 1,
        slowest: slowest.max(took),
        total: total + took,
        worst,
    }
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

fn report(label: &str, settled: &Settled, atlas: &Atlas<RecordingHost>) {
    let work = atlas.work();
    eprintln!(
        "{label}: {} frames, slowest {:?}, mean {:?}, window {} frames, index {} items, planned {} nodes, plan {} nodes, relayouts {}",
        settled.frames,
        settled.slowest,
        settled.total / u32::try_from(settled.frames.max(1)).unwrap_or(1),
        work.window_frames,
        work.indexed_items,
        work.world.planned_nodes,
        work.world.plan_size,
        work.world.relayouts,
    );
    eprintln!("  slowest frame: {:?}", settled.worst);
}

const AREA: Rect = Rect::new(0, 0, 200, 60);

/// Most nodes one planning pass may consider. Nodes smaller than a cell are drawn as points
/// from catalog data and are not planned, so planning follows what the viewport can show
/// legibly, not the graph's size.
const MAX_PLANNED_NODES: usize = 1_024;

/// Flying, zooming and fitting at scale lays out only when the graph's structure changes, keeps
/// per-frame work within the window budget, scans the graph for plugin planning at most once
/// per structure change, and follows no more windows than the budget grants.
#[test]
fn large_world_work_stays_bounded() {
    let (mut atlas, sessions) = large();
    assert!(sessions >= 1_800, "{sessions} sessions");
    let started = Instant::now();
    let mut settled = settle(&mut atlas, AREA, now());
    eprintln!(
        "first settle of {sessions} sessions: {:?}",
        started.elapsed()
    );
    report("open", &settled, &atlas);
    let first = atlas.work();
    assert_eq!(first.world.relayouts, 1, "one layout for the whole world");
    assert!(first.world.laid_out_nodes >= sessions);

    // Fit everything.
    let _ = atlas.handle_event(&alt(KeyCode::Char('0')), settled.at);
    settled = settle(&mut atlas, AREA, settled.at);
    report("fit all", &settled, &atlas);

    // Fly into the deepest child and back out level by level.
    let _ = atlas.snap_to(&node(DEEP_ROOT + DEPTH));
    settled = settle(&mut atlas, AREA, settled.at);
    report("deep flight", &settled, &atlas);
    assert_eq!(atlas.snapped(), Some(&node(DEEP_ROOT + DEPTH)));
    for _ in 0..4 {
        let _ = atlas.zoom_to_parent();
        settled = settle(&mut atlas, AREA, settled.at);
    }
    report("climb", &settled, &atlas);

    // The wide parent, then a zoom sweep out and back in.
    let _ = atlas.snap_to(&node(WIDE_ROOT));
    settled = settle(&mut atlas, AREA, settled.at);
    report("wide parent", &settled, &atlas);
    for _ in 0..8 {
        let _ = atlas.handle_event(&alt(KeyCode::Char('-')), settled.at);
        settled = settle(&mut atlas, AREA, settled.at);
    }
    report("zoom out sweep", &settled, &atlas);
    for _ in 0..8 {
        let _ = atlas.handle_event(&alt(KeyCode::Char('=')), settled.at);
        settled = settle(&mut atlas, AREA, settled.at);
    }
    report("zoom in sweep", &settled, &atlas);

    let work = atlas.work();
    // Camera motion never lays out: the graph did not change.
    assert_eq!(work.world.relayouts, first.world.relayouts);
    assert_eq!(work.world.frame_syncs, first.world.frame_syncs);

    assert!(
        work.world.max_planned_nodes <= MAX_PLANNED_NODES,
        "planned {} nodes",
        work.world.max_planned_nodes
    );
    assert!(work.plugin_graph_scans <= work.world.relayouts);
    let host = atlas.host();
    let followed = host.followed.borrow().len();
    let unfollowed = host.unfollowed.borrow().len();
    eprintln!("follows {followed}, unfollows {unfollowed}");
    let budget = atlas.world().coordinator.config().budgets.windows;
    assert!(
        followed - unfollowed <= budget,
        "{followed} follows, {unfollowed} unfollows"
    );
}

/// Data that leaves the arrangement unchanged (activity with the same states) never lays out
/// again, while a new session does, once.
#[test]
fn only_structural_updates_lay_out_at_scale() {
    let (mut atlas, _) = large();
    let settled = settle(&mut atlas, AREA, now());
    let before = atlas.work().world.relayouts;
    for n in 0..64 {
        atlas.world_mut().apply(WorldUpdate::CatalogChanged {
            revision: 2 + n,
            changed: Some(vec![id(FIRST_ROOT + u128::from(n))]),
            removed: Vec::new(),
        });
        let _ = paint(&mut atlas, AREA);
    }
    assert_eq!(atlas.work().world.relayouts, before);
    atlas.world_mut().apply(known(300_000, None, 3));
    let _ = settle(&mut atlas, AREA, settled.at);
    assert_eq!(atlas.work().world.relayouts, before + 1);
}

/// Every terminal size from one cell to very large paints the large world without panicking,
/// and resizing never lays out again.
#[test]
fn large_world_paints_at_every_terminal_size() {
    let (mut atlas, _) = large();
    let mut at = settle(&mut atlas, AREA, now()).at;
    let relayouts = atlas.work().world.relayouts;
    for (width, height) in [
        (1, 1),
        (1, 40),
        (80, 1),
        (2, 2),
        (7, 3),
        (40, 12),
        (500, 200),
        (1_000, 300),
        (200, 60),
    ] {
        let area = Rect::new(0, 0, width, height);
        let settled = settle(&mut atlas, area, at);
        report(&format!("{width}x{height} resize"), &settled, &atlas);
        let _ = atlas.handle_event(&alt(KeyCode::Char('0')), settled.at);
        let settled = settle(&mut atlas, area, settled.at);
        report(&format!("{width}x{height} fit"), &settled, &atlas);
        let _ = atlas.snap_to(&node(DEEP_ROOT + 3));
        let settled = settle(&mut atlas, area, settled.at);
        report(&format!("{width}x{height} snap"), &settled, &atlas);
        at = settled.at;
    }
    assert_eq!(atlas.work().world.relayouts, relayouts);
}
