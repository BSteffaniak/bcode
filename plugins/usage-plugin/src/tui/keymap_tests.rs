use super::{Dashboard, keymap_actions};
use bcode_plugin_sdk::tui::keymap::{KeymapRegistry, controls::resolve_registry};
use bcode_plugin_sdk::tui::{PluginTuiAction, PluginTuiHost, PluginTuiHostError, PluginTuiSurface};
use bmux_keyboard::{KeyCode, KeyStroke, parse_key_stroke};
use bmux_tui::event::Event;
use std::collections::BTreeMap;

#[derive(Default)]
struct Clipboard(std::sync::Mutex<Vec<String>>);

struct Host(KeymapRegistry, Clipboard);

fn host(registry: KeymapRegistry) -> Host {
    Host(registry, Clipboard::default())
}

impl PluginTuiHost for Host {
    fn spawn(&self, _: bcode_plugin_sdk::tui::PluginTask) {}
    fn spawn_blocking(&self, _: Box<dyn FnOnce() + Send + 'static>) {}
    fn request_redraw(&self) {}
    fn copy_text(&self, text: String) -> Result<(), PluginTuiHostError> {
        self.1.0.lock().unwrap().push(text);
        Ok(())
    }
    fn keymap_action(&self, scope: &str, key: KeyStroke) -> Option<String> {
        self.0.action_for_key(scope, key).map(str::to_owned)
    }
    fn keymap_is_overridden(&self, scope: &str, key: KeyStroke) -> bool {
        self.0.is_overridden_key(scope, key)
    }
    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.0
            .keys_for_action(scope, action)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn literal_input_and_explicit_unbind_are_distinct() {
    use bcode_plugin_sdk::tui::keymap::controls::{ControlAction, ControlInput, LiteralText};
    let host = host(
        resolve_registry(
            keymap_actions(),
            BTreeMap::from([(
                "usage-model-picker".into(),
                BTreeMap::from([("z".into(), String::new())]),
            )]),
        )
        .unwrap(),
    );
    assert_eq!(
        ControlInput::from_host(
            &host as &dyn PluginTuiHost,
            "usage-model-picker",
            parse_key_stroke("z").unwrap(),
            ControlAction::TEXT,
            true
        ),
        ControlInput::Ignored
    );
    assert_eq!(
        ControlInput::from_host(
            &host as &dyn PluginTuiHost,
            "usage-model-picker",
            KeyStroke::simple(KeyCode::Char('λ')),
            ControlAction::TEXT,
            true
        ),
        ControlInput::Text(LiteralText('λ'))
    );
}

#[test]
fn remapping_and_unbinding_do_not_reach_generic_controls() {
    let host = host(
        resolve_registry(
            keymap_actions(),
            BTreeMap::from([(
                "usage".into(),
                BTreeMap::from([
                    ("ctrl+x".into(), "bcode.usage.close".into()),
                    ("d".into(), String::new()),
                ]),
            )]),
        )
        .unwrap(),
    );
    let mut surface = Dashboard::new(None);
    surface.prepare_keymap(&host);
    assert!(surface.shortcuts.contains("ctrl+x Close"));
    surface.handle_event(&Event::Key(parse_key_stroke("d").unwrap()), &host);
    assert!(!surface.details);
    assert!(!matches!(
        surface.handle_event(&Event::Key(parse_key_stroke("q").unwrap()), &host),
        PluginTuiAction::Close { .. }
    ));
    assert!(matches!(
        surface.handle_event(&Event::Key(parse_key_stroke("ctrl+x").unwrap()), &host),
        PluginTuiAction::Close { .. }
    ));
}

#[test]
fn copying_says_what_the_clipboard_holds() {
    use bcode_session_models::{SessionId, SessionTokenUsage, SessionUsageEntry};
    use bcode_usage_models::{
        USAGE_VERSION, UsageModel, UsageModelRow, UsageReport, UsageRequestRow, UsageTotals,
    };
    use bmux_tui::{buffer::Buffer, frame::Frame, geometry::Rect, paint::PaintCx};

    let host = host(resolve_registry(keymap_actions(), BTreeMap::new()).unwrap());
    let empty = UsageReport {
        revision: 1,
        version: USAGE_VERSION,
        totals: UsageTotals::default(),
        models: Vec::new(),
        buckets: Vec::new(),
        requests: Vec::new(),
        next_after: None,
        coverage: "whole range".into(),
    };
    let summary = UsageReport {
        models: vec![UsageModelRow {
            model: UsageModel {
                provider: Some("p".into()),
                model: Some("m".into()),
            },
            totals: UsageTotals {
                requests: 9,
                ..UsageTotals::default()
            },
        }],
        ..empty.clone()
    };
    let request = |ordinal: u64| UsageRequestRow {
        ordinal,
        session_id: SessionId::new(),
        entry: SessionUsageEntry {
            key: format!("request-{ordinal}"),
            first_observed_at_ms: 1,
            usage: SessionTokenUsage::default(),
            evidence: None,
        },
    };
    let page = UsageReport {
        requests: vec![request(1), request(2)],
        ..summary.clone()
    };
    for (report, key, status, copied) in [
        (
            &summary,
            "x",
            "Copied 1 model row as CSV, including coverage",
            Some("\"p\",\"m\",9,"),
        ),
        (
            &summary,
            "j",
            "Copied this summary, including coverage",
            Some("\"requests\": 9"),
        ),
        (
            &page,
            "x",
            "Copied 2 request rows as CSV, including coverage",
            Some("\"request-2\""),
        ),
        (
            &page,
            "j",
            "Copied this report page, including coverage",
            Some("request-2"),
        ),
        (&empty, "x", "Nothing copied: this report has no rows", None),
    ] {
        let mut dashboard = Dashboard::new(None);
        dashboard.receive_report(report.clone());
        dashboard.handle_event(&Event::Key(parse_key_stroke(key).unwrap()), &host);
        let copies = std::mem::take(&mut *host.1.0.lock().unwrap());
        match copied {
            Some(part) => assert!(copies[0].contains(part), "{copies:?}"),
            None => assert!(copies.is_empty(), "{copies:?}"),
        }
        for (width, height) in [(100, 20), (12, 3), (1, 1), (0, 0)] {
            let area = Rect::new(0, 0, width, height);
            let mut buffer = Buffer::empty(area);
            dashboard.render(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
            let drawn = buffer
                .cells()
                .iter()
                .skip(usize::from(width))
                .take(usize::from(width))
                .map(|cell| cell.symbol.as_str())
                .collect::<String>();
            assert!(status.starts_with(drawn.trim_end()), "{width}: {drawn:?}");
            assert!(width < 100 || drawn.trim_end() == status, "{drawn:?}");
        }
    }
}
