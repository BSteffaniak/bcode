//! Offline inventories: deliberately repeat model IDs across routes.

use super::{
    Access, CurrentChoice, Entry, ExecutionRoute, KeyCode, ModelChoices, ModelSwitcher, Outcome,
    Readiness, SourceKey, SourceUpdate, key, keymap, model, paint, source, type_text,
};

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
                model(&id, &title, route.clone(), number % 2 == 0),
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

fn empty_picker() -> ModelSwitcher {
    ModelSwitcher::new(
        CurrentChoice {
            route: None,
            model_id: None,
            account_reference: None,
        },
        ModelChoices::default(),
        keymap(),
    )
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
    assert!(picker.active_entry().is_none());
    assert_eq!(picker.key(key(KeyCode::Enter)), Outcome::Ignored);
}
