//! Offline inventories: deliberately repeat model IDs across routes.

use std::collections::BTreeMap;
use std::time::Instant;

use super::{
    Access, CurrentChoice, Entry, ExecutionRoute, KeyCode, ModelChoices, ModelSwitcher, Outcome,
    Readiness, SourceKey, SourceUpdate, key, keymap, model, paint, source, type_text,
};
use super::{Buffer, Frame, PaintCx, Rect, SwitcherTheme};

fn catalog(index: usize, size: usize) -> SourceUpdate {
    let plugin_id = format!("fixture-{index:02}");
    let key = SourceKey::Provider {
        plugin_id: plugin_id.clone(),
    };
    let route = ExecutionRoute::ModelProvider {
        provider_plugin_id: plugin_id,
    };
    let entries = (0..size)
        .map(|number| {
            let id = if number + 1 == size {
                "zircon".to_owned()
            } else {
                format!("model-{number:05}")
            };
            let title = format!("{id} 模型 🧪 e\u{301}");
            Entry::new(
                key.clone(),
                model(&id, &title, route.clone(), number.is_multiple_of(2)),
                Access::Direct,
                Readiness::Confirmed,
            )
        })
        .collect();
    SourceUpdate {
        source: source(key, &format!("Source {index:02}")),
        entries,
    }
}

fn new_picker(bindings: crate::keymap::BmuxKeyMap) -> ModelSwitcher {
    ModelSwitcher::new(
        CurrentChoice {
            route: None,
            model_id: None,
            account_reference: None,
        },
        ModelChoices::default(),
        bindings,
    )
}

fn empty_picker() -> ModelSwitcher {
    new_picker(keymap())
}

#[test]
fn search_and_refresh_preserve_the_selected_route_across_duplicate_model_ids() {
    let mut picker = empty_picker();
    picker.apply(catalog(1, 128));
    picker.apply(catalog(0, 128));
    type_text(&mut picker, "zircon");
    let first = picker.active_entry().unwrap().clone();
    assert_eq!(first.model.model.model_id, "zircon");
    assert_eq!(picker.key(key(KeyCode::Down)), Outcome::Redraw);
    let selected = picker.active_entry().unwrap().clone();
    assert_eq!(selected.model.model.model_id, "zircon");
    assert_ne!(selected.model.route, first.model.route);

    // Replacement changes entry offsets while the search and selection are live.
    picker.apply(catalog(0, 32));
    assert_eq!(picker.inventory().entries().len(), 160);
    assert_eq!(picker.active_entry().unwrap().key, selected.key);
    let Outcome::Choose(choice) = picker.key(key(KeyCode::Enter)) else {
        panic!("expected a direct selection")
    };
    assert_eq!(choice.entry.model.route, selected.model.route);
    assert_eq!(choice.entry.model.model.model_id, "zircon");
}

#[test]
fn offscreen_match_survives_resize_but_not_source_removal() {
    let mut picker = empty_picker();
    picker.apply(catalog(0, 512));
    paint(&mut picker, 120, 32);
    picker.paste("zirc");
    for (width, height) in [(70, 24), (0, 0), (140, 40)] {
        let (rows, _) = paint(&mut picker, width, height);
        if width > 0 {
            assert!(rows.iter().any(|line| line.contains("zircon")));
        }
        assert_eq!(
            picker.active_entry().unwrap().model.model.model_id,
            "zircon"
        );
    }
    picker.apply(catalog(0, 0));
    assert!(!picker.active_entry().unwrap().readiness.selectable());
    assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Redraw);
}

#[test]
fn filtering_keeps_unicode_subsequences_and_description_hits() {
    let mut picker = empty_picker();
    let mut update = catalog(0, 3);
    update.entries[0].model.model.display_name = "Ωmega   模型".into();
    update.entries[1].model.model.display_name = "Tools".into();
    picker.apply(update);
    for (query, expected) in [
        ("/ωg 模", "model-00000"),
        ("tls", "model-00001"),
        ("00000 tools", "model-00000"),
    ] {
        picker.paste(query);
        assert_eq!(
            picker.active_entry().unwrap().model.model.model_id,
            expected
        );
        picker.key(key(KeyCode::Escape));
    }
}

#[test]
fn last_page_clicks_use_the_painted_slice_in_both_layouts() {
    let mut picker = empty_picker();
    picker.apply(catalog(0, 512));
    for _ in 0..2 {
        picker.key(key(KeyCode::End));
        let (rows, theme) = paint(&mut picker, 140, 40);
        assert!(rows.iter().any(|row| row.contains("512 choices")));
        let y = super::row_of(&rows, "model-00510");
        let x = u16::try_from(rows[usize::from(y)].find("model-00510").unwrap()).unwrap();
        // An intervening key must not rebase an already painted pointer target.
        picker.key(key(KeyCode::Home));
        assert_eq!(picker.mouse(&super::click(x, y), &theme), Outcome::Redraw);
        assert_eq!(
            picker.active_entry().unwrap().model.model.model_id,
            "model-00510"
        );
        picker.key(key(KeyCode::Down));
        assert_eq!(
            picker.active_entry().unwrap().model.model.model_id,
            "zircon"
        );
        picker.key(key(KeyCode::Tab));
    }
}

#[derive(Default)]
struct Samples(BTreeMap<&'static str, Vec<u128>>);

impl Samples {
    fn time<T>(&mut self, phase: &'static str, operation: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = operation();
        let elapsed = start.elapsed().as_nanos();
        self.0.entry(phase).or_default().push(elapsed);
        result
    }

    fn draw(&mut self, phase: &'static str, picker: &mut ModelSwitcher, theme: &SwitcherTheme) {
        let area = Rect::new(0, 0, 120, 32);
        let mut buffer = Buffer::empty(area);
        {
            let mut frame = Frame::new(&mut buffer);
            self.time(phase, || {
                picker.paint(theme, area, &mut PaintCx::new(&mut frame));
            });
        }
        std::hint::black_box(&buffer);
    }

    fn report(self, sources: usize, entries: usize) {
        for (phase, mut times) in self.0 {
            times.sort_unstable();
            let n = times.len();
            let percentile = |p: usize| times[(n * p).div_ceil(100) - 1];
            eprintln!(
                "model_picker sources={sources} entries={entries} phase={phase} n={n} p50_ns={} p95_ns={}",
                percentile(50),
                percentile(95)
            );
        }
    }
}

/// Run separately in release mode with --ignored --nocapture --test-threads=1.
/// Excludes fixture generation, keymap/theme setup, buffer allocation and terminal I/O.
#[test]
#[ignore = "offline timing probe; compare distributions, not wall-clock assertions"]
fn offline_picker_latency() {
    let theme = SwitcherTheme::from_presented(&crate::render::semantic_state_theme());
    for (sources, size) in [(1, 64), (1, 4096), (8, 512)] {
        let mut samples = Samples::default();
        for _ in 0..20 {
            let updates: Vec<_> = (0..sources).map(|index| catalog(index, size)).collect();
            let bindings = keymap();
            let mut picker = samples.time("construct", || new_picker(bindings));
            samples.time("apply_all", || {
                for update in updates {
                    picker.apply(update);
                }
            });
            assert_eq!(picker.inventory().entries().len(), sources * size);
            samples.draw("first_paint", &mut picker, &theme);
            samples.draw("repeat_paint", &mut picker, &theme);
            let moved = samples.time("navigate", || picker.key(key(KeyCode::PageDown)));
            assert_eq!(moved, Outcome::Redraw);
            samples.draw("navigate_paint", &mut picker, &theme);
            for (phase, ch) in [("broad_search", 'm'), ("no_match", 'q')] {
                let outcome = samples.time(phase, || picker.key(key(KeyCode::Char(ch))));
                assert_eq!(outcome, Outcome::Redraw);
            }
            assert!(picker.active_entry().is_none());
            samples.time("clear", || picker.key(key(KeyCode::Escape)));
            samples.time("paste_search", || picker.paste("zircon"));
            assert_eq!(
                picker.active_entry().unwrap().model.model.model_id,
                "zircon"
            );
            samples.draw("filtered_paint", &mut picker, &theme);
            let replacement = catalog(0, size);
            samples.time("filtered_refresh", || picker.apply(replacement));
            assert_eq!(
                picker.active_entry().unwrap().model.model.model_id,
                "zircon"
            );
        }
        samples.report(sources, sources * size);
    }
}
