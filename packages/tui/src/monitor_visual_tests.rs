//! Inspect the painted monitor with `cargo test -p bcode_tui --lib monitor_visual_tests -- --nocapture`.

use super::*;
use crate::monitor_presentation::{
    MonitorAction, MonitorContext, MonitorPresentation, MonitorRow, MonitorStyles,
    paint_with_context, raised_surface,
};
use bcode_session_models::{SessionActivityCoverage, SessionActivityState as State};
use bmux_tui::paint::PaintCx;
use uuid::Uuid;

const TITLE: &str = "部署 👩‍💻 e\u{301}";

fn fixture() -> (MonitorPresentation, MonitorContext) {
    let root = SessionId(Uuid::from_u128(1));
    let coordinator = SessionId(Uuid::from_u128(2));
    let worker = SessionId(Uuid::from_u128(3));
    let row = |session_id, title: &str, states| MonitorRow {
        session_id,
        title: title.to_owned(),
        parent_id: Some(root),
        detached: false,
        depth: 1,
        ancestor_continuations: vec![],
        last_sibling: false,
        expanded: false,
        states,
        evidence: None,
        age: "3s".to_owned(),
    };
    let rows = vec![
        MonitorRow {
            expanded: true,
            ..row(coordinator, "Coordinator", vec![State::Idle])
        },
        MonitorRow {
            parent_id: Some(coordinator),
            depth: 2,
            ancestor_continuations: vec![true],
            last_sibling: true,
            ..row(worker, TITLE, vec![State::Running, State::InputWait])
        },
        row(SessionId(Uuid::from_u128(4)), "Retry", vec![State::Queued]),
        row(SessionId(Uuid::from_u128(5)), "Lint", vec![State::Failed]),
        MonitorRow {
            last_sibling: true,
            ..row(
                SessionId(Uuid::from_u128(6)),
                "文档🌍".repeat(20).as_str(),
                vec![State::Unknown],
            )
        },
    ];
    let presentation = MonitorPresentation {
        parent_title: "Release".to_owned(),
        overview: "Partial · 1 running · 1 waiting · 1 failed".to_owned(),
        freshness: "3s ago".to_owned(),
        selected: Some(1),
        details: Some(rows[1].clone()),
        rows,
        coverage: Some(SessionActivityCoverage::Partial),
        error: None,
        load_more: true,
        footer: "Enter open · Esc close".to_owned(),
    };
    let context = MonitorContext {
        current_session: Some(root),
        waiting: BTreeMap::from([(worker, 1)]),
        ..Default::default()
    };
    (presentation, context)
}

fn styles(app: &BmuxApp) -> MonitorStyles {
    let theme = render::TuiTheme::for_app(app);
    MonitorStyles {
        text: theme.text,
        muted: theme.muted,
        border: theme.border,
        focused: theme.focused,
        raised: raised_surface(theme.raised, app.presented_theme().canvas, theme.text),
        selection: theme.selection,
        info: theme.info,
        warning: theme.warning,
        error: theme.error,
    }
}

const CHILDREN: u16 = 27;

fn settled_monitor() -> (BmuxApp, Vec<SessionSummary>) {
    use bcode_session_models::{SessionActivity, SessionActivityPage, SessionChildPage};

    let root = SessionId(Uuid::from_u128(1));
    let mut app = BmuxApp::new_with_history(Some(root), &[], &[]);
    disable_theme_transition(&mut app);
    let keymap = crate::keymap::BmuxKeyMap::from_config(&bcode_config::BcodeConfig::default().tui);
    app.set_effective_keymap(keymap.shared_registry());
    let children: Vec<_> = (1..=CHILDREN)
        .map(|n| {
            let mut child = session_summary(SessionId(Uuid::from_u128(u128::from(n) + 1)));
            child.parent_id = Some(root);
            child.name = Some(format!("Worker {n:02}"));
            child.explicit_name.clone_from(&child.name);
            child
        })
        .collect();
    app.apply_monitor_children(
        root,
        &SessionChildPage {
            children: children.clone(),
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    app.apply_child_activity(Ok(SessionActivityPage {
        own: SessionActivity {
            session_id: root,
            parent_id: None,
            states: vec![State::Idle],
            evidence: None,
        },
        descendants: children
            .iter()
            .map(|child| SessionActivity {
                session_id: child.id,
                parent_id: Some(root),
                states: vec![State::Settled],
                evidence: None,
            })
            .collect(),
        next_after: None,
        coverage: SessionActivityCoverage::Complete,
        observed_at_ms: crate::time_format::unix_time_millis(std::time::SystemTime::now()),
        issues: vec![],
    }));
    app.open_child_panel();
    (app, children)
}

fn painted_thumb(buffer: &Buffer, panel: Rect, visible: u16) -> u16 {
    // Inspect the painted column, not a second scrollbar constructed from expected state.
    let symbol = |x, y| buffer.get(Point::new(x, y)).unwrap().symbol.as_str();
    let rows = panel.y..panel.bottom();
    let is_thumb = |x, y| matches!(symbol(x, y), "┃" | "█");
    let x = (panel.x..panel.right())
        .find(|&x| rows.clone().any(|y| is_thumb(x, y)))
        .expect("overflowing monitor has a visible thumb");
    let track: Vec<_> = rows
        .filter(|&y| is_thumb(x, y) || symbol(x, y) == "│")
        .collect();
    let thumb: Vec<_> = track.iter().copied().filter(|&y| is_thumb(x, y)).collect();
    let length = u16::try_from(thumb.len()).unwrap();
    let extent = u16::try_from(track.len()).unwrap();
    assert_eq!(thumb.last().unwrap() - thumb[0] + 1, length);
    assert!(length < extent);
    // Allow a cell for rounding and the activity group heading.
    assert!(
        length.abs_diff(extent * visible / CHILDREN) <= 1,
        "{length}/{extent} for {visible} visible children"
    );
    thumb[0]
}

#[test]
fn settled_children_scroll_through_the_rendered_monitor() {
    for height in [24, 40] {
        let (mut app, children) = settled_monitor();
        let mut previous = None;
        for (index, selected) in children.iter().enumerate() {
            if index > 0 {
                app.move_monitor_selection(true);
            }
            if index != 0 && index != children.len() / 2 && index != children.len() - 1 {
                continue;
            }
            assert_eq!(app.selected_monitor_session(), Some(selected.id));
            let mut buffer = Buffer::empty(Rect::new(0, 0, 140, height));
            let mut frame = Frame::new(&mut buffer);
            render::render(&mut app, &mut PaintCx::new(&mut frame));
            let text = rendered_text(frame.buffer());
            println!("\n140×{height} · child {}/{CHILDREN}\n{text}", index + 1);
            assert!(!text.contains("Unverified"));
            assert!(!text.to_ascii_lowercase().contains("unbound"));
            let regions = frame.hits().regions();
            let panel = regions
                .iter()
                .find(|r| r.id.as_str() == "child-monitor-panel")
                .unwrap()
                .area;
            let mut visible = BTreeMap::new();
            for region in regions {
                let Some(MonitorAction::Select(id)) = MonitorAction::from_key(region.id.as_str())
                else {
                    continue;
                };
                let rect = region.area;
                assert!(!rect.is_empty());
                assert_eq!(rect.intersection(panel), rect);
                let point = Point::new(rect.x + rect.width / 2, rect.y);
                assert_eq!(frame.hits().hit_test(point).unwrap().id(), &region.id);
                let child = children.iter().find(|child| child.id == id).unwrap();
                let line = frame.buffer().row_symbols(rect.y).unwrap();
                assert!(
                    line.contains(child.display_title()) && line.contains('✓'),
                    "{line}"
                );
                assert!(visible.insert(id, rect.y).is_none());
            }
            assert!(visible.contains_key(&selected.id));
            assert!(visible.len() > 8, "only {} visible children", visible.len());
            if visible.len() == children.len() {
                assert!(!text.contains('┃'), "no scrollbar when all rows fit");
                continue;
            }
            let top = painted_thumb(frame.buffer(), panel, u16::try_from(visible.len()).unwrap());
            assert!(
                previous.is_none_or(|old| old < top),
                "thumb did not advance: {previous:?} → {top}"
            );
            previous = Some(top);
        }
    }
}

#[test]
fn monitor_visual_resize_round_trip() {
    let (presentation, mut context) = fixture();
    context.tree = true;
    context.overlay = true;
    context.expanded = true;
    let selected = presentation.details.as_ref().unwrap().session_id;
    let mut app = BmuxApp::new_with_history(context.current_session, &[], &[]);
    disable_theme_transition(&mut app);
    for name in ["terminal-native", "bcode-dark", "bcode-light"] {
        assert!(app.apply_theme(name));
        let palette = styles(&app);
        let mut original = None;
        for (width, height) in [
            (132, 18),
            (38, 16),
            (8, 5),
            (1, 1),
            (0, 4),
            (40, 0),
            (132, 18),
        ] {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            let hits = paint_with_context(
                &presentation,
                &context,
                area,
                true,
                palette,
                &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            );
            let text = rendered_text(&buffer);
            println!(
                "\n{name} {width}×{height} · surface {:?} · selection {:?}\n{text}",
                palette.raised.bg, palette.selection.bg
            );
            for hit in &hits {
                assert!(!hit.rect.is_empty());
                assert_eq!(hit.rect.intersection(area), hit.rect);
            }
            if area.is_empty() {
                assert_eq!(hits, []);
                continue;
            }
            assert!(!text.contains('�'));
            for line in text.lines() {
                assert!(bmux_tui::text::Line::from(line).width() <= usize::from(width));
            }
            if width < 38 {
                continue;
            }
            let border = buffer.get(Point::new(0, 0)).unwrap();
            assert_eq!(border.style.bg, palette.raised.bg);
            assert_ne!(border.style.bg, app.presented_theme().canvas.bg);
            let row = hits
                .iter()
                .find(|hit| hit.action == MonitorAction::Select(selected))
                .expect("selected worker remains visible")
                .rect;
            let line = buffer.row_symbols(row.y).unwrap();
            assert!(line.contains(TITLE), "{line}");
            assert!(line.contains('●') && line.contains('◇'), "{line}");
            if width == 132 {
                for label in ["Idle", "Queued", "Failed", "Unverified", "input"] {
                    assert!(text.contains(label), "missing {label}");
                }
                assert!(text.matches(TITLE).count() >= 2, "tree and details");
                let snapshot = (text, hits);
                if let Some(first) = &original {
                    assert_eq!(first, &snapshot);
                } else {
                    original = Some(snapshot);
                }
            }
        }
    }
}

#[test]
fn compact_monitor_keeps_titles_and_routes_only_visible_controls() {
    let (mut presentation, mut context) = fixture();
    let palette = styles(&BmuxApp::new_with_history(
        context.current_session,
        &[],
        &[],
    ));
    let selected = presentation.rows[1].session_id;
    presentation.rows[1].depth = 900;
    presentation.rows[1].ancestor_continuations = vec![true; 4];
    context.pinned = true;
    context.searching = true;
    context.filter = "部署".into();
    for (overlay, focused, title) in [
        (false, false, "○ Sessions"),
        (false, true, "● Sessions"),
        (true, true, "● Switch session"),
    ] {
        context.overlay = overlay;
        context.tree = !overlay;
        context.groups = if overlay {
            vec![(0, "▾ Running (5)".into()), (5, "▸ Idle (4)".into())]
        } else {
            vec![]
        };
        for width in [26, 32, 44, 132] {
            let area = Rect::new(3, 2, width, 16);
            let mut buffer = Buffer::empty(Rect::new(0, 0, area.right() + 1, area.bottom() + 1));
            let hits = paint_with_context(
                &presentation,
                &context,
                area,
                focused,
                palette,
                &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            );
            let text = rendered_text(&buffer);
            assert!(text.contains(title), "{text}");
            assert!(text.contains("Search  部署▏"));
            assert_eq!(text.matches(TITLE).count(), 1);
            assert!(!text.contains("Partial") && !text.contains("Enter open"));
            assert!(!text.contains(&selected.to_string()));
            let hit = |action| hits.iter().find(|hit| hit.action == action).unwrap().rect;
            let row = hit(MonitorAction::Select(selected));
            assert!(buffer.row_symbols(row.y).unwrap().contains(TITLE));
            let close = hit(MonitorAction::Close);
            assert_eq!(
                buffer
                    .get(Point::new(close.x + 1, close.y))
                    .unwrap()
                    .symbol
                    .as_str(),
                "×"
            );
            assert!(
                buffer
                    .row_symbols(hit(MonitorAction::LoadMore).y)
                    .unwrap()
                    .contains("Load more")
            );
            for region in &hits {
                assert_eq!(MonitorAction::from_key(&region.key()), Some(region.action));
                assert_eq!(region.rect.intersection(area), region.rect);
            }
            if overlay {
                assert_eq!(text.matches("Running").count(), 1);
                assert!(hit(MonitorAction::Group(0)).y < row.y);
                assert!(hit(MonitorAction::Group(1)).y > row.y);
            } else {
                let toggle = hit(MonitorAction::ToggleExpansion(selected));
                assert_eq!(toggle.intersection(row), toggle);
                assert_eq!(
                    buffer
                        .get(Point::new(toggle.x, toggle.y))
                        .unwrap()
                        .symbol
                        .as_str(),
                    "▸"
                );
            }
        }
    }
}

#[test]
fn tiny_sidebar_never_registers_an_invisible_close() {
    let (presentation, context) = fixture();
    let palette = styles(&BmuxApp::new_with_history(
        context.current_session,
        &[],
        &[],
    ));
    for width in 1..=8 {
        for height in 1..=4 {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            let hits = paint_with_context(
                &presentation,
                &context,
                area,
                true,
                palette,
                &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            );
            let close = hits.iter().find(|hit| hit.action == MonitorAction::Close);
            assert_eq!(close.is_some(), height > 1 && width >= 3);
            if let Some(hit) = close {
                assert_eq!(
                    buffer
                        .get(Point::new(hit.rect.x + 1, hit.rect.y))
                        .unwrap()
                        .symbol
                        .as_str(),
                    "×"
                );
            }
        }
    }
}
