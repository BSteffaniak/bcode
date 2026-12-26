//! Robustness of the plane against the world changing under it: sessions deleted while shown,
//! damaged sessions, the daemon going away mid-flight, and very long transcripts. Damage is
//! surfaced, never concealed as a load that does not finish, and nothing panics.

use std::time::Instant;

use bcode_atlas::graph::WorldUpdate;
use bcode_atlas_models::NodeId;
use bcode_session_models::SessionId;
use bcode_session_view_models::{
    ChatMessageView, SessionViewSnapshot, TranscriptViewItem, TranscriptViewItemId,
    TranscriptViewItemKind,
};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::Event;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

use crate::app::{AppMessage, Atlas, FRAME};
use crate::feed::FeedUpdate;
use crate::keymap::AtlasKeymap;
use crate::tests::{RecordingHost, now, summary, world};

const ROOT: u128 = 1;
const CHILD: u128 = 2;
const GRANDCHILD: u128 = 3;
const OTHER: u128 = 4;
const AREA: Rect = Rect::new(0, 0, 140, 45);

fn id(n: u128) -> SessionId {
    format!("00000000-0000-4000-8000-{n:012x}")
        .parse()
        .expect("session id")
}

fn node(n: u128) -> NodeId {
    NodeId::Session(id(n))
}

/// A root with a child and a grandchild, and one unrelated session; the root is open.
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

fn alt(code: KeyCode) -> Event {
    Event::Key(KeyStroke::with_modifiers(
        code,
        Modifiers {
            alt: true,
            ..Modifiers::NONE
        },
    ))
}

fn removed(sessions: &[u128]) -> WorldUpdate {
    WorldUpdate::CatalogChanged {
        revision: 2,
        changed: Some(Vec::new()),
        removed: sessions.iter().copied().map(id).collect(),
    }
}

fn snapshot(items: usize, text: &str) -> Box<SessionViewSnapshot> {
    let mut snapshot = bcode_session_view::SessionView::new().snapshot().clone();
    snapshot.transcript.items = (0..items)
        .map(|index| TranscriptViewItem {
            id: TranscriptViewItemId::new(format!("m{index}")),
            revision: 1,
            sequence: Some(index as u64 + 1),
            timestamp_ms: None,
            output_location: None,
            streaming: false,
            kind: if index % 2 == 0 {
                TranscriptViewItemKind::UserMessage {
                    message: ChatMessageView::plain(format!("{index}: {text}")),
                }
            } else {
                TranscriptViewItemKind::AssistantMessage {
                    message: ChatMessageView::markdown(format!("{index}: {text}")),
                }
            },
        })
        .collect();
    Box::new(snapshot)
}

#[test]
fn a_session_deleted_while_snapped_or_flown_to_leaves_cleanly() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.snap_to(&node(GRANDCHILD));
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(GRANDCHILD)));

    // Deleted while snapped: its frame goes, the camera lands in a surviving ancestor.
    atlas.world_mut().apply(removed(&[GRANDCHILD]));
    at = settle(&mut atlas, AREA, at);
    assert_ne!(atlas.snapped(), Some(&node(GRANDCHILD)));
    assert_eq!(atlas.drawn_rect(&node(GRANDCHILD)), None);

    // Deleted mid-flight towards it.
    let _ = atlas.snap_to(&node(OTHER));
    for _ in 0..4 {
        let _ = paint(&mut atlas, AREA);
        at += FRAME;
        let _ = atlas.frame(at);
    }
    atlas.world_mut().apply(removed(&[OTHER]));
    at = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.drawn_rect(&node(OTHER)), None);

    // The open (selected) session's parent chain deleted: its children stay, as roots.
    atlas.world_mut().apply(removed(&[ROOT]));
    let _ = settle(&mut atlas, AREA, at);
    assert!(atlas.drawn_rect(&node(CHILD)).is_some() || atlas.snapped().is_some());
}

#[test]
fn a_damaged_session_is_drawn_degraded_with_its_reason() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let _ = atlas.handle_event(&alt(KeyCode::Char('0')), at);
    at = settle(&mut atlas, AREA, at);
    atlas.world_mut().apply(WorldUpdate::Unavailable(vec![(
        id(OTHER),
        "event log damaged".to_owned(),
    )]));
    // Close enough to read its status row.
    let _ = atlas.snap_to(&node(OTHER));
    let _ = settle(&mut atlas, AREA, at);
    let rows = paint(&mut atlas, AREA).join("\n");
    assert!(rows.contains("event log damaged"), "{rows}");
}

#[test]
fn a_window_that_fails_to_attach_shows_why_instead_of_loading() {
    let mut atlas = nested();
    let mut at = settle(&mut atlas, AREA, now());
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    // Another panel is selected, so the root draws its smaller bands while zooming out (the
    // other panels, which the recording host never feeds, stay loading).
    let _ = atlas.snap_to(&node(OTHER));
    at = settle(&mut atlas, AREA, at);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Failed {
            message: "session storage is corrupt".to_owned(),
        },
    });
    let mut seen = false;
    for _ in 0..6 {
        let _ = atlas.handle_event(&alt(KeyCode::Char('-')), at);
        at = settle(&mut atlas, AREA, at);
        let rows = paint(&mut atlas, AREA).join("\n");
        seen |= rows.contains("session storage is corrupt");
    }
    assert!(seen, "the failure is shown at some zoom");
}

#[test]
fn the_daemon_going_away_mid_flight_and_while_snapped_recovers() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(snapshot(40, "before")),
    });
    let mut at = settle(&mut atlas, AREA, now());

    // Snapped: the daemon stops, the feed waits, then attaches again.
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Dormant(true),
    });
    at = settle(&mut atlas, AREA, at);
    assert!(atlas.panel(panel).expect("panel").dormant);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(snapshot(40, "after")),
    });
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Dormant(false),
    });
    at = settle(&mut atlas, AREA, at);
    assert!(!atlas.panel(panel).expect("panel").dormant);
    assert!(paint(&mut atlas, AREA).join("\n").contains("after"));

    // Mid-flight: the flight lands whatever the feeds do meanwhile.
    let _ = atlas.snap_to(&node(GRANDCHILD));
    for dormant in [true, false] {
        for _ in 0..3 {
            let _ = paint(&mut atlas, AREA);
            at += FRAME;
            let _ = atlas.frame(at);
        }
        let _ = atlas.handle_message(AppMessage::Feed {
            panel,
            update: FeedUpdate::Dormant(dormant),
        });
    }
    let _ = settle(&mut atlas, AREA, at);
    assert_eq!(atlas.snapped(), Some(&node(GRANDCHILD)));
}

#[test]
fn a_replaced_feed_leaves_no_request_for_older_history_open() {
    let mut atlas = nested();
    let at = settle(&mut atlas, AREA, now());
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let mut older = snapshot(2, "resident");
    older.transcript.has_older_history = true;
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(older),
    });
    let _ = paint(&mut atlas, AREA);
    let _ = atlas.request_pages();
    assert!(atlas.panel(panel).expect("panel").paging);
    // Another session is selected: the root's live feed gives way to a condensed window, which
    // cannot page and is not asked to.
    let _ = atlas.snap_to(&node(OTHER));
    let _ = settle(&mut atlas, AREA, at);
    let _ = atlas.request_pages();
    assert!(
        atlas
            .panel(panel)
            .is_none_or(|panel| !panel.paging && panel.notice.is_none())
    );
    let asked = atlas.host().feeds.borrow().len();
    assert_eq!(asked, 1);
}

#[test]
fn very_long_transcripts_draw_live_and_condensed() {
    let mut atlas = nested();
    let panel = atlas.panel_of(id(ROOT)).expect("panel");
    let long_line = "a long line of transcript text ".repeat(40);
    let _ = atlas.handle_message(AppMessage::Feed {
        panel,
        update: FeedUpdate::Snapshot(snapshot(5_000, &long_line)),
    });
    let mut at = settle(&mut atlas, AREA, now());
    let live = paint(&mut atlas, AREA).join("\n");
    assert!(live.contains("4999: a long line"), "the live tail is drawn");
    // Zoomed out one step the panel draws its condensed tail.
    for _ in 0..2 {
        let _ = atlas.handle_event(&alt(KeyCode::Char('-')), at);
        at = settle(&mut atlas, AREA, at);
    }
    let condensed = paint(&mut atlas, AREA).join("\n");
    assert_ne!(condensed.trim(), "");
    for area in [Rect::new(0, 0, 1, 1), Rect::new(0, 0, 3, 200), AREA] {
        at = settle(&mut atlas, area, at);
    }
}
