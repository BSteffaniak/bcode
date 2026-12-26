//! Behavior of screen chrome: the header row, status line placement, composer chrome, and the
//! activity line.

use bcode_tui_theme::chrome::{
    ActivityPlacement, BorderStyle, ChromeList, ChromeText, StatusPlacement, TuiChrome, Visibility,
};
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;

use super::*;
use crate::theme::definition::{ThemeCatalog, ThemeSelection};

fn app_with(edit: impl FnOnce(&mut TuiChrome)) -> BmuxApp {
    let catalog = ThemeCatalog::bundled().expect("bundled themes parse");
    let mut definition = catalog
        .resolve(&ThemeSelection::new("nord"))
        .expect("nord resolves");
    edit(&mut definition.chrome);
    let theme = crate::theme::resolved_definition_theme(
        Some(&definition),
        crate::theme::PENDING_AGENT_METADATA_ACCENT,
    );
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    app.preview_resolved_theme("screen-chrome-test", &theme);
    app.set_daemon_connection(crate::app::DaemonConnectionState::Connected);
    app
}

/// The prepared layout, transcript area, and painted rows of one frame of an app themed by
/// `edit`.
fn frame(
    edit: impl FnOnce(&mut TuiChrome),
    width: u16,
    height: u16,
) -> (FrameLayout, Rect, Vec<String>) {
    let mut app = app_with(edit);
    let area = Rect::new(0, 0, width, height);
    let layout = prepare_frame(&mut app, area).expect("layout");
    let transcript = transcript_area_for_frame(&app, area);
    let mut buffer = Buffer::empty(area);
    render(&mut app, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
    drop(app);
    let rows = (0..height)
        .map(|y| buffer.row_symbols(y).expect("row"))
        .collect();
    (layout, transcript, rows)
}

#[test]
fn a_hidden_header_gives_its_row_to_the_transcript() {
    for (header, top) in [(Visibility::Shown, 1), (Visibility::Hidden, 0)] {
        let (layout, transcript, painted) = frame(|chrome| chrome.header = header, 60, 20);
        assert_eq!(layout.body().y, top, "{header:?}");
        assert_eq!(layout.composer().bottom(), 20);
        assert_eq!(
            transcript.y,
            layout.body().y,
            "the transcript area and the painted body agree"
        );
        assert_eq!(
            painted[0].contains("bcode"),
            header.is_shown(),
            "{painted:?}"
        );
    }
}

#[test]
fn the_status_line_sits_above_or_below_the_composer() {
    let (above, _, _) = frame(|_| {}, 60, 20);
    assert_eq!(above.status().bottom(), above.composer().y);
    assert_eq!(above.composer().bottom(), 20);

    let (below, _, _) = frame(
        |chrome| chrome.status.placement = StatusPlacement::BelowComposer,
        60,
        20,
    );
    assert_eq!(below.status().y, below.composer().bottom());
    assert_eq!(below.status().bottom(), 20);
    assert_eq!(below.body().bottom(), below.composer().y);
    assert_eq!(
        below.body().height,
        above.body().height,
        "placement moves rows, it does not change the transcript's share"
    );
}

#[test]
fn the_status_line_indent_leaves_leading_columns_blank() {
    for indent in [0_u8, 2, 8] {
        let (layout, _, painted) = frame(|chrome| chrome.status.indent = indent, 60, 20);
        let status = &painted[usize::from(layout.status().y)];
        let leading = status.chars().take_while(|cell| *cell == ' ').count();
        assert_eq!(leading, usize::from(indent), "{status:?}");
    }
    // An indent wider than a tiny terminal never paints outside it.
    let (_, _, painted) = frame(|chrome| chrome.status.indent = 8, 4, 6);
    assert!(painted.iter().all(|row| row.chars().count() == 4));
}

#[test]
fn composer_chrome_draws_rules_a_prompt_and_no_title_or_controls() {
    let (layout, _, painted) = frame(
        |chrome| {
            chrome.borders.composer = Some(BorderStyle::Rules);
            chrome.composer.prompt = ChromeText::new("❯ ");
            chrome.composer.title = Visibility::Hidden;
            chrome.composer.placeholder = ChromeText::new("");
            chrome.composer.controls = Visibility::Hidden;
        },
        40,
        12,
    );
    let composer =
        &painted[usize::from(layout.composer().y)..usize::from(layout.composer().bottom())];
    assert_eq!(composer[0], "─".repeat(40));
    assert!(composer[1].starts_with("❯ "), "{composer:?}");
    assert_eq!(composer[composer.len() - 1], "─".repeat(40));
    let text = composer.join("\n");
    for absent in ["Message", "Send", "Ask Bcode"] {
        assert!(!text.contains(absent), "{absent} in {composer:?}");
    }
}

#[test]
fn hidden_composer_controls_release_the_editor_reservation() {
    let size = bmux_tui::geometry::Size::new(40, 3);
    assert!(super::super::composer_submit::trailing_exclusion(size, Visibility::Shown) > 0);
    assert_eq!(
        super::super::composer_submit::trailing_exclusion(size, Visibility::Hidden),
        0
    );
}

/// A busy frame: its layout, painted rows, the activity text and shimmer styles, and the
/// activity row.
fn busy_frame(
    edit: impl FnOnce(&mut TuiChrome),
) -> (FrameLayout, Vec<String>, (Style, Style), Line) {
    let mut app = app_with(edit);
    app.set_activity_for_test(crate::activity::ActivityState::RunningTool {
        name: "shell.run".to_owned(),
    });
    let area = Rect::new(0, 0, 60, 20);
    let layout = prepare_frame(&mut app, area).expect("layout");
    let mut buffer = Buffer::empty(area);
    render(&mut app, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
    let theme = TuiTheme::for_app(&app);
    let line = activity_line(&app, &theme, std::time::Instant::now());
    let (_, text, shimmer) = theme.activity_styles(app.presented_theme().surfaces);
    drop(app);
    let rows = (0..20)
        .map(|y| buffer.row_symbols(y).expect("row"))
        .collect();
    (layout, rows, (text, shimmer), line)
}

#[test]
fn an_activity_line_appears_above_the_composer_only_while_busy() {
    let line_activity = |chrome: &mut TuiChrome| {
        chrome.activity.placement = ActivityPlacement::Line;
        chrome.activity.spinner = ChromeText::new("✢✳");
        chrome.activity.verbs = ChromeList::new(&["Mulling"]).expect("verbs");
    };
    let (idle, _, _) = frame(line_activity, 60, 20);
    assert!(idle.activity().is_empty(), "no activity row while idle");

    let (busy, rows, _, _) = busy_frame(line_activity);
    assert_eq!(busy.activity().height, 1);
    assert_eq!(
        busy.activity().bottom(),
        busy.status().y.min(busy.composer().y)
    );
    assert_eq!(busy.body().bottom(), busy.activity().y);
    let activity = &rows[usize::from(busy.activity().y)];
    assert!(activity.starts_with("✢ Mulling… ("), "{activity:?}");
    let status = &rows[usize::from(busy.status().y)];
    assert!(
        !status.contains("tool shell.run"),
        "the status line leaves busy activity: {status:?}"
    );

    // Without its own row, activity stays the status line's first segment.
    let (status_only, rows, _, _) = busy_frame(|_| {});
    assert!(status_only.activity().is_empty());
    assert!(rows[usize::from(status_only.status().y)].contains("tool shell.run"));
}

#[test]
fn shimmer_highlights_a_bounded_window_of_the_activity_text() {
    let (_, _, (text, shimmer), line) = busy_frame(|chrome| {
        chrome.activity.placement = ActivityPlacement::Line;
        chrome.activity.verbs = ChromeList::new(&["Mulling"]).expect("verbs");
        chrome.activity.shimmer = true;
    });
    let lit = line
        .spans
        .iter()
        .filter(|span| span.style == shimmer && span.style != text)
        .count();
    assert!(lit <= SHIMMER_CELLS, "{line:?}");
}

#[test]
fn status_segments_select_and_order_the_status_line() {
    use bcode_tui_theme::chrome::{StatusSegment, StatusSegments};
    let status_row = |segments: Option<&[StatusSegment]>| {
        let mut app = app_with(|chrome| {
            if let Some(segments) = segments {
                chrome.status.segments = StatusSegments::new(segments).expect("segments");
            }
        });
        app.set_status("saved".to_owned());
        let area = Rect::new(0, 0, 100, 20);
        let layout = prepare_frame(&mut app, area).expect("layout");
        let mut buffer = Buffer::empty(area);
        render(&mut app, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        drop(app);
        buffer
            .row_symbols(layout.status().y)
            .expect("row")
            .trim_end()
            .to_owned()
    };
    let default = status_row(None);
    assert!(
        default.starts_with("ready") && default.contains("saved"),
        "{default:?}"
    );
    let reordered = status_row(Some(&[StatusSegment::Message, StatusSegment::Activity]));
    assert!(
        reordered.starts_with("saved") && reordered.ends_with("ready"),
        "{reordered:?}"
    );
    let message_only = status_row(Some(&[StatusSegment::Message]));
    assert_eq!(message_only, "saved");
    assert_eq!(status_row(Some(&[])), "");
    assert!(StatusSegments::new(&[StatusSegment::Hints, StatusSegment::Hints]).is_none());
}

#[test]
fn the_status_line_warns_of_permission_bypass_whatever_its_segments() {
    use bcode_tui_theme::chrome::{StatusSegment, StatusSegments};
    let status_row = |segments: Option<&[StatusSegment]>, bypass: bool| {
        let mut app = app_with(|chrome| {
            if let Some(segments) = segments {
                chrome.status.segments = StatusSegments::new(segments).expect("segments");
            }
        });
        if bypass {
            app.set_session_permission_mode(bcode_session_models::TurnPermissionMode::Bypass);
        }
        let area = Rect::new(0, 0, 100, 20);
        let layout = prepare_frame(&mut app, area).expect("layout");
        let mut buffer = Buffer::empty(area);
        render(&mut app, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        drop(app);
        buffer
            .row_symbols(layout.status().y)
            .expect("row")
            .trim_end()
            .to_owned()
    };
    let warning = crate::app::PERMISSION_BYPASS_INDICATOR;
    assert!(status_row(None, true).starts_with(warning));
    assert!(status_row(Some(&[StatusSegment::Hints]), true).starts_with(warning));
    assert!(status_row(Some(&[]), true).starts_with(warning));
    assert!(!status_row(None, false).contains(warning));
}

#[test]
fn finished_turns_leave_a_summary_only_when_the_theme_asks() {
    use bcode_tui_theme::chrome::{ChromeList, ChromeText};
    let finish = |edit: &dyn Fn(&mut TuiChrome)| {
        let mut app = app_with(edit);
        app.set_activity_for_test(crate::activity::ActivityState::RunningTool {
            name: "shell.run".to_owned(),
        });
        app.set_activity_for_test(crate::activity::ActivityState::Idle);
        let summaries: Vec<String> = app
            .ephemeral_notices()
            .filter(|notice| notice.source() == crate::ephemeral_notices::TURN_SUMMARY_SOURCE)
            .map(|notice| notice.text().to_owned())
            .collect();
        drop(app);
        summaries
    };
    assert_eq!(finish(&|_| {}), Vec::<String>::new());
    let summaries = finish(&|chrome| {
        chrome.turn_summary.template = ChromeText::new("{verb} for {elapsed} · done {time}");
        chrome.activity.verbs = ChromeList::new(&["Baked"]).expect("verbs");
    });
    assert_eq!(summaries.len(), 1);
    assert!(
        summaries[0].starts_with("Baked for 0s · done "),
        "{summaries:?}"
    );
}

#[test]
fn turn_summary_durations_read_in_seconds_then_minutes() {
    use std::time::Duration;
    let text = |seconds| {
        crate::app::turn_summary_text_for_test(
            "{verb} {elapsed} {time}",
            "W",
            Duration::from_secs(seconds),
            "T",
        )
    };
    assert_eq!(text(7), "W 7s T");
    assert_eq!(text(65), "W 1m 5s T");
}

#[test]
fn a_status_message_too_long_for_the_line_is_shown_shortened_not_dropped() {
    let status_row = |message: &str, width: u16| {
        let mut app = app_with(|_| {});
        app.set_status(message.to_owned());
        let area = Rect::new(0, 0, width, 20);
        let layout = prepare_frame(&mut app, area).expect("layout");
        let mut buffer = Buffer::empty(area);
        render(&mut app, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        drop(app);
        buffer
            .row_symbols(layout.status().y)
            .expect("row")
            .trim_end()
            .to_owned()
    };
    for (message, head) in [
        (
            "/loop: loops and goals need the bcode.workflow plugin, which is not enabled; \
             enable it in [plugins]",
            "/loop: loops",
        ),
        (
            "工作流插件未启用，请在插件设置中启用它然后重试这个命令",
            "工作流",
        ),
        (
            "🚀 the workflow plugin 👩‍👩‍👧 is disabled; enable it and retry 🎉",
            "🚀 the",
        ),
        (
            "multi-line\nfailure message that goes on and on and on",
            "multi-line f",
        ),
    ] {
        for width in [30_u16, 44, 60] {
            let row = status_row(message, width);
            assert!(row.contains(head), "{width}: {row:?}");
            assert!(row.ends_with('…'), "{width}: {row:?}");
            assert!(
                bmux_tui::text_width::display_width(&row) <= usize::from(width),
                "{width}: {row:?}"
            );
        }
    }
    // Widths too narrow for anything stay bounded.
    for width in 1_u16..12 {
        let row = status_row("a long failure message that cannot fit here", width);
        assert!(
            bmux_tui::text_width::display_width(&row) <= usize::from(width),
            "{width}: {row:?}"
        );
    }
}

#[test]
fn sidebar_reserves_chat_before_measuring_chrome_and_docks() {
    let mut app = app_with(|_| {});
    app.open_child_panel();
    if !app.monitor_pinned() {
        app.monitor_toggle_pin();
    }
    app.release_child_panel_focus();
    for (width, reserved) in [(89, 0), (90, 26), (100, 36), (144, 36), (200, 36), (80, 0)] {
        let area = Rect::new(2, 3, width, 30);
        let layout = prepare_frame(&mut app, area).unwrap();
        let chat = Rect::new(2, 3, width - reserved, 30);
        assert_eq!(layout.monitor, Rect::new(chat.right(), 3, reserved, 30));
        assert!(!layout.monitor_overlays_body());
        assert_eq!(layout.body, transcript_area_for_frame(&app, area));
        for row in [layout.header, layout.body, layout.status, layout.composer] {
            assert_eq!((row.x, row.width), (chat.x, chat.width));
        }
        assert_eq!(layout.composer_content, app.composer_content_area());
        let (_, dock) = layout.with_bottom_dock(2);
        let (takeover, dialog) = layout.with_takeover_dock(5);
        assert_eq!(dock.right(), chat.right());
        assert_eq!(dialog.right(), chat.right());
        assert!(takeover.workspace_strip().is_empty());
    }
}

#[test]
fn sidebar_preference_and_centered_overlays_respect_chat_bounds() {
    let area = Rect::new(2, 3, 160, 40);
    let panels = crate::main_panels::MainPanels::new();
    assert_eq!(panels.split(area).chat, area);
    panels.set_pinned(true);
    panels.set_requested_width(u16::MAX);
    assert_eq!(panels.split(area).chat.width, 64);
    panels.set_requested_width(48);
    let columns = panels.split(area);
    assert_eq!(columns.sidebar.width, 48);
    let body = columns.chat;
    assert_eq!(monitor_overlay(body, false), Rect::new(26, 16, 64, 14));
    assert_eq!(monitor_overlay(body, true), Rect::new(4, 4, 108, 38));
    for width in 0..=5 {
        for height in 0..=6 {
            let tiny = Rect::new(2, 3, width, height);
            for expanded in [false, true] {
                let panel = monitor_overlay(tiny, expanded);
                assert_eq!(panel.is_empty(), width < 3 || height < 4);
                assert!(panel.is_empty() || panel.intersection(tiny) == panel);
            }
        }
    }
}

#[test]
fn workspace_strip_abuts_composer_for_either_status_placement() {
    for placement in [
        StatusPlacement::AboveComposer,
        StatusPlacement::BelowComposer,
    ] {
        let app = app_with(|chrome| chrome.status.placement = placement);
        let chat = Rect::new(2, 3, 72, 24);
        let normal = chat_rows(&app, chat, false);
        let rows = chat_rows(&app, chat, true);
        let tiny = chat_rows(&app, Rect::new(0, 0, 72, 1), true);
        drop(app);
        assert!(normal.workspace_strip.is_empty());
        assert_eq!(
            rows.workspace_strip,
            Rect::new(2, rows.composer.y - 1, 72, 1)
        );
        assert!(rows.workspace_strip.intersection(rows.status).is_empty());
        assert_eq!(rows.composer, normal.composer);
        assert_eq!(rows.body.height + 1, normal.body.height);
        assert!(tiny.workspace_strip.is_empty());
    }
}

#[test]
fn focused_monitor_hides_composer_cursor_and_occludes_only_covered_hits() {
    let mut app = app_with(|_| {});
    app.open_child_panel();
    app.wake_cursor();
    let area = Rect::new(0, 0, 80, 30);
    let layout = prepare_frame(&mut app, area).unwrap();
    assert!(layout.monitor_overlays_body());
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    let mut paint = PaintCx::new(&mut frame);
    paint.push_hit(HitRegion::new("behind", layout.body));
    render_prepared_damage_with(&mut app, &mut paint, layout, FrameChrome::default(), |_| {
        true
    });
    assert_eq!(layout.composer_content, app.composer_content_area());
    assert!(!frame.cursor().is_some_and(|cursor| cursor.visible));
    let mut visible = frame
        .hits()
        .regions()
        .iter()
        .filter(|hit| hit.id.as_str() == "behind")
        .peekable();
    assert!(visible.peek().is_some());
    assert!(visible.all(|hit| hit.area.intersection(layout.monitor).is_empty()));
    drop(app);
}

#[test]
fn only_the_painted_text_about_background_jobs_opens_them() {
    let frame = |edit: fn(&mut TuiChrome), width: u16, queue_unavailable: bool| {
        let mut app = app_with(edit);
        app.set_activity_for_test(ActivityState::RuntimeWork {
            detail: "waiting for 建物, 2 background jobs…".to_owned(),
        });
        if queue_unavailable {
            app.set_submission_queue_unavailable();
        }
        let area = Rect::new(0, 0, width, 20);
        prepare_frame(&mut app, area).expect("layout");
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        render(&mut app, &mut PaintCx::new(&mut frame));
        let hit = frame
            .hits()
            .regions()
            .iter()
            .find(|hit| hit.id.as_str() == crate::jobs_dialog::STATUS_HIT_ID)
            .map(|hit| hit.area);
        drop(app);
        hit.map(|hit| {
            assert_eq!(hit.intersection(area), hit);
            let mut text = String::new();
            for x in hit.x..hit.right() {
                let cell = buffer
                    .get(bmux_tui::geometry::Point::new(x, hit.y))
                    .expect("cell");
                if !cell.is_wide_continuation() {
                    text.push_str(&cell.symbol);
                }
            }
            text
        })
    };
    let line: fn(&mut TuiChrome) = |chrome| {
        chrome.activity.placement = ActivityPlacement::Line;
        chrome.activity.verbs = ChromeList::new::<&str>(&[]).expect("no verbs");
        chrome.activity.shimmer = true;
    };
    let status: fn(&mut TuiChrome) = |chrome| {
        chrome.activity.placement = ActivityPlacement::Status;
        chrome.status.indent = 2;
    };

    let text = frame(status, 120, false).expect("a target");
    assert!(
        text.contains("waiting for 建物, 2 background jobs…"),
        "{text:?}"
    );
    assert!(!text.contains("  "), "nothing beside it: {text:?}");
    let text = frame(line, 120, false).expect("a target");
    assert!(
        text.starts_with("waiting for 建物, 2 background jobs…"),
        "{text:?}"
    );
    assert!(!text.ends_with(' '), "nothing beside it: {text:?}");
    for edit in [status, line] {
        for width in 1..60 {
            if let Some(text) = frame(edit, width, false) {
                assert!(text.contains("background job"), "width {width}: {text:?}");
            }
        }
    }

    // Other text in its place is no target.
    assert_eq!(frame(status, 120, true), None);
    let verb = |chrome: &mut TuiChrome| {
        chrome.activity.placement = ActivityPlacement::Line;
        chrome.activity.verbs = ChromeList::new(&["Mulling"]).expect("verbs");
    };
    assert_eq!(frame(verb, 120, false), None);
}
