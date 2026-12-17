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

#[test]
fn monitor_visual_resize_round_trip() {
    let (presentation, context) = fixture();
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
                assert!(hits.is_empty());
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
            assert!(line.contains("Running"), "{line}");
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
