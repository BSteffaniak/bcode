use super::*;

/// The presentation of the hello plugin with its frontend bundled or installed.
pub(super) async fn hello(installed: bool, root: &std::path::Path) -> PluginTuiPresentation {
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
pub(super) async fn answered(presentation: &PluginTuiPresentation) {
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

mod interactions {
    use super::*;
    use crate::interactive_surface::{
        InteractiveSurfaceRequest, InteractiveSurfaceState, test_owner,
    };
    use crate::root_program::{
        BcodeRuntimeMessage, BcodeRuntimeModel, bcode_runtime_presenter, review_test_model,
    };
    use bcode_tool::{InteractionControlId, InteractionInput, InteractionValue};
    use bmux_tui::terminal::Terminal;
    use bmux_tui_runtime::{Presenter as _, Program as _};

    /// The program with a question of the hello plugin.
    struct Form {
        model: BcodeRuntimeModel,
        terminal: Terminal<&'static mut std::io::Sink>,
        presentation: Arc<PluginTuiPresentation>,
        now: std::time::Instant,
        installed: bool,
    }

    impl Form {
        async fn new(installed: bool, root: &std::path::Path) -> Self {
            let presentation = Arc::new(hello(installed, root).await);
            let mut model = review_test_model(bcode_session_models::SessionId::new(), &[]);
            let mut config = model.chat.app.tui_config().clone();
            config.interactions.placement = bcode_config::TuiInteractionPlacement::Pinned;
            model.chat.app.apply_tui_config(config);
            model
                .chat
                .app
                .set_plugin_presentation(Arc::clone(&presentation));
            let now = std::time::Instant::now();
            model.transcript_host_mut_for_test().set_scripted_now(now);
            Self {
                model,
                terminal: Terminal::new(
                    Box::leak(Box::new(std::io::sink())),
                    bmux_tui::geometry::Rect::new(0, 0, 80, 24),
                ),
                presentation,
                now,
                installed,
            }
        }

        /// Present `surface` until the user could read what it asks.
        async fn show(&mut self, surface: InteractiveSurfaceState) {
            self.model
                .loop_state
                .open_interactive_surface_for_test(surface);
            self.until(|form| form.shows("Name:")).await;
            assert!(!self.model.loop_state.interactive_surface_takes_keys());
            self.read();
            assert!(self.model.loop_state.interactive_surface_takes_keys());
        }

        /// Let the time pass that the user needs to read what is shown.
        fn read(&mut self) {
            self.now += std::time::Duration::from_secs(60);
            self.model
                .transcript_host_mut_for_test()
                .set_scripted_now(self.now);
            self.frame();
        }

        fn update(&mut self, message: BcodeRuntimeMessage) {
            self.model
                .update(bmux_tui_runtime::RuntimeEvent::Message(message))
                .expect("update");
        }

        fn key(&mut self, key: &str) {
            self.model
                .update(bmux_tui_runtime::RuntimeEvent::Terminal(
                    bmux_tui::event::Event::Key(bmux_keyboard::parse_key_stroke(key).unwrap()),
                ))
                .expect("update");
        }

        fn frame(&mut self) {
            self.update(BcodeRuntimeMessage::TelemetryFlushDue);
            let report = bcode_runtime_presenter(&mut self.terminal)
                .present(&mut self.model)
                .expect("frame");
            let _ = self.model.presentation_committed(report);
        }

        fn shows(&self, text: &str) -> bool {
            self.terminal.retained_buffer().is_some_and(|buffer| {
                let cells = buffer
                    .cells()
                    .iter()
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>();
                cells.contains(text)
            })
        }

        /// Present frames until `done`. Only an installed frontend has to be waited for, and the
        /// program is told when it answered.
        async fn until(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
            loop {
                self.frame();
                if done(self) {
                    return;
                }
                assert!(self.installed, "a bundled frontend answers at once");
                answered(&self.presentation).await;
                self.update(BcodeRuntimeMessage::FrontendReady);
            }
        }

        /// The next input that the owner of the durable interaction is handed.
        async fn handed_over(
            &mut self,
            owner: &mut test_owner::DurableOwner,
        ) -> bcode_plugin_sdk::interaction_application::DurableInteractionInput {
            let mut input = None;
            self.until(|_| {
                input = owner.input();
                input.is_some()
            })
            .await;
            input.expect("handed over")
        }

        async fn open_durable(&mut self) -> test_owner::DurableOwner {
            let view = test_owner::view(
                HELLO,
                "example.hello.name",
                serde_json::json!({ "name": "" }),
            );
            let renderer = self
                .presentation
                .open_canonical_interaction(&view)
                .await
                .expect("the plugin presents its interaction");
            let (surface, owner) = test_owner::open(renderer, view, self.model.settings.keymap());
            self.show(surface).await;
            owner
        }
    }

    fn named(name: &str) -> InteractionInput {
        InteractionInput::Change {
            control_id: InteractionControlId::new("name"),
            value: InteractionValue::String(name.to_owned()),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_durable_interaction_is_answered_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut form = Form::new(installed, root.path()).await;
            let mut owner = form.open_durable().await;

            // Typing shows at once, also a row that was not there, and reaches the owner.
            form.key("a");
            form.until(|form| form.shows("Hello a!")).await;
            let first = form.handed_over(&mut owner).await;
            assert_eq!(first.input, named("a"));
            // What is typed while the owner records it stays one input.
            for key in ["b", "c"] {
                form.key(key);
            }
            form.until(|form| form.shows("Hello abc!")).await;
            assert_eq!(owner.input(), None);
            owner.record(first, serde_json::json!({ "name": "a" }));
            let second = form.handed_over(&mut owner).await;
            assert_eq!(second.input, named("abc"));
            assert!(form.shows("Hello abc!"));

            // The owner's state replaces what is shown, below input it does not know yet.
            form.key("enter");
            owner.record(second, serde_json::json!({ "name": "xyz" }));
            let last = form.handed_over(&mut owner).await;
            assert_eq!(last.input, InteractionInput::Submit);
            form.until(|form| form.shows("Hello xyz!")).await;
            assert!(form.model.loop_state.has_interactive_surface());
            assert_eq!(
                form.model.loop_state.latched_surface_outcome_for_test(),
                None
            );
            drop(form);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_is_answered_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut form = Form::new(installed, root.path()).await;
            let surface = InteractiveSurfaceState::open_request_with_presentation(
                &form.presentation,
                &InteractiveSurfaceRequest::new("question", "hello-name", "{}"),
                form.model.settings.keymap(),
            )
            .await
            .expect("the plugin presents its form");
            form.show(surface).await;
            form.key("a");
            form.until(|form| form.shows("Hello a!")).await;
            // A key the form has no use for is the program's.
            form.key("ctrl+p");
            form.until(|form| form.model.loop_state.foreground().is_some())
                .await;
            form.key("escape");
            form.until(|form| form.model.loop_state.foreground().is_none())
                .await;
            // The palette covered the form, so it has to be read again.
            form.read();
            form.key("enter");
            let mut answer = None;
            form.until(|form| {
                answer = form.model.loop_state.latched_surface_outcome_for_test();
                answer.is_some()
            })
            .await;
            assert_eq!(
                answer,
                Some(bcode_session_models::ToolExchangeResolution::Responded {
                    payload: serde_json::json!({ "name": "a" }),
                })
            );
            drop(form);
        }
    }

    /// A frontend that stops leaves the question open and says so; it answers nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_that_stops_answers_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mut form = Form::new(true, root.path()).await;
        let mut owner = form.open_durable().await;
        form.key("a");
        let input = form.handed_over(&mut owner).await;
        owner.record(input, serde_json::json!("not a state of this form"));
        form.until(|form| form.shows("This form stopped working"))
            .await;
        assert!(form.model.loop_state.has_interactive_surface());
        assert_eq!(
            form.model.loop_state.latched_surface_outcome_for_test(),
            None
        );
        // The key that it names reaches the question.
        form.read();
        assert!(form.model.loop_state.interactive_surface_takes_keys());
        drop(form);
    }

    /// A frontend has room for 128 surfaces. One that is gone gives its room back, also when a
    /// picture of it was on its way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_surfaces_make_room() {
        let root = tempfile::tempdir().unwrap();
        let presentation = hello(true, root.path()).await;
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 8, 1);
        for _ in 0..160 {
            let mut surface = open_native_hello(&presentation).await;
            let mut buffer = bmux_tui::buffer::Buffer::empty(area);
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            surface.render_with_host(
                area,
                &mut bmux_tui::paint::PaintCx::new(&mut frame),
                None,
                &host,
            );
            answered(&presentation).await;
            drop(surface);
        }
        drop(presentation);
    }
}

mod connections {
    use super::*;
    use bcode_ipc::LocalIpcListener;
    use std::time::Duration;

    fn state_location(root: &std::path::Path) -> bcode_process_state::StateRoots {
        bcode_process_state::StateRoots {
            root: root.to_path_buf(),
            sessions_root: root.join("sessions"),
        }
    }

    /// What a daemon at the endpoint that the process selects now would listen on.
    fn listen() -> LocalIpcListener {
        LocalIpcListener::bind(&bcode_ipc::default_endpoint()).unwrap()
    }

    /// Open the surface that asks the daemon while `listener` takes one connection and ends it.
    /// Whether one came.
    async fn asks(presentation: &PluginTuiPresentation, listener: &LocalIpcListener) -> bool {
        let connection = async {
            tokio::select! {
                connection = listener.accept() => connection.is_ok(),
                () = tokio::time::sleep(Duration::from_secs(1)) => false,
            }
        };
        let (opened, connected) = tokio::join!(
            presentation.open_surface_kind("hello-daemon", probe_request()),
            connection,
        );
        opened.unwrap();
        connected
    }

    /// A frontend's code connects to the daemon that the program uses, from a task, and to
    /// another one once the program does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_connects_to_the_programs_daemon_bundled_and_installed() {
        for installed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let mut state = bcode_process_state::snapshot();
            state.state_location = Some(state_location(first.path()));
            let program = bcode_process_state::install(state.clone());
            let listener = listen();
            let presentation = hello(installed, root.path()).await;
            tokio::time::timeout(Duration::from_secs(20), async {
                while !asks(&presentation, &listener).await {}
            })
            .await
            .unwrap_or_else(|_| panic!("the first daemon is asked (installed: {installed})"));

            drop(listener);
            state.state_location = Some(state_location(second.path()));
            program.replace(state);
            let listener = listen();
            tokio::time::timeout(Duration::from_secs(20), async {
                while !asks(&presentation, &listener).await {}
            })
            .await
            .unwrap_or_else(|_| panic!("the second daemon is asked (installed: {installed})"));
            drop(presentation);
        }
    }
}

mod failures {
    use super::*;
    use crate::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel, review_test_model};
    use crate::status_report::tests::{Listener, frame};
    use bcode_plugin_sdk::composer::ComposerDocument;
    use bmux_tui::terminal::Terminal;
    use bmux_tui_runtime::Program as _;
    use std::time::Duration;

    struct Chat<'a> {
        model: BcodeRuntimeModel,
        terminal: Terminal<&'a mut Listener>,
        written: String,
    }

    impl<'a> Chat<'a> {
        fn new(listener: &'a mut Listener, presentation: &Arc<PluginTuiPresentation>) -> Self {
            let mut model = review_test_model(bcode_session_models::SessionId::new(), &[]);
            model
                .chat
                .app
                .set_plugin_presentation(Arc::clone(presentation));
            let area = bmux_tui::geometry::Rect::new(0, 0, 160, 40);
            Self {
                model,
                terminal: Terminal::new(listener, area),
                written: String::new(),
            }
        }

        fn update(&mut self, message: BcodeRuntimeMessage) {
            self.model
                .update(bmux_tui_runtime::RuntimeEvent::Message(message))
                .expect("the chat goes on");
        }

        fn key(&mut self, key: &str) {
            let stroke = bmux_keyboard::parse_key_stroke(key).unwrap();
            self.model
                .update(bmux_tui_runtime::RuntimeEvent::Terminal(
                    bmux_tui::event::Event::Key(stroke),
                ))
                .expect("the chat goes on");
        }

        /// Tell the chat what its commands wait for, and nothing else. Returns whether there was
        /// anything.
        fn wake(&mut self) -> bool {
            let answered = self
                .model
                .chat
                .app
                .plugin_presentation()
                .and_then(PluginTuiPresentation::frontend_ready)
                .is_some_and(|ready| ready.is_pending());
            if answered {
                self.update(BcodeRuntimeMessage::FrontendReady);
            }
            let surface = self.model.loop_state.root_plugin_surface_invalidation();
            let invalidated = surface.is_some_and(|surface| surface.is_pending());
            if invalidated {
                self.update(BcodeRuntimeMessage::PluginSurfaceInvalidated);
            }
            answered || invalidated
        }

        /// Run the chat until nothing wakes it for a while.
        async fn rests(&mut self) {
            let mut idle = 0;
            for _ in 0..2000 {
                idle = if self.wake() { 0 } else { idle + 1 };
                let output = frame(&mut self.model, &mut self.terminal);
                self.written.push_str(&output);
                if idle == 60 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("an open screen keeps the chat busy");
        }

        /// Run the chat until `done`.
        async fn until(&mut self, what: &str, done: fn(&Self) -> bool) {
            let run = async {
                loop {
                    self.wake();
                    let output = frame(&mut self.model, &mut self.terminal);
                    self.written.push_str(&output);
                    if done(self) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let finished = tokio::time::timeout(Duration::from_secs(20), run).await;
            assert!(finished.is_ok(), "{what}; told: {:?}", self.told());
        }

        fn shows(&self, text: &str) -> bool {
            let buffer = self.terminal.retained_buffer();
            buffer.is_some_and(|buffer| {
                let cells = buffer.cells().iter();
                let cells = cells.map(|cell| cell.symbol.as_str()).collect::<String>();
                cells.contains(text)
            })
        }

        fn told(&self) -> Vec<String> {
            self.model
                .chat
                .app
                .ephemeral_notices()
                .map(|notice| notice.text().to_owned())
                .collect()
        }
    }

    fn failing(place: &str) -> PluginTuiSurfaceOpenRequest {
        PluginTuiSurfaceOpenRequest {
            options: serde_json::json!(place),
            ..probe_request()
        }
    }

    /// Whatever a frontend panics in, the chat closes what the plugin shows, says why, and goes
    /// on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frontend_that_panics_costs_the_chat_its_screens_only() {
        for (place, why) in [
            (
                "open",
                "it panicked: assertion `left != right` failed: hello fails to open",
            ),
            (
                "event",
                "it panicked: assertion `left != right` failed: hello fails on a key",
            ),
            ("task", "a task of it panicked: hello fails in a task"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let presentation = Arc::new(hello(true, root.path()).await);
            let mut listener = Listener::default();
            let mut chat = Chat::new(&mut listener, &presentation);
            chat.until("the status is reported", |chat| {
                chat.written.contains("7770;hello;idle")
            })
            .await;

            let opened = presentation
                .open_surface_kind("hello-failing", failing(place))
                .await;
            if place == "open" {
                let error = opened.map(|_| ()).unwrap_err().to_string();
                assert!(error.contains(why), "{error}");
            } else {
                chat.model
                    .loop_state
                    .queue_root_plugin_surface_over_session(HELLO, opened.unwrap(), None);
                chat.until("the screen opens", |chat| chat.shows("press ! to fail"))
                    .await;
                chat.rests().await;
                chat.key("!");
            }
            chat.until("the user is told", |chat| {
                !chat.told().is_empty() && !chat.model.loop_state.has_root_plugin_surface()
            })
            .await;
            let [told] = chat.told().try_into().unwrap();
            assert!(
                told.starts_with(&format!(
                    "the terminal frontend of plugin '{HELLO}' stopped: {why}"
                )),
                "{told}"
            );

            // Nothing of the plugin is left: its status, its contributor and its screens.
            chat.until("the status is taken back", |chat| {
                chat.written.contains("7770;hello;left")
            })
            .await;
            assert_eq!(
                presentation.activate_composer(&ComposerDocument {
                    document_id: "draft".to_owned(),
                    revision: 0,
                    text: "%he".to_owned(),
                    cursor: 3,
                    selection: None,
                }),
                super::super::super::composer::ComposerActivationState::None
            );
            let again = presentation
                .open_surface_kind("hello-failing", failing("later"))
                .await;
            let again = again.map(|_| ()).unwrap_err().to_string();
            assert!(again.contains(why), "{again}");

            // The chat takes what is typed, and tells nothing twice.
            for key in ["h", "i"] {
                chat.key(key);
            }
            chat.until("the chat shows what is typed", |chat| chat.shows("hi"))
                .await;
            assert_eq!(chat.model.chat.app.composer().text(), "hi");
            assert_eq!(chat.told().len(), 1);
            drop(chat);
            drop(presentation);
        }
    }
}
