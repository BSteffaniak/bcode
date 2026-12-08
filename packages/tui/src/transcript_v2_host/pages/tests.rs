//! Pages in the V2 host, laid out by the simulator backend: asynchronous layout through the
//! page lane, the placeholder until acceptance, click and key focus, links through the safe
//! activation boundary, the panel and open requests.

use std::time::{Duration, Instant};

use bcode_session_models::{SessionEventKind, SessionId};
use bcode_tui_transcript::engine::HostRequest;
use bcode_tui_transcript::window::HistoryWindowResult;
use bmux_keyboard::parse_key_stroke;
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Point;

use super::*;
use crate::effects::{TuiEffect, TuiEffectResult};
use crate::transcript_v2_host::effects::HistoryLoaded;
use crate::transcript_v2_host::test_fixtures::{COMPOSER, Painted, REGION, event, paint};
use crate::transcript_v2_host::visuals::{
    VisualCompletion, VisualLane, VisualOutput, VisualPolicy, VisualWorkers,
};

const GLOW: Duration = Duration::from_millis(0);
const MESSAGE: &str = "Intro\n\n```page id=demo title=Demo\n<h1>Report</h1>\n<p>Read <a href=\"https://example.com/docs\">the docs</a> or <a href=\"bcode://open?file=src/lib.rs&line=3\">lib</a>.</p>\n```\n";

fn keymap() -> BmuxKeyMap {
    BmuxKeyMap::from_config(&bcode_config::TuiConfig::default())
}

fn attached(at: Instant) -> TranscriptV2Host {
    let session = SessionId::new();
    let mut host = TranscriptV2Host::new();
    let update = host
        .engine
        .set_motion(bcode_tui_transcript::navigation::MotionConfig::INSTANT, at);
    host.absorb(update);
    host.sync_geometry(REGION, at);
    host.set_composer_area(COMPOSER);
    host.sync_session(Some(session), at);
    let effects = host.drain_effects();
    let [TuiEffect::LoadTranscriptV2History { load }] = effects.as_slice() else {
        panic!("one tail request");
    };
    let load = *load;
    drop(effects);
    let HostRequest::Window(issued) = load.request else {
        panic!("window request");
    };
    let events = vec![event(
        session,
        1,
        SessionEventKind::AssistantMessage {
            text: MESSAGE.to_owned(),
        },
    )];
    let result = TuiEffectResult::TranscriptV2HistoryLoaded {
        load,
        result: Ok(HistoryLoaded::Window(HistoryWindowResult {
            generation: issued.generation,
            target: issued.request,
            events,
            has_older: false,
            has_newer: false,
            first_available_sequence: Some(1),
            last_available_sequence: Some(1),
        })),
    };
    assert!(host.apply_effect_result(result, at));
    host.enable_pages_for_test(at);
    host.set_visual_workers(|| VisualWorkers {
        images: None,
        mermaid: None,
        pages: PageLayoutWorker::new(),
    });
    host
}

fn policy() -> VisualPolicy {
    VisualPolicy {
        terminal_images: false,
        network_images: false,
        dark: true,
    }
}

/// Run the started page request the way the runtime does (outside drawing).
fn complete_layout(host: &mut TranscriptV2Host, at: Instant) {
    let work = host.drain_visual_work();
    let [work] = work.as_slice() else {
        panic!("one started request, got {}", work.len());
    };
    assert_eq!(work.lane(), VisualLane::Page);
    let request = work.request().clone();
    let VisualSlotRequest::Page { page, width } = &request.request else {
        panic!("page request");
    };
    let rendering = PageLayoutWorker::new()
        .expect("worker")
        .layout(page, *width, true, false, &PageCancellation::default())
        .expect("layout");
    let completion = VisualCompletion {
        lane: VisualLane::Page,
        request,
        result: Ok(VisualOutput::Page(rendering)),
    };
    assert!(host.complete_markdown_visual(completion, at));
}

fn find(painted: &Painted, needle: &str) -> Option<Point> {
    (REGION.y..REGION.bottom()).find_map(|y| {
        let row = painted.row(y);
        let byte = row.find(needle)?;
        Some(Point::new(
            u16::try_from(row[..byte].chars().count()).ok()?,
            y,
        ))
    })
}

fn click(host: &mut TranscriptV2Host, point: Point, at: Instant) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = host.handle_mouse(MouseEvent::new(kind, point), 3, None, at);
    }
}

fn press(host: &mut TranscriptV2Host, key: &str, at: Instant) -> TranscriptInputOutcome {
    host.handle_key(&keymap(), parse_key_stroke(key).expect("key"), at)
}

/// A host whose page has been laid out and painted.
fn laid_out(at: Instant) -> (TranscriptV2Host, Painted) {
    let mut host = attached(at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "laying out page").is_some(),
        "placeholder first"
    );
    assert!(host.schedule_markdown_visuals(policy(), at));
    complete_layout(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    (host, painted)
}

#[test]
fn pages_lay_out_off_the_draw_path_and_replace_their_placeholder() {
    let at = Instant::now();
    let (host, painted) = laid_out(at);
    assert!(find(&painted, "Report").is_some());
    assert!(find(&painted, "the docs").is_some());
    assert!(find(&painted, "laying out page").is_none());
    assert!(find(&painted, "```page").is_none());
    assert!(host.markdown_visuals().active(VisualLane::Page).is_none());
}

#[test]
fn clicking_a_link_follows_it_through_the_safe_opener() {
    let at = Instant::now();
    let (mut host, painted) = laid_out(at);
    let docs = find(&painted, "the docs").expect("link painted");
    click(&mut host, docs, at);
    assert_eq!(host.pages.opened, ["https://example.com/docs"]);
    assert!(host.page_focused());
}

#[test]
fn keys_move_through_links_open_the_panel_and_return() {
    let at = Instant::now();
    let (mut host, painted) = laid_out(at);
    let heading = find(&painted, "Report").expect("page painted");
    click(&mut host, heading, at);
    assert!(host.page_focused());
    assert!(host.take_page_notice().is_some());
    assert_eq!(press(&mut host, "tab", at), TranscriptInputOutcome::Redraw);
    assert_eq!(press(&mut host, "tab", at), TranscriptInputOutcome::Redraw);
    // The second link is a `bcode://open` file link: it resolves under no working directory
    // here, so nothing opens and the reader is told.
    let _ = press(&mut host, "enter", at);
    assert_eq!(host.pages.opened.len(), 0);
    assert!(host.take_page_notice().is_some());
    // `o` queues a browser open request for the host shell.
    let _ = press(&mut host, "o", at);
    let requests = host.take_page_open_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].page.page_id.as_str(), "demo");
    // `p` opens the panel, painted over the viewport with its title row.
    assert_eq!(press(&mut host, "p", at), TranscriptInputOutcome::Redraw);
    let panel = paint(&mut host, at, GLOW);
    assert!(find(&panel, "▤ Demo").is_some(), "panel title row");
    assert!(find(&panel, "Report").is_some());
    let _ = press(&mut host, "escape", at);
    let _ = press(&mut host, "escape", at);
    assert!(!host.page_focused());
    // Other keys reach the composer again.
    assert_eq!(press(&mut host, "x", at), TranscriptInputOutcome::Ignored);
}

#[test]
fn page_links_are_classified_before_anything_opens() {
    assert_eq!(
        page_link_target("https://example.com/a"),
        PageLinkTarget::Web("https://example.com/a".to_owned())
    );
    assert_eq!(
        page_link_target("bcode://open?file=src%2Flib.rs&line=4"),
        PageLinkTarget::File("src/lib.rs".to_owned())
    );
    for inert in [
        "javascript:alert(1)",
        "#top",
        "bmux-page://page/x.html",
        "file:///etc/passwd",
    ] {
        assert_eq!(page_link_target(inert), PageLinkTarget::Inert, "{inert}");
    }
}

#[test]
fn engine_failures_report_without_reaching_the_terminal() {
    let worker = PageLayoutWorker::new().expect("worker");
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences("```page\n<p>x</p>\n```\n")[0],
        &bcode_page_models::PagePolicy::default(),
    );
    let cancelled = PageCancellation::default();
    cancelled.cancel();
    assert!(worker.layout(&page, 40, true, false, &cancelled).is_err());
    let rendering = worker
        .layout(&page, 40, false, false, &PageCancellation::default())
        .expect("layout");
    assert!(rendering.snapshot.error.is_none());
    assert!(rendering.snapshot.rows > 0);
}
