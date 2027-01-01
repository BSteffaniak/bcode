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

fn attached_with(message: &str, at: Instant) -> TranscriptV2Host {
    attached_session(message, at).0
}

fn attached_session(message: &str, at: Instant) -> (TranscriptV2Host, SessionId) {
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
            text: message.to_owned(),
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
        pages: crate::transcript_v2_host::pages::builtin_worker(),
    });
    (host, session)
}

fn policy() -> VisualPolicy {
    VisualPolicy {
        terminal_images: false,
        network_images: false,
        dark: true,
        page_interval_ms: 0,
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
    let rendering = crate::transcript_v2_host::pages::builtin_worker()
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

/// Focus the page from the keyboard: enter transcript focus on its unit, then `tab`.
fn focus_page_by_keyboard(host: &mut TranscriptV2Host, at: Instant) {
    let _ = press(host, "alt+u", at);
    assert_eq!(press(host, "tab", at), TranscriptInputOutcome::Redraw);
    assert!(
        host.page_focused(),
        "tab on the page's unit focuses the page"
    );
}

/// A host whose page has been laid out and painted.
fn laid_out(at: Instant) -> (TranscriptV2Host, Painted) {
    laid_out_with(MESSAGE, at)
}

fn laid_out_with(message: &str, at: Instant) -> (TranscriptV2Host, Painted) {
    let mut host = attached_with(message, at);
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
fn citations_open_their_file_or_say_they_need_their_review() {
    let at = Instant::now();
    let cited = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let message = format!(
        "Look:\n\n```page id=cites\n<p><bc-cite ref=\"c3\">the cap</bc-cite></p><script>var live = 1;</script>\n\
         <p><bc-cite file=\"{cited}\" lines=\"2\">the lib</bc-cite></p>\n\
         <p><a href=\"bcode://open?file={cited}\">the file</a></p>\n```\n"
    );
    let (mut host, painted) = live_page(&message, at);
    let cap = find(&painted, "the cap").expect("citation painted as its text");
    click(&mut host, cap, at);
    let _ = run_live(&mut host, at);
    assert!(
        host.pages.opened.is_empty(),
        "nothing opens without its review"
    );
    assert!(
        host.pages
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("c3") && notice.contains("review")),
        "{:?}",
        host.pages.notice
    );
    // A citation naming a file follows the file-link policy, exactly like a file link.
    let file = find(&painted, "the file").expect("file link painted");
    click(&mut host, file, at);
    let _ = run_live(&mut host, at);
    let by_link = (host.pages.opened.clone(), host.pages.notice.clone());
    let lib = find(&painted, "the lib").expect("file citation painted");
    click(&mut host, lib, at);
    let _ = run_live(&mut host, at);
    assert_eq!(
        (host.pages.opened.len(), host.pages.notice.clone()),
        (by_link.0.len() * 2, by_link.1),
        "the cited file is opened like a file link"
    );
}

#[test]
fn keys_move_through_links_open_the_panel_and_return() {
    let at = Instant::now();
    let (mut host, painted) = laid_out(at);
    // A click on the page's text never takes keyboard focus.
    let heading = find(&painted, "Report").expect("page painted");
    click(&mut host, heading, at);
    assert!(!host.page_focused());
    // Entering focus with `tab` focuses the first link; `tab` moves to the second.
    focus_page_by_keyboard(&mut host, at);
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
fn only_clicks_on_controls_focus_a_live_page() {
    let at = Instant::now();
    let (mut host, painted) = live_page(CONTROLS, at);
    let text = find(&painted, "idle").expect("page painted");
    click(&mut host, text, at);
    assert!(
        !host.page_focused(),
        "a click on page text keeps the keyboard"
    );
    let button = find(&painted, "Go").expect("button painted");
    click(&mut host, button, at);
    assert!(host.page_focused(), "a click on a control focuses the page");
    click(&mut host, text, at);
    assert!(!host.page_focused(), "a click on page text leaves the page");
    click(&mut host, button, at);
    assert!(
        host.release_focus(),
        "returning to the composer leaves the page"
    );
    assert!(!host.page_focused());
}

#[test]
fn pages_sit_between_rules_that_announce_focus() {
    let at = Instant::now();
    let (mut host, painted) = laid_out(at);
    let title = find(&painted, "▤ Demo").expect("the top rule carries the title");
    let report = find(&painted, "Report").expect("page painted");
    assert!(title.y < report.y, "the rule sits above the page");
    assert!(find(&painted, "focused").is_none());
    focus_page_by_keyboard(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "▤ Demo · focused · esc returns").is_some(),
        "the focused page's rule says how to leave"
    );
    let _ = press(&mut host, "escape", at);
    assert!(!host.page_focused());
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "focused").is_none());
    assert!(find(&painted, "▤ Demo").is_some());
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
    assert_eq!(
        page_link_target("bcode://cite?id=c3&file=src/a%20b.rs&lines=2-4"),
        PageLinkTarget::Cite {
            file: Some("src/a b.rs".to_owned()),
            id: Some("c3".to_owned()),
        }
    );
    assert_eq!(
        page_link_target("bcode://cite?id=c3"),
        PageLinkTarget::Cite {
            file: None,
            id: Some("c3".to_owned()),
        }
    );
    for inert in [
        "bcode://cite?",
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
    let worker = crate::transcript_v2_host::pages::builtin_worker().expect("worker");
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

// ---- live pages ------------------------------------------------------------------------------

const LIVE: &str = "Live\n\n```page id=live title=Live\n<p id=out>idle</p>\n<button onclick=\"bcode.send('yes'); document.getElementById('out').textContent = 'clicked';\">Send</button>\n<input id=name>\n```\n";

/// Run every started live job the way the runtime does; returns whether the transcript changed.
fn run_live(host: &mut TranscriptV2Host, at: Instant) -> bool {
    let mut changed = false;
    for _ in 0..8 {
        let work = host.drain_page_live_work();
        if work.is_empty() {
            break;
        }
        for work in work {
            changed |= host.complete_page_live(work.run_blocking(), at);
        }
    }
    changed
}

fn live_page(message: &str, at: Instant) -> (TranscriptV2Host, Painted) {
    let (mut host, _) = laid_out_with(message, at);
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    (host, painted)
}

#[test]
fn clicks_reach_scripted_pages_and_bcode_send_proposes_a_message() {
    let at = Instant::now();
    let (mut host, painted) = live_page(LIVE, at);
    let button = find(&painted, "Send").expect("button painted");
    click(&mut host, button, at);
    assert!(host.page_focused());
    assert!(run_live(&mut host, at), "the click changed the page");
    let messages = host.take_page_messages();
    assert_eq!(messages.len(), 1, "one message from the click");
    assert_eq!(messages[0].1.page_id, "live");
    assert_eq!(messages[0].1.text, "[page live sent]\nyes");
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "clicked").is_some(),
        "the script changed the page"
    );
}

#[test]
fn keys_reach_focused_live_pages_and_esc_returns() {
    let at = Instant::now();
    let keys = "Keys\n\n```page id=keys\n<p id=out>keys:</p><script>document.addEventListener('keydown', function (event) { document.getElementById('out').textContent += event.key; });</script>\n```\n";
    let (mut host, painted) = live_page(keys, at);
    assert!(find(&painted, "keys:").is_some(), "page painted");
    focus_page_by_keyboard(&mut host, at);
    let _ = run_live(&mut host, at);
    for key in ["h", "i"] {
        assert_eq!(press(&mut host, key, at), TranscriptInputOutcome::Consumed);
    }
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "keys:hi").is_some(), "keys reached the page");
    // Without a focused text field, `p` still opens the panel; `esc` closes it and returns.
    assert_eq!(press(&mut host, "p", at), TranscriptInputOutcome::Redraw);
    let _ = press(&mut host, "escape", at);
    let _ = press(&mut host, "escape", at);
    assert!(!host.page_focused());
}

/// Typing into a form field (focus targets beyond links need the native engine).
#[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
#[test]
fn keys_type_into_focused_page_fields_and_o_does_not_steal_them() {
    let at = Instant::now();
    let (mut host, painted) = live_page(LIVE, at);
    assert!(find(&painted, "idle").is_some(), "page painted");
    // Entering page focus focuses the button; tab moves to the field.
    focus_page_by_keyboard(&mut host, at);
    assert_eq!(press(&mut host, "tab", at), TranscriptInputOutcome::Redraw);
    let _ = run_live(&mut host, at);
    for key in ["h", "o", "p"] {
        assert_eq!(press(&mut host, key, at), TranscriptInputOutcome::Consumed);
    }
    assert!(
        host.take_page_open_requests().is_empty(),
        "o typed, not opened"
    );
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "hop").is_some(),
        "typed text shows in the field"
    );
    let _ = press(&mut host, "escape", at);
    assert!(!host.page_focused());
}

#[test]
fn messages_scripts_send_on_their_own_are_dropped_and_ticks_are_bounded() {
    let at = Instant::now();
    let auto = "Auto\n\n```page id=auto\n<p>auto</p><script>setTimeout(function () { bcode.send('auto'); }, 0); function frame() { requestAnimationFrame(frame); } requestAnimationFrame(frame);</script>\n```\n";
    let (mut host, _) = live_page(auto, at);
    let _ = host.schedule_markdown_visuals(policy(), at);
    let _ = run_live(&mut host, at);
    assert!(
        host.take_page_messages().is_empty(),
        "no user action: nothing is sent"
    );
    let notice = host.take_page_notice().unwrap_or_default();
    assert!(notice.contains("ignored"), "{notice}");
    // An animating page asks for its next tick, never sooner than the tick interval.
    let deadline = host
        .page_tick_deadline()
        .expect("an animation frame is pending");
    assert!(deadline >= at + live::MIN_TICK_INTERVAL);
    host.page_tick();
    assert!(
        host.page_tick_deadline().is_none(),
        "a running tick schedules the next"
    );
    let _ = run_live(&mut host, at);
    assert!(host.page_tick_deadline().is_some());
}

#[test]
fn page_scripts_run_only_when_configuration_allows_them() {
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences(
            "```page\n<p id=x>static</p><script>document.getElementById('x').textContent = 'scripted';</script>\n```\n",
        )[0],
        &bcode_page_models::PagePolicy::default(),
    );
    let text = |scripts: bool| {
        let worker = PageLayoutWorker::with_engine_config(
            bmux_html::HtmlEngine::simulator(),
            live::PageEngineConfig {
                scripts,
                ..live::PageEngineConfig::default()
            },
        );
        let rendering = worker
            .layout(&page, 40, true, false, &PageCancellation::default())
            .expect("layout");
        rendering
            .snapshot
            .runs
            .iter()
            .map(|run| run.text.clone())
            .collect::<String>()
    };
    assert!(text(true).contains("scripted"));
    assert!(text(false).contains("static"));
    assert!(!text(false).contains("scripted"));
}

#[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
#[test]
fn scripted_canvases_rasterize_as_islands_with_the_native_engine() {
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences(
            "```page\n<h1>Chart</h1><canvas id=c width=80 height=40></canvas><script>var g = document.getElementById('c').getContext('2d'); g.fillStyle = '#3a6'; g.fillRect(0, 0, 80, 40);</script>\n```\n",
        )[0],
        &bcode_page_models::PagePolicy::default(),
    );
    let worker = PageLayoutWorker::with_engine(bmux_html::HtmlEngine::native());
    let rendering = worker
        .layout(&page, 60, true, true, &PageCancellation::default())
        .expect("layout");
    let island = rendering
        .snapshot
        .islands
        .iter()
        .find(|island| island.kind == bmux_html::models::IslandKind::Canvas)
        .expect("a canvas island");
    let raster = rendering
        .rasters
        .get(&island.id)
        .expect("canvas rasterized");
    assert!(
        raster
            .rgba
            .chunks(4)
            .any(|pixel| pixel[1] > 0x50 && pixel[3] > 0),
        "the drawn fill is in the raster"
    );
}

/// Keyboard activation of a focused button, repeatedly (focus targets beyond links need the
/// native engine).
#[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
#[test]
fn enter_activates_the_focused_button_every_time() {
    let at = Instant::now();
    let counter = "Count\n\n```page id=count\n<h2>Quick question</h2>\n<p>Clicks: <b id=n>0</b> <button onclick=\"var n = document.getElementById('n'); n.textContent = String(Number(n.textContent) + 1);\">Add</button></p>\n<form onsubmit=\"event.preventDefault(); bcode.send({color: document.getElementById('color').value});\"><label>Color <input id=color name=color></label> <button type=submit>Send</button></form>\n```\n";
    let (mut host, painted) = live_page(counter, at);
    assert!(find(&painted, "Clicks").is_some(), "page painted");
    // Entering page focus focuses the first button.
    focus_page_by_keyboard(&mut host, at);
    let _ = run_live(&mut host, at);
    for _ in 0..3 {
        assert_eq!(
            press(&mut host, "enter", at),
            TranscriptInputOutcome::Consumed
        );
        let _ = run_live(&mut host, at);
        let _ = paint(&mut host, at, GLOW);
        // Ticks between key presses leave the page's focus alone.
        let _ = host.schedule_markdown_visuals(policy(), at);
        host.page_tick();
        let _ = run_live(&mut host, at);
        let _ = paint(&mut host, at, GLOW);
    }
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "Clicks: 3").is_some(), "three activations");
    // The next field takes typing, and enter submits its form through the bridge.
    assert_eq!(press(&mut host, "tab", at), TranscriptInputOutcome::Redraw);
    for key in ["r", "e", "d", "enter"] {
        let _ = press(&mut host, key, at);
        let _ = run_live(&mut host, at);
    }
    let messages = host.take_page_messages();
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0].1.text.contains("\"red\""),
        "{}",
        messages[0].1.text
    );
}

/// Press the left button at `from`, drag to `to` and release it there.
fn drag(host: &mut TranscriptV2Host, from: Point, to: Point, at: Instant) {
    for (kind, point) in [
        (MouseEventKind::Down(MouseButton::Left), from),
        (MouseEventKind::Drag(MouseButton::Left), to),
        (MouseEventKind::Up(MouseButton::Left), to),
    ] {
        let _ = host.handle_mouse(MouseEvent::new(kind, point), 3, None, at);
    }
}

/// Run live jobs and paint until no job is left (input waiting for a replaced layout starts
/// again once the transcript painted it).
fn settle_live(host: &mut TranscriptV2Host, at: Instant) -> Painted {
    let mut painted = paint(host, at, GLOW);
    for _ in 0..4 {
        let _ = run_live(host, at);
        painted = paint(host, at, GLOW);
    }
    painted
}

const CONTROLS: &str = "Controls\n\n```page id=controls\n<p id=out>idle</p><button id=b>Go</button><input id=r type=range min=0 max=10 value=2><p id=v>v2</p><script>document.getElementById('b').onclick = function () { document.getElementById('out').textContent = 'clicked'; }; document.getElementById('r').oninput = function (e) { document.getElementById('v').textContent = 'v' + e.target.value; };</script>\n```\n";

/// The first and last cells of the range track painted on `painted`.
fn track(painted: &Painted) -> (Point, Point) {
    let thumb = find(painted, "●").expect("a painted range track");
    let row = painted.row(thumb.y);
    let cells: Vec<char> = row.chars().collect();
    let first = cells
        .iter()
        .position(|c| matches!(c, '━' | '●' | '─'))
        .expect("track start");
    let last = cells
        .iter()
        .rposition(|c| matches!(c, '━' | '●' | '─'))
        .expect("track end");
    (
        Point::new(u16::try_from(first).unwrap(), thumb.y),
        Point::new(u16::try_from(last).unwrap(), thumb.y),
    )
}

#[test]
fn mouse_clicks_reach_handler_properties_and_ranges_follow_the_pointer_and_keys() {
    let at = Instant::now();
    let (mut host, painted) = live_page(CONTROLS, at);
    let button = find(&painted, "Go").expect("button painted");
    click(&mut host, button, at);
    assert!(
        host.page_focused(),
        "a click on a live page's control focuses it"
    );
    assert!(run_live(&mut host, at), "the click changed the page");
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "clicked").is_some(),
        "the button's onclick ran"
    );
    // A click on the track's last cell sets the largest value.
    let (start, end) = track(&painted);
    click(&mut host, end, at);
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "v10").is_some(), "click set the range");
    // The pressed range has focus: arrows adjust it.
    assert_eq!(
        press(&mut host, "left", at),
        TranscriptInputOutcome::Consumed
    );
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "v9").is_some(),
        "the arrow stepped the range"
    );
    // A drag follows the pointer to the track's first cell.
    drag(&mut host, end, start, at);
    let painted = settle_live(&mut host, at);
    assert!(find(&painted, "v0").is_some(), "the drag set the range");
    assert!(
        host.selected_text().is_none(),
        "a drag on a control selects no transcript text"
    );
}

#[test]
fn clicks_on_a_page_scrolled_partly_out_of_view_reach_the_painted_element() {
    let at = Instant::now();
    let rows: String = (1..=16)
        .map(|n| ["<p>line ", &n.to_string(), "</p>"].concat())
        .collect();
    let message = format!(
        "Tall\n\n```page id=tall\n{rows}<p id=out>idle</p><button onclick=\"document.getElementById('out').textContent = 'pressed';\">Press</button>\n```\n"
    );
    let (mut host, painted) = live_page(&message, at);
    assert!(
        find(&painted, "line 1 ").is_none() && find(&painted, "line 16").is_some(),
        "the page's top is scrolled out of view"
    );
    let button = find(&painted, "Press").expect("the button shows");
    // The clipped top of the page takes no clicks.
    let _ = host.handle_mouse(
        MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(2, 0)),
        3,
        None,
        at,
    );
    let _ = host.handle_mouse(
        MouseEvent::new(MouseEventKind::Up(MouseButton::Left), Point::new(2, 0)),
        3,
        None,
        at,
    );
    assert!(
        !host.page_focused(),
        "a click above the viewport is not the page's"
    );
    click(&mut host, button, at);
    let _ = run_live(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "pressed").is_some(),
        "the click landed on the painted button"
    );
}

#[test]
fn visible_pages_keep_ticking_and_repainting_without_focus() {
    let at = Instant::now();
    let timer = "Timer\n\n```page id=timer\n<p id=t>tick 0</p><script>var n = 0; setInterval(function () { n += 1; document.getElementById('t').textContent = 'tick ' + n; }, 20);</script>\n```\n";
    let (mut host, _) = live_page(timer, at);
    assert!(!host.page_focused());
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(30));
        let _ = host.schedule_markdown_visuals(policy(), at);
        host.page_tick();
        let _ = run_live(&mut host, at);
        let painted = paint(&mut host, at, GLOW);
        let shown = (1..20)
            .find(|n| find(&painted, &format!("tick {n}")).is_some())
            .expect("the timer repainted the page");
        seen.insert(shown);
    }
    assert!(seen.len() >= 2, "the page kept changing: {seen:?}");
    assert!(!host.page_focused());
}

// ---- streaming pages -----------------------------------------------------------------------

/// Run the started streaming-page request through the host's own worker.
fn complete_streaming_layout(host: &mut TranscriptV2Host, at: Instant) {
    let work = host.drain_visual_work();
    let [work] = work.as_slice() else {
        panic!("one started request, got {}", work.len());
    };
    let request = work.request().clone();
    let worker = host.page_layout_worker().expect("worker");
    let output = match &request.request {
        VisualSlotRequest::StreamingPage { key, page, width } => {
            match worker
                .layout_streaming(
                    key,
                    page.html.as_deref().unwrap_or_default(),
                    (*width, true, false),
                    Duration::ZERO,
                    &PageCancellation::default(),
                )
                .expect("streaming layout")
            {
                bcode_page_engine::StreamingLayout::Laid(rendering) => {
                    VisualOutput::Page(rendering)
                }
                bcode_page_engine::StreamingLayout::Superseded => VisualOutput::Superseded,
            }
        }
        VisualSlotRequest::Page { page, width } => VisualOutput::Page(
            worker
                .layout(page, *width, true, false, &PageCancellation::default())
                .expect("layout"),
        ),
        other => panic!("page request expected: {other:?}"),
    };
    let completion = VisualCompletion {
        lane: VisualLane::Page,
        request,
        result: Ok(output),
    };
    assert!(host.complete_markdown_visual(completion, at));
}

fn deliver(
    host: &mut TranscriptV2Host,
    session: SessionId,
    sequence: u64,
    kind: SessionEventKind,
    at: Instant,
) {
    let input =
        bcode_tui_transcript::window::LiveInput::Durable(Box::new(event(session, sequence, kind)));
    let _ = host.apply_live_input(input, false, at);
}

const STREAMED: [&str; 3] = [
    "Here:\n\n```page id=live title=Live\n<h1>Live head",
    "ing</h1><p>Growing text</p><script>document.body.textContent='SCRIPTED'</script>",
    "<p>More</p>\n```\n\nDone.",
];

#[test]
fn a_page_fence_streams_into_one_slot_and_converges_on_the_final_page() {
    let at = Instant::now();
    let (mut host, session) = attached_session("Intro", at);
    let worker = host.page_layout_worker().expect("worker");
    deliver(
        &mut host,
        session,
        2,
        SessionEventKind::AssistantDelta {
            text: STREAMED[0].to_owned(),
        },
        at,
    );
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "writing page").is_some(), "streaming chrome");
    assert!(host.schedule_markdown_visuals(policy(), at));
    complete_streaming_layout(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "Live head").is_some(),
        "the partial page shows"
    );
    assert!(find(&painted, "```page").is_none());
    assert_eq!(worker.streaming_documents(), 1);

    // The next update keeps the last snapshot on screen until its own layout arrives.
    deliver(
        &mut host,
        session,
        3,
        SessionEventKind::AssistantDelta {
            text: STREAMED[1].to_owned(),
        },
        at,
    );
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "Live head").is_some(),
        "no placeholder flash"
    );
    assert!(
        find(&painted, "laying out page").is_none(),
        "no placeholder flash"
    );
    assert!(host.schedule_markdown_visuals(policy(), at));
    complete_streaming_layout(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "Growing text").is_some());
    assert!(
        find(&painted, "SCRIPTED").is_none(),
        "no script runs while streaming"
    );

    // The fence closes: the complete page shows the streamed snapshot until it is laid out.
    let full = STREAMED.concat();
    deliver(
        &mut host,
        session,
        4,
        SessionEventKind::AssistantDelta {
            text: STREAMED[2].to_owned(),
        },
        at,
    );
    deliver(
        &mut host,
        session,
        5,
        SessionEventKind::AssistantMessage { text: full.clone() },
        at,
    );
    let painted = paint(&mut host, at, GLOW);
    assert!(
        find(&painted, "Growing text").is_some(),
        "handover keeps the streamed page"
    );
    assert!(
        find(&painted, "laying out page").is_none(),
        "handover keeps the streamed page"
    );
    assert!(host.schedule_markdown_visuals(policy(), at));
    assert_eq!(worker.streaming_documents(), 0, "the stream is finalized");
    complete_streaming_layout(&mut host, at);
    let streamed = paint(&mut host, at, GLOW);
    assert!(find(&streamed, "More").is_some());
    assert!(find(&streamed, "writing page").is_none());

    // The same reply delivered at once renders identically.
    let (mut direct, direct_session) = attached_session("Intro", at);
    deliver(
        &mut direct,
        direct_session,
        2,
        SessionEventKind::AssistantMessage { text: full },
        at,
    );
    let _ = paint(&mut direct, at, GLOW);
    assert!(direct.schedule_markdown_visuals(policy(), at));
    complete_streaming_layout(&mut direct, at);
    let direct = paint(&mut direct, at, GLOW);
    let rows = |painted: &Painted| {
        (REGION.y..REGION.bottom())
            .map(|y| painted.row(y))
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&streamed), rows(&direct));
}

#[test]
fn a_reply_that_ends_inside_a_fence_shows_the_static_partial_page_and_a_note() {
    let at = Instant::now();
    let (mut host, session) = attached_session("Intro", at);
    let cut = format!("{}{}", STREAMED[0], STREAMED[1]);
    deliver(
        &mut host,
        session,
        2,
        SessionEventKind::AssistantDelta { text: cut.clone() },
        at,
    );
    deliver(
        &mut host,
        session,
        3,
        SessionEventKind::AssistantMessage { text: cut },
        at,
    );
    let _ = paint(&mut host, at, GLOW);
    assert!(host.schedule_markdown_visuals(policy(), at));
    complete_streaming_layout(&mut host, at);
    let painted = paint(&mut host, at, GLOW);
    assert!(find(&painted, "Growing text").is_some());
    assert!(find(&painted, "ended before this page was finished").is_some());
    assert!(find(&painted, "SCRIPTED").is_none());
}
