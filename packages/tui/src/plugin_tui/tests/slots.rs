use super::*;

/// The presentation of the hello plugin with its frontend bundled or installed.
async fn hello(installed: bool, root: &std::path::Path) -> PluginTuiPresentation {
    let presentation = if installed {
        install_hello(root, &["backend", "frontend"]);
        load_in_roots(&[root], Vec::new()).await
    } else {
        load_in_roots(&[], vec![static_hello()]).await
    };
    assert_eq!(presentation.left_out_frontends(), []);
    assert_eq!(
        deployed(&presentation),
        BTreeMap::from([(HELLO.to_owned(), installed)])
    );
    presentation
}

/// Wait until an installed frontend answered.
async fn answered(presentation: &PluginTuiPresentation) {
    let ready = presentation
        .frontend_ready()
        .expect("a bundled frontend answers at once");
    tokio::time::timeout(std::time::Duration::from_secs(10), ready.wait())
        .await
        .expect("an installed frontend answers");
    let _ = ready.take();
}

mod composer_contributors {
    use super::super::super::composer::ComposerActivationState;
    use super::*;
    use crate::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel, review_test_model};
    use crate::status_report::tests::{Listener, frame};
    use bcode_plugin_sdk::composer::{ComposerDocument, ComposerTextRange};
    use bmux_tui::terminal::Terminal;
    use bmux_tui_runtime::Program as _;

    fn document(revision: u64, text: &str) -> ComposerDocument {
        ComposerDocument {
            document_id: "draft".to_owned(),
            revision,
            text: text.to_owned(),
            cursor: text.len(),
            selection: None,
        }
    }

    async fn activation(
        presentation: &PluginTuiPresentation,
        document: &ComposerDocument,
    ) -> ComposerActivationState {
        loop {
            match presentation.activate_composer(document) {
                ComposerActivationState::Pending => answered(presentation).await,
                state => return state,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_contributor_takes_its_text_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let presentation = hello(installed, root.path()).await;
            let ComposerActivationState::Active(route, active) =
                activation(&presentation, &document(0, "%he")).await
            else {
                panic!("a greeting is completed (installed: {installed})");
            };
            assert_eq!(route.plugin_id, HELLO);
            assert_eq!(route.contribution.id, "greetings");
            assert_eq!(active.query, "he");
            assert_eq!(active.range, ComposerTextRange { start: 0, end: 3 });
            // The contributor that asked to continue is asked alone, with the same answer.
            let next = document(1, "%hey");
            loop {
                match presentation.reactivate_composer(&route, &next) {
                    ComposerActivationState::Pending => answered(&presentation).await,
                    ComposerActivationState::Active(again, active) => {
                        assert_eq!((again, active.query.as_str()), (route, "hey"));
                        break;
                    }
                    ComposerActivationState::None => panic!("the same word goes on"),
                }
            }
            assert_eq!(
                activation(&presentation, &document(2, "ordinary")).await,
                ComposerActivationState::None
            );
            // A selection excludes completion, and nothing is asked about it.
            let mut selected = document(3, "%he");
            selected.selection = Some(ComposerTextRange { start: 0, end: 3 });
            assert_eq!(
                presentation.activate_composer(&selected),
                ComposerActivationState::None
            );
            drop(presentation);
        }
    }

    fn type_key(model: &mut BcodeRuntimeModel, key: &str) {
        let stroke = bmux_keyboard::parse_key_stroke(key).unwrap();
        model
            .update(bmux_tui_runtime::RuntimeEvent::Terminal(
                bmux_tui::event::Event::Key(stroke),
            ))
            .unwrap();
    }

    fn ready(model: &mut BcodeRuntimeModel) {
        model
            .update(bmux_tui_runtime::RuntimeEvent::Message(
                BcodeRuntimeMessage::FrontendReady,
            ))
            .unwrap();
    }

    /// The program keeps going while an installed frontend looks at the text, and takes up its
    /// answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn typing_starts_the_search_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let presentation = Arc::new(hello(installed, root.path()).await);
            let mut model = review_test_model(bcode_session_models::SessionId::new(), &[]);
            let (runtime, handle) = bmux_tui_runtime::Runtime::new(
                review_test_model(bcode_session_models::SessionId::new(), &[]),
                bmux_tui_runtime::HeadlessPresenter::default(),
                bmux_tui_runtime::RuntimeConfig::default(),
            );
            model.runtime_handle = Some(handle);
            // A search names the directory that the draft is for.
            model.settings = crate::chat_loop::TuiRuntimeSettings::bootstrap(
                root.path().canonicalize().unwrap(),
                &[],
            );
            model
                .chat
                .app
                .set_plugin_presentation(Arc::clone(&presentation));
            let mut listener = Listener::default();
            let mut terminal =
                Terminal::new(&mut listener, bmux_tui::geometry::Rect::new(0, 0, 80, 24));
            frame(&mut model, &mut terminal);
            for key in ["%", "h", "e"] {
                type_key(&mut model, key);
                frame(&mut model, &mut terminal);
            }
            assert_eq!(model.chat.app.composer().text(), "%he");
            // The field is looked at with the update after the one that drew it.
            frame(&mut model, &mut terminal);
            while !model.loop_state.composer_interaction.visible() {
                assert!(installed, "a bundled contributor answers at once");
                answered(&presentation).await;
                ready(&mut model);
            }
            // The list stays while the next text is looked at, and closes when no contributor
            // takes it.
            type_key(&mut model, "y");
            assert!(model.loop_state.composer_interaction.visible());
            frame(&mut model, &mut terminal);
            type_key(&mut model, "space");
            frame(&mut model, &mut terminal);
            frame(&mut model, &mut terminal);
            while model.loop_state.composer_interaction.visible() {
                assert!(installed, "a bundled contributor answers at once");
                answered(&presentation).await;
                ready(&mut model);
            }
            assert_eq!(model.chat.app.composer().text(), "%hey ");
            drop(terminal);
            drop(model);
            drop(runtime);
            drop(presentation);
        }
    }
}

mod status {
    use super::*;
    use crate::activity::ActivityState;
    use crate::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel, review_test_model};
    use crate::status_report::tests::{Listener, frame, permission};
    use bmux_tui::terminal::Terminal;
    use bmux_tui_runtime::Program as _;

    /// What the hello plugin reported in `output`.
    fn reports(output: &str) -> Vec<String> {
        output
            .split("\x1b]7770;hello;")
            .skip(1)
            .map(|rest| rest.split_once('\x07').expect("a complete report").0)
            .map(str::to_owned)
            .collect()
    }

    /// Run the program until something is reported. Only an installed frontend has to be
    /// waited for, and the program is told when it answered.
    async fn next_reports(
        model: &mut BcodeRuntimeModel,
        terminal: &mut Terminal<&mut Listener>,
    ) -> Vec<String> {
        let mut reported = reports(&frame(model, terminal));
        while reported.is_empty() {
            let presentation = model.chat.app.shared_plugin_presentation().unwrap();
            answered(&presentation).await;
            drop(presentation);
            model
                .update(bmux_tui_runtime::RuntimeEvent::Message(
                    BcodeRuntimeMessage::FrontendReady,
                ))
                .expect("update");
            reported = reports(&frame(model, terminal));
        }
        reported
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_status_is_reported_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let presentation = Arc::new(hello(installed, root.path()).await);
            assert_eq!(presentation.status_reporters().len(), 1);
            let mut listener = Listener::default();
            let mut terminal =
                Terminal::new(&mut listener, bmux_tui::geometry::Rect::new(0, 0, 80, 24));
            let mut model = review_test_model(bcode_session_models::SessionId::new(), &[]);
            model
                .chat
                .app
                .set_plugin_presentation(Arc::clone(&presentation));
            assert_eq!(next_reports(&mut model, &mut terminal).await, ["idle;"]);
            assert_eq!(reports(&frame(&mut model, &mut terminal)), [""; 0]);

            model
                .chat
                .app
                .set_activity_for_test(ActivityState::PreparingModelRequest);
            assert_eq!(next_reports(&mut model, &mut terminal).await, ["working;"]);

            model
                .chat
                .app
                .set_pending_permission_views(vec![permission()]);
            assert_eq!(
                next_reports(&mut model, &mut terminal).await,
                ["waiting;Approval needed: shell.run"]
            );

            // The last frame takes the report back without asking the frontend, also when the
            // answer to a newer status is on its way.
            model.chat.app.set_pending_permission_views(Vec::new());
            model.exit_requested = true;
            assert_eq!(reports(&frame(&mut model, &mut terminal)), ["left;"]);
            drop(terminal);
            drop(model);
            drop(presentation);
        }
    }

    /// A session that leaves before the frontend answered was never shown, and a late answer
    /// would stay in the terminal for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_after_leaving_is_not_written() {
        let root = tempfile::tempdir().unwrap();
        let presentation = hello(true, root.path()).await;
        let [reporter] = presentation.status_reporters().try_into().ok().unwrap();
        let status = |title: &str| bcode_plugin_sdk::tui::PluginTuiSessionStatus {
            title: Some(title.to_owned()),
            state: bcode_plugin_sdk::tui::PluginTuiSessionState::Working,
        };
        assert_eq!(reporter.report(&status("first")), b"");
        answered(&presentation).await;
        assert_eq!(reporter.leave(), b"", "its answer was not written");
        assert_eq!(reporter.take_answer(), b"");

        assert_eq!(reporter.report(&status("second")), b"");
        answered(&presentation).await;
        assert_eq!(
            reports(&String::from_utf8(reporter.take_answer()).unwrap()),
            ["working;"]
        );
        assert_eq!(
            reports(&String::from_utf8(reporter.leave()).unwrap()),
            ["left;"]
        );
        assert_eq!(reporter.leave(), b"");
        drop(presentation);
    }
}
