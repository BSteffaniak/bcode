//! Deterministic state, paint and committed interaction tests; no provider or subprocess.
use super::*;
use bmux_tui::{buffer::Buffer, frame::Frame, geometry::Point, paint::PaintCx};

fn paint(app: &App, width: u16, height: u16) -> (Buffer, bmux_tui::hit::HitMap) {
    app.size.set((width, height));
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
    let mut frame = Frame::new(&mut buffer);
    let tree = app.tree();
    let layout = tree.layout(
        Constraints::tight(Size::new(width, height)),
        &mut LayoutCx::new(),
    );
    tree.paint(&layout, &mut PaintCx::new(&mut frame));
    app.layout.replace(Some(layout));
    let hits = frame.hits().clone();
    drop(frame);
    (buffer, hits)
}

#[tokio::test]
async fn analysis_counts_render_real_units_and_reject_stale_operations() {
    use bcode_recap::diagnostics::Phase;
    let mut app = App::new(TuiOptions::default());
    app.active = Some(Active {
        id: 42,
        cancel: Cancellation::default(),
        started: Instant::now(),
        stage: Some(Stage::Analysis),
        cancelling: false,
        task: tokio::spawn(async {}),
    });
    for (phase, label) in [
        (Phase::Analysis, "Analysis"),
        (Phase::Writing, "Writing"),
        (Phase::Audit, "Audit"),
        (Phase::Repair, "Repair"),
    ] {
        for (completed, total, expected) in [
            (3, Some(12), "3 / 12 work units completed"),
            (4, None, "4 work units completed · total not yet known"),
            (0, Some(0), "0 / 0 work units completed"),
            (13, Some(12), "13 / 12 work units completed"),
        ] {
            let stage = Stage::AnalysisProgress {
                phase,
                completed,
                total,
            };
            app.update(RuntimeEvent::Message(Message::Progress(42, stage)))
                .unwrap();
            app.update(RuntimeEvent::Message(Message::Progress(41, Stage::Storage)))
                .unwrap();
            assert_eq!(app.active.as_ref().unwrap().stage, Some(stage));
            let (buffer, _) = paint(&app, 120, 40);
            let visible: String = buffer
                .cells()
                .iter()
                .map(|cell| cell.symbol.as_str())
                .collect();
            assert!(visible.contains(label));
            assert!(visible.contains(expected));
            assert!(!visible.contains('%'));
        }
    }
    app.update(RuntimeEvent::Message(Message::Progress(42, Stage::Storage)))
        .unwrap();
    let (buffer, _) = paint(&app, 120, 40);
    let visible: String = buffer
        .cells()
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect();
    assert!(visible.contains("Validate & save"));
    assert!(!visible.contains("work units completed"));
}

#[test]
fn retained_reader_cache_reuses_measurement_and_replaces_resize_entries() {
    use bmux_tui::{component::Component, text::Line};
    use bmux_tui_components::text_view::TextViewComponent;
    let lines = vec![Line::raw(
        "日本語 👩‍💻 e\u{301} long reader paragraph ".repeat(1000),
    )];
    let scroll = Cell::new(ScrollViewState::default());
    let view = TextViewComponent::new("reader", &lines, &scroll);
    let mut cache = reader::ReaderLayout::default();
    let constraints = Constraints::tight(Size::new(60, 12));
    let mut first = LayoutCx::new();
    let original = cache.resolve(&view, 1, constraints, &mut first);
    assert!(first.measured_nodes() > 0);
    let mut reused = LayoutCx::new();
    let again = cache.resolve(&view, 1, constraints, &mut reused);
    assert_eq!(reused.measured_nodes(), 0);
    assert_eq!(original.size, again.size);
    for width in [0, 1, 2, 20, 80, 120, 40] {
        let mut cx = LayoutCx::new();
        let constraints = Constraints::tight(Size::new(width, 12));
        let cached = cache.resolve(&view, 1, constraints, &mut cx);
        let direct = view.layout(constraints, &mut LayoutCx::new());
        assert_eq!(cached.size, direct.size);
        assert_eq!(cache.entries(), 1);
    }
    let mut changed = LayoutCx::new();
    cache.resolve(&view, 2, constraints, &mut changed);
    assert!(changed.measured_nodes() > 0);
    assert_eq!(cache.entries(), 1);
}

fn long_reader() -> App {
    use bcode_recap::contracts::{GenerationIntent, Section, Source};
    let mut app = App::new(TuiOptions::default());
    app.document = Some(RecapDocument {
        schema_version: 1,
        id: "long-reader".into(),
        revision: 1,
        title: "Long reader".into(),
        source: Source {
            context: bcode_recap::source_context::SourceContext::default(),
            id: "source".into(),
            title: "Source".into(),
            url: None,
            duration_ms: 7_200_000,
        },
        intent: GenerationIntent::default(),
        transcript: vec![],
        evidence: vec![],
        assets: vec![],
        sections: (0..300)
            .map(|index| Section {
                id: format!("chapter-{index}"),
                title: format!("Chapter {index} 日本語 👩‍💻"),
                blocks: vec![],
            })
            .collect(),
    });
    app.screen = Screen::Reader;
    app.rebuild_reader();
    app
}

#[test]
fn selected_chapter_is_in_window_after_navigation_and_resize() {
    let mut app = long_reader();
    for size in [(120, 40), (80, 30), (40, 20), (20, 8), (0, 0)] {
        app.size.set(size);
        for index in [0, 8, 129, 299, 12] {
            app.select_chapter(index);
            let (start, end) = app.chapter_window();
            assert!((start..end).contains(&app.chapter));
            assert_eq!(app.chapter, index);
        }
    }
    app.size.set((120, 40));
    app.select_chapter(299);
    app.action("next-section");
    assert_eq!(app.chapter, 299);
    app.action("previous-section");
    assert_eq!(app.chapter, 298);
    app.action("chapter-prev");
    let (start, end) = app.chapter_window();
    assert!((start..end).contains(&app.chapter));
    app.drawer = true;
    for (width, height) in [(120, 40), (40, 20), (34, 13), (80, 30), (120, 40)] {
        let (buffer, hits) = paint(&app, width, height);
        let selected = hits
            .regions()
            .iter()
            .find(|hit| hit.id.as_str() == format!("chapter-{}", app.chapter))
            .unwrap_or_else(|| {
                panic!("selected chapter lost its visible hit region at {width}x{height}")
            });
        assert!(selected.visible);
        assert!(selected.area.width > 0 && selected.area.height > 0);
        assert!(selected.area.x.saturating_add(selected.area.width) <= width);
        assert!(selected.area.y.saturating_add(selected.area.height) <= height);
        let mut painted = String::new();
        for y in selected.area.y..selected.area.y + selected.area.height {
            for x in selected.area.x..selected.area.x + selected.area.width {
                if let Some(cell) = buffer.get(bmux_tui::geometry::Point::new(x, y)) {
                    painted.push_str(&cell.symbol);
                }
            }
        }
        assert!(
            painted.contains("Chapter"),
            "selected chapter hit must contain its visible label"
        );
        if width < 112 {
            assert!(
                !hits
                    .regions()
                    .iter()
                    .any(|hit| hit.id.as_str() == "export-path.input"),
                "collapsed contents must replace the export form, not register hidden inputs"
            );
        }
    }
}

#[test]
fn failure_details_remain_painted_after_home_and_resize() {
    let mut app = App::new(TuiOptions::default());
    app.install_outcome(Err(
        "HTTP 403 Forbidden · No model request was made. · diagnostic operation-test".into(),
    ));
    assert_eq!(app.screen, Screen::Diagnostics);
    for (width, height) in [(120, 40), (40, 20)] {
        let (buffer, _) = paint(&app, width, height);
        let visible: String = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert!(visible.contains("HTTP 403 Forbidden"));
        assert!(visible.contains("No model request was made."));
    }
    app.action("home");
    assert_eq!(app.screen, Screen::Home);
    app.action("diagnostics");
    assert_eq!(app.screen, Screen::Diagnostics);
    assert_ne!(app.failure_lines, [] as [bmux_tui::text::Line; 0]);
}

#[test]
fn old_preview_completion_is_rejected_after_navigation() {
    let mut app = App::new(TuiOptions::default());
    app.preview_generation = 2;
    app.update(RuntimeEvent::Message(Message::Preview(
        1,
        Box::new(Err("stale".into())),
    )))
    .unwrap();
    assert!(!app.status.contains("stale"));
    assert!(app.preview.is_none());
}

#[test]
fn text_rows_inherit_opaque_semantic_surfaces() {
    let app = App::new(TuiOptions::default());
    let (buffer, _) = paint(&app, 120, 36);
    for cell in buffer
        .cells()
        .iter()
        .filter(|cell| !cell.symbol.trim().is_empty())
    {
        assert!(
            cell.style.bg.is_some(),
            "visible glyph lost its semantic surface: {:?}",
            cell.symbol
        );
    }
}

#[test]
fn model_failure_guidance_is_actionable_without_inventing_a_provider_cause() {
    let error = application::Error::Engine(bcode_recap::engine::EngineError::Composition(
        bcode_recap::composition::CompositionError::Model(
            bcode_recap::model::ModelError::ExecutionFailed,
        ),
    ));
    let message = operation_error(&error);
    assert!(message.contains("not confirmed"));
    assert!(message.contains("No automatic retry"));
    assert!(message.contains("profile"));
}

#[test]
fn launch_is_local_and_never_admits_a_model() {
    let app = App::new(TuiOptions::default());
    assert!(app.active.is_none());
    assert!(app.document.is_none());
    assert_eq!(app.sequence, 0);
    assert!(app.options.model_config.is_none());
}

#[test]
fn empty_generate_is_validation_not_an_effect() {
    let mut app = App::new(TuiOptions::default());
    let update = app.action("generate");
    assert!(update.commands.is_empty());
    assert!(update.subscriptions.is_empty());
    assert!(app.active.is_none());
    assert!(app.status.contains("source") || app.status.contains("video"));
}

#[test]
fn stale_completion_cannot_replace_reader_or_status() {
    let mut app = App::new(TuiOptions::default());
    let before = app.status.clone();
    app.update(RuntimeEvent::Message(Message::Settled(
        99,
        Box::new(Err("stale failure".into())),
    )))
    .unwrap();
    assert_eq!(app.status, before);
    assert_eq!(app.screen, Screen::Home);
}

#[test]
fn every_hit_is_visible_and_confined_at_tiny_and_unicode_widths() {
    for (width, height) in [
        (0, 0),
        (1, 1),
        (12, 5),
        (33, 12),
        (34, 13),
        (60, 24),
        (90, 32),
        (140, 42),
    ] {
        let app = App::new(TuiOptions {
            source: Some("/video/日本語 👩🏽‍💻 e\u{301}.mp4".into()),
            ..TuiOptions::default()
        });
        let (_, hits) = paint(&app, width, height);
        for region in hits.regions() {
            assert!(region.area.right() <= width);
            assert!(region.area.bottom() <= height);
            assert!(!region.area.is_empty());
        }
    }
}

#[test]
fn home_uses_layered_editorial_surfaces_and_real_source_control() {
    let app = App::new(TuiOptions::default());
    let (buffer, hits) = paint(&app, 120, 34);
    assert!(
        hits.regions()
            .iter()
            .any(|r| r.id.as_str() == "source.input")
    );
    assert!(hits.regions().iter().any(|r| r.id.as_str() == "generate"));
    assert!(
        !hits
            .regions()
            .iter()
            .any(|r| matches!(r.id.as_str(), "config.input" | "profile.input"))
    );
    assert!(hits.regions().iter().any(|r| r.id.as_str() == "settings"));
    let backgrounds: std::collections::BTreeSet<_> = buffer
        .cells()
        .iter()
        .map(|c| format!("{:?}", c.style.bg))
        .collect();
    assert!(backgrounds.len() >= 2);
    assert!(buffer.get(Point::new(0, 0)).is_some());
}

#[test]
fn options_and_library_are_reachable_without_inference() {
    let mut app = App::new(TuiOptions::default());
    app.action("options");
    let (_, hits) = paint(&app, 80, 30);
    assert!(
        hits.regions()
            .iter()
            .any(|r| r.id.as_str() == "transcript.input")
    );
    app.action("chapters");
    let (_, hits) = paint(&app, 80, 30);
    assert!(
        !hits
            .regions()
            .iter()
            .any(|r| r.id.as_str() == "source.input")
    );
    assert!(app.active.is_none());
}

#[test]
fn settings_escape_closes_without_quitting_and_discovery_never_invents_readiness() {
    let mut app = App::new(TuiOptions::default());
    assert!(app.connection_summary().contains("Discovering"));
    app.action("settings");
    let (_, hits) = paint(&app, 100, 40);
    assert!(
        hits.regions()
            .iter()
            .any(|region| region.id.as_str() == "settings.connections")
    );
    assert!(
        hits.regions()
            .iter()
            .any(|region| region.id.as_str() == "settings.models")
    );
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
        KeyCode::Escape,
    )));
    assert!(!app.settings_state.open);
    assert!(!app.quitting);
    assert_eq!(app.focused, 0);
}

#[test]
fn stale_discovery_cannot_replace_selection_or_status() {
    let mut app = App::new(TuiOptions::default());
    app.settings_state.generation = 2;
    let before = app.settings_state.status.clone();
    app.update(RuntimeEvent::Message(Message::Discovered(
        1,
        Box::new(Err("obsolete".into())),
    )))
    .unwrap();
    assert_eq!(app.settings_state.status, before);
    assert!(app.settings_state.discovery.is_none());
}

#[test]
fn source_enter_validates_in_place_instead_of_inserting_a_newline() {
    let mut app = App::new(TuiOptions::default());
    let (_, hits) = paint(&app, 100, 32);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
        KeyCode::Enter,
    )));
    assert!(app.status.contains("video"));
    assert!(app.active.is_none());
    assert_eq!(app.text(0), "");
}

#[test]
fn settings_search_filters_real_dropdown_options_and_keeps_custom_entries() {
    use crate::connections::{Connection, Discovery, Model, Selection};
    let mut app = App::new(TuiOptions::default());
    app.settings_state.discovery = Some(Discovery {
        connections: vec![Connection {
            label: "Local studio".into(),
            selection: Selection::default(),
        }],
        models: vec![
            Model {
                id: "vision".into(),
                provider: None,
                label: "Vision model".into(),
                images: true,
            },
            Model {
                id: "text".into(),
                provider: None,
                label: "Text only".into(),
                images: false,
            },
        ],
        selected: Selection::default(),
    });
    app.rebuild_choices();
    assert_eq!(app.settings_state.model_options.len(), 3);
    assert_eq!(app.settings_state.connection_options.len(), 2);
    *app.fields[6].borrow_mut() = TextInputState::new(TextEditBuffer::from_text("missing"));
    app.rebuild_choices();
    assert_eq!(app.settings_state.connection_options.len(), 1);
    assert_eq!(app.settings_state.connection_options[0].id, "custom");
    assert_eq!(app.settings_state.model_options[0].id, "default");
    assert_eq!(app.settings_state.model_options[1].id, "custom");
}

#[test]
fn settings_keyboard_tab_opens_real_connection_dropdown() {
    let mut app = App::new(TuiOptions::default());
    app.rebuild_choices();
    app.action("settings");
    let (_, hits) = paint(&app, 120, 40);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    assert_eq!(
        app.router.focused().map(bmux_tui::hit::HitId::as_str),
        Some("settings.search.input")
    );
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(KeyCode::Tab)));
    let (_, hits) = paint(&app, 120, 40);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    assert_eq!(
        app.router.focused().map(bmux_tui::hit::HitId::as_str),
        Some("settings.connections")
    );
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
        KeyCode::Enter,
    )));
    assert!(app.settings_state.open);
    assert!(app.settings_state.connection.get().is_open());
}

#[test]
fn reader_title_stays_visible_after_narrow_resize() {
    use bcode_recap::contracts::{GenerationIntent, Section, Source};
    let mut app = App::new(TuiOptions::default());
    app.document = Some(RecapDocument {
        schema_version: 1,
        id: "field-notes".into(),
        revision: 1,
        title: "Unicode field notes".into(),
        source: Source {
            context: bcode_recap::source_context::SourceContext::default(),
            id: "video".into(),
            title: "Video".into(),
            url: None,
            duration_ms: 1000,
        },
        intent: GenerationIntent::default(),
        transcript: vec![],
        evidence: vec![],
        assets: vec![],
        sections: vec![Section {
            id: "chapter".into(),
            title: "日本語 motion".into(),
            blocks: vec![],
        }],
    });
    app.screen = Screen::Reader;
    app.status = "Exported unicode-field-notes.html · HTML is ready to open".into();
    app.rebuild_reader();
    for (width, height) in [(120, 40), (40, 20), (120, 40)] {
        let (buffer, _) = paint(&app, width, height);
        let visible: String = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert!(
            visible.contains("Unicode field notes"),
            "reader title missing at {width}x{height}"
        );
    }
}

#[test]
fn settings_viewport_uses_allocated_width_without_horizontal_reveal_drift() {
    let mut app = App::new(TuiOptions::default());
    app.action("settings");
    for (width, height) in [(120, 40), (80, 30), (40, 20)] {
        let (_, hits) = paint(&app, width, height);
        commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
        let (buffer, _) = paint(&app, width, height);
        assert_eq!(app.settings_state.scroll.get().horizontal_offset(), 0);
        let visible: String = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert!(
            visible.contains("YOUR CONNECTION"),
            "settings heading clipped at {width}x{height}"
        );
        assert!(
            visible.contains("MODEL"),
            "model label clipped at {width}x{height}"
        );
    }
}

#[test]
fn cli_model_overrides_saved_preferences_but_settings_can_change_selection() {
    use crate::connections::Selection;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selection.json");
    crate::connections::save_preferences(
        &path,
        &Selection {
            profile: Some("saved".into()),
            model: Some("saved-model".into()),
            ..Selection::default()
        },
    )
    .unwrap();
    let mut app = App::new(TuiOptions {
        profile: Some("cli".into()),
        model: Some("cli-model".into()),
        ..TuiOptions::default()
    });
    let explicit = Selection {
        profile: app.options.profile.clone(),
        model: app.options.model.clone(),
        ..Selection::default()
    };
    app.apply_selection(crate::connections::effective_selection_from(&explicit, &path).unwrap());
    assert_eq!(app.options.profile.as_deref(), Some("cli"));
    assert_eq!(app.options.model.as_deref(), Some("cli-model"));
    app.apply_selection(Selection {
        profile: Some("interactive".into()),
        ..Selection::default()
    });
    assert_eq!(app.options.profile.as_deref(), Some("interactive"));
    assert!(app.options.model.is_none());
}

#[test]
fn committed_source_and_options_focus_accept_unicode_without_shortcut_collisions() {
    let mut app = App::new(TuiOptions::default());
    let (_, hits) = paint(&app, 120, 36);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    assert_eq!(
        app.router.focused().map(bmux_tui::hit::HitId::as_str),
        Some("source.input")
    );
    for character in "日本語 🌱 café".chars() {
        app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
            KeyCode::Char(character),
        )));
        let (_, hits) = paint(&app, 120, 36);
        commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    }
    assert_eq!(app.text(0), "日本語 🌱 café");
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(KeyCode::F(4))));
    let (_, hits) = paint(&app, 120, 36);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    for character in "captions.vtt".chars() {
        app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
            KeyCode::Char(character),
        )));
    }
    assert_eq!(app.text(1), "captions.vtt");
    app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(KeyCode::Tab)));
    let (_, hits) = paint(&app, 120, 36);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    for character in "Compare motion".chars() {
        app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
            KeyCode::Char(character),
        )));
    }
    assert_eq!(app.text(2), "Compare motion");
}

fn quit_keys() -> [bmux_keyboard::KeyStroke; 3] {
    use bmux_keyboard::{KeyStroke, Modifiers};
    [
        KeyStroke::simple(KeyCode::F(10)),
        KeyStroke {
            key: KeyCode::Char('c'),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        },
        KeyStroke {
            key: KeyCode::Char('q'),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        },
    ]
}

#[test]
fn quit_shortcuts_are_global_in_editors_buttons_and_tiny_viewports() {
    use bmux_tui_runtime::Lifecycle;
    for key in quit_keys() {
        for (width, height) in [(120, 40), (40, 18), (1, 1), (0, 0)] {
            for target in ["source.input", "config.input", "generate", "theme"] {
                let mut app = App::new(TuiOptions::default());
                let (_, hits) = paint(&app, width, height);
                app.router.commit_scene(hits, None);
                app.focused = FIELDS
                    .iter()
                    .position(|id| *id == target)
                    .unwrap_or(usize::MAX);
                let _ = app
                    .router
                    .set_focused(&bmux_tui::focus::FocusId::new(target));
                let update = app.terminal(&Event::Key(key));
                assert_eq!(update.lifecycle, Lifecycle::Exit);
                assert!(app.quitting);
                assert_eq!(app.text(0), "");
            }
        }
    }
}

#[tokio::test]
async fn every_operation_writes_its_own_report() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = App::new(TuiOptions {
        store: directory.path().join("store"),
        diagnostic_report: Some(directory.path().join("report.json")),
        ..TuiOptions::default()
    });
    let reports =
        ["report.json", "report-1.json", "report-2.json"].map(|name| directory.path().join(name));
    for (index, report) in reports.iter().enumerate() {
        let _ = app.admit(Request::Export {
            id: "missing".into(),
            options: crate::cli::OutputOptions::default(),
        });
        app.active.take().unwrap().task.await.unwrap();
        assert!(report.is_file(), "{}", report.display());
        let written = reports.iter().filter(|report| report.exists()).count();
        assert_eq!(written, index + 1);
    }
}

#[tokio::test]
async fn quit_shortcuts_cancel_active_work_and_wait_for_settlement() {
    use bmux_tui_runtime::Lifecycle;
    for key in quit_keys() {
        let mut app = App::new(TuiOptions::default());
        let cancel = Cancellation::default();
        app.active = Some(Active {
            id: 17,
            cancel: cancel.clone(),
            started: Instant::now(),
            stage: Some(Stage::Composition),
            cancelling: false,
            task: tokio::spawn(async {}),
        });
        let update = app.terminal(&Event::Key(key));
        assert_ne!(update.lifecycle, Lifecycle::Exit);
        assert!(cancel.is_cancelled());
        assert!(app.active.as_ref().unwrap().cancelling);
        let active = app.active.as_mut().unwrap();
        (&mut active.task).await.unwrap();
        let settled = app
            .update(RuntimeEvent::Message(Message::Settled(
                17,
                Box::new(Err("cancelled".into())),
            )))
            .unwrap();
        assert_eq!(settled.lifecycle, Lifecycle::Exit);
        assert!(app.active.is_none());
    }
}

#[test]
fn duration_approval_is_actionable_and_cancel_does_not_start_work() {
    let mut app = App::new(TuiOptions::default());
    let mut request = crate::cli::Create::defaults_for_form();
    request.source = "https://www.youtube.com/watch?v=lXUZvyajciY".into();
    app.install_outcome(Ok(Outcome::DurationApproval(
        application::DurationApproval {
            request: Box::new(request),
            actual_seconds: 8768,
            limit_seconds: 7200,
        },
    )));
    assert!(app.active.is_none());
    let (buffer, hits) = paint(&app, 100, 30);
    let text: String = buffer
        .cells()
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect();
    assert!(text.contains("2h 26m 8s"));
    assert!(
        hits.regions()
            .iter()
            .any(|hit| hit.id.as_str() == "approve-duration")
    );
    assert!(
        hits.regions()
            .iter()
            .any(|hit| hit.id.as_str() == "decline-duration")
    );
    let _ = app.action("decline-duration");
    assert!(app.duration_approval.is_none());
    assert!(app.active.is_none());
}

#[test]
fn duration_approval_retains_exact_request_and_changes_only_duration() {
    let options = TuiOptions::default();
    let request = options.create_request(
        "https://www.youtube.com/watch?v=lXUZvyajciY".into(),
        None,
        Some("mechanism".into()),
        Depth::Detailed,
    );
    let bytes = request.budget.max_video_bytes;
    let calls = request.detailed_max_model_calls;
    let approved = application::DurationApproval {
        request: Box::new(request),
        actual_seconds: 8768,
        limit_seconds: 7200,
    }
    .approve();
    assert_eq!(approved.budget.max_duration_seconds, 8768);
    assert_eq!(approved.budget.max_video_bytes, bytes);
    assert_eq!(approved.detailed_max_model_calls, calls);
    assert_eq!(approved.focus.as_deref(), Some("mechanism"));
    assert_eq!(approved.depth, Depth::Detailed);
    assert_eq!(
        options
            .create_request("another".into(), None, None, Depth::Detailed)
            .budget
            .max_duration_seconds,
        0
    );
}

#[tokio::test]
async fn keyboard_duration_approval_starts_only_the_explicitly_accepted_request() {
    let mut app = App::new(TuiOptions::default());
    let mut request = crate::cli::Create::defaults_for_form();
    request.source = "https://www.youtube.com/watch?v=lXUZvyajciY".into();
    request.model.model_config = "/nonexistent/recap-test-config.toml".into();
    app.install_outcome(Ok(Outcome::DurationApproval(
        application::DurationApproval {
            request: Box::new(request),
            actual_seconds: 8768,
            limit_seconds: 7200,
        },
    )));
    let (_, hits) = paint(&app, 80, 28);
    commit_app(&mut app, &hits, &bmux_tui::focus::FocusTrap::new());
    let _ = app
        .router
        .set_focused(&bmux_tui::focus::FocusId::new("approve-duration"));
    let _ = app.terminal(&Event::Key(bmux_keyboard::KeyStroke::simple(
        KeyCode::Enter,
    )));
    assert!(app.duration_approval.is_none());
    assert!(app.active.is_some());
    let active = app.active.take().unwrap();
    active.cancel.cancel();
    active.task.await.unwrap();
}

#[tokio::test]
async fn live_output_is_opt_in_scrollable_and_diagnostics_remain_content_free() {
    use bcode_recap::{
        activity::{Activity, ActivitySink},
        diagnostics::Observer,
    };
    let mut app = App::new(TuiOptions::default());
    app.active = Some(Active {
        id: 42,
        cancel: Cancellation::default(),
        started: Instant::now(),
        stage: Some(Stage::Writing),
        cancelling: false,
        task: tokio::spawn(async {}),
    });
    app.activity.emit(Activity::Started {
        id: 7,
        label: "Chapter writing".into(),
    });
    app.activity.emit(Activity::Text {
        id: 7,
        text: "Private provisional source-bearing text".into(),
    });
    let visible = |app: &mut App| {
        let (buffer, _) = paint(app, 100, 32);
        buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
    };
    assert!(!visible(&mut app).contains("Private provisional"));
    app.action("live-detail");
    assert!(visible(&mut app).contains("Private provisional"));
    let report = bcode_recap::diagnostics::Operation::new("test".into());
    report.activity(Activity::Text {
        id: 7,
        text: "Private provisional source-bearing text".into(),
    });
    assert!(
        !serde_json::to_string(&report.report())
            .unwrap()
            .contains("Private provisional")
    );
}
