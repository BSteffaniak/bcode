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
            let ready = model
                .chat
                .app
                .plugin_presentation()
                .and_then(PluginTuiPresentation::frontend_ready)
                .expect("a bundled frontend reports at once");
            tokio::time::timeout(std::time::Duration::from_secs(10), ready.wait())
                .await
                .expect("an installed frontend answers");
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
        let ready = presentation.frontend_ready().unwrap();
        let status = |title: &str| bcode_plugin_sdk::tui::PluginTuiSessionStatus {
            title: Some(title.to_owned()),
            state: bcode_plugin_sdk::tui::PluginTuiSessionState::Working,
        };
        let answer = async || {
            tokio::time::timeout(std::time::Duration::from_secs(10), ready.wait())
                .await
                .expect("the frontend answers");
            assert!(ready.take());
        };
        assert_eq!(reporter.report(&status("first")), b"");
        answer().await;
        assert_eq!(reporter.leave(), b"", "its answer was not written");
        assert_eq!(reporter.take_answer(), b"");

        assert_eq!(reporter.report(&status("second")), b"");
        answer().await;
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
