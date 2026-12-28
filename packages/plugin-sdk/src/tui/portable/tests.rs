use super::*;
use crate::definition::{PluginCallContext, PluginCreateContext};
use crate::tui::*;
use bmux_plugin_sdk::definition::{LoadedInstanceId, RuntimeScopeId};
use bmux_tui::{
    image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    },
    selection::{SelectionContentId, SelectionFragment, SelectionScope},
};

#[test]
fn response_frames_roundtrip_nested_outcomes_and_sequence_payloads() {
    let event = PluginTuiEventResult::consumed();
    let edit = PluginTuiFocusedTextFieldEditResult::rejected(
        bcode_plugin_models::composer::ComposerValidationError::Stale,
    );
    let responses = [
        (contract::OP_INPUT, Response::Event(event)),
        (contract::OP_EDIT, Response::Edit(edit)),
        (contract::OP_EDIT_STATUS, Response::EditStatus(None)),
        (
            contract::OP_EDIT_STATUS,
            Response::EditStatus(Some(PluginTuiFocusedTextFieldEditResult {
                event: PluginTuiEventResult::consumed(),
                edit_result: FocusedTextFieldEditResult::Unknown,
            })),
        ),
        (
            contract::OP_EFFECTS,
            Response::Action(PluginTuiAction::None),
        ),
        (
            contract::OP_DRAIN_TEXT,
            Response::Text {
                text: vec!["界".to_owned()],
                messages: vec!["é".to_owned()],
            },
        ),
        (contract::OP_CLOSE, Response::Applied),
        (contract::OP_PREPARE, Response::Applied),
        (contract::OP_INPUT, Response::Stale { revision: 7 }),
        (
            contract::OP_REPORT_STATUS,
            Response::StatusReport {
                output: b"\x1b]2;title\x07".to_vec(),
                leave: vec![0xff, 0],
            },
        ),
        (
            contract::OP_ACTIVATE_COMPOSER,
            Response::ComposerActivations(BTreeMap::from([(
                "example.topic".to_owned(),
                crate::composer::ComposerActivation {
                    range: crate::composer::ComposerTextRange { start: 0, end: 3 },
                    query: "界".to_owned(),
                },
            )])),
        ),
    ];
    for (operation, response) in responses {
        let frame = response.frame(operation.as_str()).unwrap();
        let decoded = Response::decode(operation.as_str(), &frame).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{response:?}"));
    }
    // A response answers only its own operation; plain input never reads as applied.
    assert!(
        Response::Applied
            .frame(contract::OP_INPUT.as_str())
            .is_err()
    );
    assert!(
        Response::Stale { revision: 7 }
            .frame(contract::OP_EDIT.as_str())
            .is_err()
    );
}

#[test]
fn messages_of_a_drain_are_bounded() {
    let messages: Vec<_> = (0..40)
        .map(|index| format!("{index}{}", "é".repeat(1000)))
        .collect();
    let response = Response::Text {
        text: Vec::new(),
        messages,
    };
    let operation = contract::OP_DRAIN_TEXT;
    let frame = response.frame(operation.as_str()).unwrap();
    let Response::Text { messages, .. } = Response::decode(operation.as_str(), &frame).unwrap()
    else {
        panic!("text expected")
    };
    assert_eq!(messages.len(), 32);
    assert!(messages[0].starts_with("8é") && messages[31].starts_with("39é"));
    assert!(messages.iter().all(|message| message.len() <= 1024));
}

fn composer_document() -> crate::composer::ComposerDocument {
    crate::composer::ComposerDocument {
        document_id: "draft".to_owned(),
        revision: 3,
        text: "界 b".to_owned(),
        cursor: 3,
        selection: Some(crate::composer::ComposerTextRange { start: 3, end: 3 }),
    }
}

/// A cut report would end within a control sequence, so a longer one is refused by both sides.
#[test]
fn an_oversized_status_report_is_refused() {
    let operation = contract::OP_REPORT_STATUS;
    let report = |length| Response::StatusReport {
        output: Vec::new(),
        leave: vec![b'x'; length],
    };
    assert!(
        report(MAX_STATUS_REPORT_BYTES)
            .frame(operation.as_str())
            .is_ok()
    );
    assert!(
        report(MAX_STATUS_REPORT_BYTES + 1)
            .frame(operation.as_str())
            .is_err()
    );
    let sent = crate::definition::extensions::endpoint_extension_response::<
        contract::client::ReportStatusEndpoint,
    >(&contract::StatusReport {
        output: vec![b'x'; MAX_STATUS_REPORT_BYTES + 1],
        leave: Vec::new(),
    })
    .unwrap();
    assert!(Response::decode(operation.as_str(), &sent).is_err());
}

#[test]
fn requests_roundtrip_as_their_operation_calls() {
    let resource = uuid::Uuid::new_v4();
    let requests = [
        Request::Describe,
        Request::Input {
            resource,
            expected_revision: 4,
            event: bmux_tui::event::Event::Paste("界e\u{301}".to_owned()),
            bindings: Bindings {
                edit: Some(bmux_text_edit::TextEditCommand::Clear),
                submits: true,
                ..Bindings::default()
            },
            focused: true,
        },
        Request::NavigationFinished {
            resource,
            session_id: bcode_session_models::SessionId::new(),
            result: Err("denied".to_owned()),
        },
        Request::Command { id: "run".into() },
        Request::DrainText,
        Request::OpenInteraction {
            kind: "example.name".into(),
            snapshot: serde_json::json!({ "name": "界" }),
        },
        Request::ShowInteraction {
            resource,
            snapshot: serde_json::json!(null),
        },
        Request::TakeInteractionInput { resource },
        Request::ActivateComposer {
            document: Arc::new(composer_document()),
        },
        Request::ReportStatus {
            status: PluginTuiSessionStatus {
                title: Some("界".to_owned()),
                state: PluginTuiSessionState::Failed {
                    reason: "no quota".to_owned(),
                },
            },
        },
    ];
    for request in requests {
        let decoded = Request::decode_call(&request.call().unwrap()).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{request:?}"));
    }
    assert!(Request::decode_call(br#"{"operation":"describe"}"#).is_none());
}

#[test]
fn answers_about_an_interaction_roundtrip() {
    let taken = contract::OP_TAKE_INTERACTION_INPUT;
    for response in [
        Response::InteractionInput(None),
        Response::InteractionInput(Some(crate::interaction::InteractionInput::Submit)),
    ] {
        let frame = response.frame(taken.as_str()).unwrap();
        let decoded = Response::decode(taken.as_str(), &frame).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{response:?}"));
    }
    // An input that this host does not know is an error, not the lack of one.
    let unknown = crate::definition::extensions::endpoint_extension_response::<
        contract::client::TakeInteractionInputEndpoint,
    >(&Some(serde_json::json!({ "type": "unheard" })))
    .unwrap();
    assert!(Response::decode(taken.as_str(), &unknown).is_err());
}

#[test]
fn only_a_failure_of_the_surface_reads_as_one() {
    let failure = serde_json::to_value(SurfaceFailure::FrontendUnavailable).unwrap();
    assert_eq!(
        SurfaceFailure::from_outcome(Some(&failure)),
        Some(SurfaceFailure::FrontendUnavailable)
    );
    for answer in [
        None,
        Some(serde_json::json!("frontend_unavailable")),
        Some(serde_json::json!({ "answers": [] })),
    ] {
        assert_eq!(SurfaceFailure::from_outcome(answer.as_ref()), None);
    }
}

#[test]
fn terminal_input_and_bindings_roundtrip_as_the_bmux_input_contract() {
    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
    use bmux_text_edit::{TextDelete, TextEditCommand, TextMotion};
    use bmux_tui::event::{
        Event, EventOutcome, FocusEvent, MouseButton, MouseEvent, MouseEventKind, MouseModifiers,
    };
    use bmux_tui::geometry::{Point, Size};

    let stroke = KeyStroke::with_modifiers(
        KeyCode::Char('J'),
        Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    );
    let events = [
        Event::Key(stroke),
        Event::Mouse(
            MouseEvent::new(
                MouseEventKind::Drag(MouseButton::Other(4)),
                Point::new(2, 1),
            )
            .with_modifiers(MouseModifiers {
                shift: true,
                alt: false,
                ctrl: true,
            }),
        ),
        Event::Resize(Size::new(3, 2)),
        Event::Paste("界e\u{301}".to_owned()),
        Event::Focus(FocusEvent::Lost),
        Event::Tick,
        Event::User("local".to_owned()),
    ];
    let edits = [
        TextEditCommand::Insert('界'),
        TextEditCommand::InsertString("e\u{301}".to_owned()),
        TextEditCommand::Paste("text".to_owned()),
        TextEditCommand::Move(TextMotion::Absolute(13)),
        TextEditCommand::Delete(TextDelete::WordBackward),
        TextEditCommand::Clear,
    ];
    let resource = uuid::Uuid::new_v4();
    for (event, edit) in events.into_iter().zip(edits.into_iter().cycle()) {
        let request = Request::Input {
            resource,
            expected_revision: 4,
            event,
            bindings: Bindings {
                labels: vec![("composer".into(), "submit".into(), vec!["enter".into()])],
                actions: vec![Binding {
                    scope: "composer".into(),
                    stroke,
                    action: Some("submit".into()),
                    overridden: true,
                }],
                edit: Some(edit),
                selection: Some(TextMotion::VisualDown),
                submits: true,
            },
            focused: false,
        };
        let decoded = Request::decode_call(&request.call().unwrap()).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{request:?}"));
    }
    for outcome in [
        EventOutcome::Ignored,
        EventOutcome::Handled,
        EventOutcome::Redraw,
    ] {
        let response = Response::Event(PluginTuiEventResult {
            outcome,
            action: PluginTuiAction::Redraw,
        });
        let frame = response.frame(contract::OP_INPUT.as_str()).unwrap();
        let decoded = Response::decode(contract::OP_INPUT.as_str(), &frame).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{response:?}"));
    }
}

#[test]
fn author_codec_opens_async_factory_without_caller_tokio_runtime() {
    struct AsyncFactory;
    impl PluginTuiSurfaceFactory for AsyncFactory {
        fn surface_kind(&self) -> &'static str {
            "async-probe"
        }
        fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                Factory.open(request).await
            })
        }
    }
    fn async_registry() -> PluginTuiRegistry {
        let mut registry = PluginTuiRegistry::default();
        registry.register_factory(Box::new(AsyncFactory));
        registry
    }
    struct WakeThread(std::thread::Thread);
    impl std::task::Wake for WakeThread {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let adapter = extension(
        async_registry,
        PluginCreateContext {
            cli_command: None,
            runtime_scope: RuntimeScopeId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            instance: LoadedInstanceId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            role: crate::definition::ComponentRole::Frontend,
        },
    );
    let request = Request::Open {
        kind: "async-probe".to_owned(),
        request: PluginTuiSurfaceOpenRequest {
            instance_id: "without-host-runtime".to_owned(),
            repo_path: None,
            session_id: None,
            target: None,
            options: serde_json::Value::Null,
        },
    };
    let mut future = std::pin::pin!(adapter.invoke(call(), request.call().unwrap()));
    let waker = std::task::Waker::from(Arc::new(WakeThread(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let bytes = loop {
        if let std::task::Poll::Ready(result) = std::future::Future::poll(future.as_mut(), &mut cx)
        {
            break result.unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "author timer must progress"
        );
        std::thread::park_timeout(std::time::Duration::from_millis(10));
    };
    assert!(matches!(
        Response::decode(contract::OP_OPEN.as_str(), &bytes).unwrap(),
        Response::Opened { .. }
    ));
    adapter.close().unwrap();
}

struct Factory;
impl PluginTuiSurfaceFactory for Factory {
    fn surface_kind(&self) -> &'static str {
        "probe"
    }
    fn open(&self, _: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async {
            Ok(Box::new(Probe {
                text: "界".to_owned(),
                updates: None,
                effect: PluginTuiAction::None,
            }) as BoxedPluginTuiSurface)
        })
    }
}
struct Probe {
    text: String,
    updates: Option<PluginTuiSurfaceUpdateReceiver>,
    effect: PluginTuiAction,
}
impl PluginTuiSurface for Probe {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn title(&self) -> &'static str {
        "Probe"
    }
    fn preferred_height(&mut self, _: u16) -> u16 {
        1
    }
    fn render(&mut self, area: Rect, cx: &mut PaintCx<'_, '_>) {
        cx.write_line(
            bmux_tui::paint::LocalRect::new(0, 0, area.width, area.height),
            &bmux_tui::text::Line::raw(self.text.clone()),
        );
        cx.set_focus_scope(Some(bmux_tui::hit::HitId::new("modal")));
        cx.push_hit(bmux_tui::hit::HitRegion::new("edit", Rect::new(0, 0, 2, 1)).focusable(true));
        cx.push_selection_scope(SelectionScope::new("source", area));
        cx.push_selection_fragment(SelectionFragment::new(
            "source",
            "source",
            Rect::new(0, 0, 2, 1),
            0,
            0..self.text.len(),
        ));
        cx.push_image(ImageContribution::Present(ImagePlacement {
            key: ImageKey::new("image"),
            payload: ImagePayload::Pixels {
                bytes: vec![255, 0, 0, 255].into(),
                width: 1,
                height: 1,
                format: ImagePixelFormat::Rgba8,
            },
            destination: Rect::new(2, 0, 1, 1),
            clip: Rect::new(2, 0, 1, 1),
            allocation: None,
            fit: ImageFit::Contain,
            lifecycle: ImageLifecycle::Persistent,
            z: 0,
        }));
    }
    fn retained_selection_text(&self) -> BTreeMap<SelectionContentId, String> {
        BTreeMap::from([("source".into(), self.text.clone())])
    }
    fn retained_modal_scopes(&self) -> Vec<bmux_tui::focus::FocusScopeId> {
        vec!["modal".into()]
    }
    fn attach_updates(&mut self, updates: PluginTuiSurfaceUpdateReceiver) {
        self.updates = Some(updates);
    }
    fn poll(&mut self, _: &dyn PluginTuiHost) -> PluginTuiAction {
        if let Some(PluginTuiSurfaceUpdate::Disconnected { message }) = self
            .updates
            .as_mut()
            .and_then(|updates| updates.try_recv().ok())
        {
            self.text = message;
            return PluginTuiAction::Redraw;
        }
        PluginTuiAction::None
    }
    fn handle_event(&mut self, event: &Event, _: &dyn PluginTuiHost) -> PluginTuiAction {
        match event {
            Event::Paste(text) => self.text = text.clone(),
            Event::User(text) => {
                self.effect = PluginTuiAction::RunCommand {
                    command: text.clone(),
                }
            }
            _ => {}
        }
        PluginTuiAction::Redraw
    }
    fn drain_effects<'a>(
        &'a mut self,
        _: &'a dyn PluginTuiHost,
    ) -> Pin<Box<dyn Future<Output = PluginTuiAction> + Send + 'a>> {
        let action = std::mem::replace(&mut self.effect, PluginTuiAction::None);
        Box::pin(async move { action })
    }
}
fn registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    registry.register_factory(Box::new(Factory));
    registry
}
fn call() -> PluginCallContext {
    PluginCallContext {
        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
        cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
        host_services: None,
        callback_execution: None,
    }
}
#[tokio::test]
async fn deferred_edit_status_delivers_one_terminal_result_without_replaying_mutation() {
    struct Deferred {
        polls: usize,
    }
    impl PluginTuiSurface for Deferred {
        fn id(&self) -> &'static str {
            "deferred"
        }
        fn title(&self) -> &'static str {
            "Deferred"
        }
        fn render(&mut self, _: Rect, _: &mut PaintCx<'_, '_>) {}
        fn handle_event(&mut self, _: &Event, _: &dyn PluginTuiHost) -> PluginTuiAction {
            PluginTuiAction::None
        }
        fn take_focused_text_field_edit_result(
            &mut self,
        ) -> Option<PluginTuiFocusedTextFieldEditResult> {
            self.polls += 1;
            (self.polls == 2).then(|| PluginTuiFocusedTextFieldEditResult {
                event: PluginTuiEventResult::consumed(),
                edit_result: FocusedTextFieldEditResult::Applied,
            })
        }
    }
    let resource = uuid::Uuid::new_v4();
    let (redraw_sender, redraw) = mpsc::channel(1);
    let (updates, _) = mpsc::channel(1);
    let mut state = State {
        refusals: Vec::new(),
        surfaces: BTreeMap::from([(
            resource,
            Surface {
                implementation: Box::new(Deferred { polls: 0 }),
                host: TokioPluginTuiHost::current(redraw_sender),
                redraw,
                updates,
                scene: PresentationState::new(Rect::new(0, 0, 1, 1)),
                revision: 1,
                dirty: false,
                viewport: None,
                bindings: None,
                edit_pending: true,
            },
        )]),
    };
    assert!(matches!(
        AuthorFrontend::execute_surface(&mut state, Request::EditStatus { resource })
            .await
            .unwrap(),
        Response::EditStatus(None)
    ));
    assert!(state.surfaces[&resource].edit_pending);
    assert!(matches!(
        AuthorFrontend::execute_surface(&mut state, Request::EditStatus { resource })
            .await
            .unwrap(),
        Response::EditStatus(Some(PluginTuiFocusedTextFieldEditResult {
            edit_result: FocusedTextFieldEditResult::Applied,
            ..
        }))
    ));
    assert!(!state.surfaces[&resource].edit_pending);
    assert!(
        AuthorFrontend::execute_surface(&mut state, Request::EditStatus { resource })
            .await
            .is_err()
    );
}

/// Records each delivered event; a field edit reaching it would be a fence violation.
struct Counting(Arc<std::sync::atomic::AtomicUsize>);
impl PluginTuiSurface for Counting {
    fn id(&self) -> &'static str {
        "counting"
    }
    fn title(&self) -> &'static str {
        "Counting"
    }
    fn render(&mut self, _: Rect, _: &mut PaintCx<'_, '_>) {}
    fn handle_event(&mut self, _: &Event, _: &dyn PluginTuiHost) -> PluginTuiAction {
        self.0.fetch_add(1, Ordering::AcqRel);
        PluginTuiAction::Redraw
    }
    fn apply_focused_text_field_edit_result(
        &mut self,
        _: &FocusedTextFieldEdit,
        _: &dyn PluginTuiHost,
    ) -> PluginTuiFocusedTextFieldEditResult {
        panic!("a stale field edit must never reach the surface");
    }
}

/// One counting surface at `revision`, executed directly through the author codec.
fn counting_state(
    applied: Arc<std::sync::atomic::AtomicUsize>,
    revision: u64,
) -> (State, uuid::Uuid) {
    let resource = uuid::Uuid::new_v4();
    let (redraw_sender, redraw) = mpsc::channel(1);
    let (updates, _) = mpsc::channel(1);
    let state = State {
        refusals: Vec::new(),
        surfaces: BTreeMap::from([(
            resource,
            Surface {
                implementation: Box::new(Counting(applied)),
                host: TokioPluginTuiHost::current(redraw_sender),
                redraw,
                updates,
                scene: PresentationState::new(Rect::new(0, 0, 1, 1)),
                revision,
                dirty: false,
                viewport: None,
                bindings: None,
                edit_pending: false,
            },
        )]),
    };
    (state, resource)
}

/// A focused field edit fenced to a snapshot taken at a superseded revision.
fn superseded_field_edit() -> FocusedTextFieldEdit {
    let snapshot = FocusedTextFieldSnapshot {
        identity: FocusedTextFieldIdentity {
            owner_id: "counting".to_owned(),
            field_id: "counting.field".to_owned(),
            lifetime: 1,
        },
        generation: 1,
        document: bcode_plugin_models::composer::ComposerDocument {
            document_id: "document".to_owned(),
            revision: 1,
            text: String::new(),
            cursor: 0,
            selection: None,
        },
        eligible: true,
        content_rect: Rect::new(0, 0, 1, 1),
        anchor: Rect::new(0, 0, 1, 1),
    };
    FocusedTextFieldEdit {
        edit: bcode_plugin_models::composer::ComposerEdit {
            document_id: "document".to_owned(),
            revision: 1,
            range: bcode_plugin_models::composer::ComposerTextRange { start: 0, end: 0 },
            expected_text: String::new(),
            replacement: "x".to_owned(),
            cursor: 1,
        },
        expected: snapshot,
    }
}

#[tokio::test]
async fn superseded_input_reports_stale_while_fenced_edits_still_reject() {
    let applied = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut state, resource) = counting_state(Arc::clone(&applied), 5);
    let input = |expected_revision| Request::Input {
        resource,
        expected_revision,
        event: Event::Tick,
        bindings: Bindings::default(),
        focused: false,
    };
    assert!(matches!(
        AuthorFrontend::execute_surface(&mut state, input(4))
            .await
            .unwrap(),
        Response::Stale { revision: 5 }
    ));
    assert_eq!(applied.load(Ordering::Acquire), 0);
    assert!(matches!(
        AuthorFrontend::execute_surface(&mut state, input(5)).await.unwrap(),
        Response::Event(result) if result.action == PluginTuiAction::Redraw
    ));
    assert_eq!(applied.load(Ordering::Acquire), 1);
    // A revision the surface never prepared is a protocol violation, not staleness.
    assert!(
        AuthorFrontend::execute_surface(&mut state, input(6))
            .await
            .is_err()
    );
    assert_eq!(applied.load(Ordering::Acquire), 1);
    let edit = superseded_field_edit();
    let rejected = AuthorFrontend::execute_surface(
        &mut state,
        Request::Edit {
            resource,
            expected_revision: 4,
            edit: Box::new(edit),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        rejected,
        Response::Edit(result) if result.edit_result == FocusedTextFieldEditResult::Rejected(
            bcode_plugin_models::composer::ComposerValidationError::Stale
        )
    ));
}

async fn invoke(adapter: &Arc<dyn ProductComponentExtension>, request: Request) -> Response {
    let operation = request.operation();
    let payload = request.call().unwrap();
    Response::decode(
        operation.as_str(),
        &adapter.invoke(call(), payload).await.unwrap(),
    )
    .unwrap()
}
#[tokio::test]
async fn lazy_descendant_must_be_joined_before_response_publication_seals() {
    let context = settlement::ResponseContext::new(settlement::ResponseId {
        session_id: uuid::Uuid::new_v4(),
        sequence: 1,
    });
    let tasks = Arc::new(AuthorTasks {
        context: Some(Arc::clone(&context)),
        ..AuthorTasks::new()
    });
    let (entered, mut observed) = tokio::sync::mpsc::channel(1);
    let (release, wait) = tokio::sync::oneshot::channel();
    let nested = Arc::clone(&tasks);
    let runtime = tokio::runtime::Handle::current();
    let child_runtime = runtime.clone();
    tasks.spawn(
        &runtime,
        Box::pin(async move {
            let _ = wait.await;
            nested.spawn(
                &child_runtime,
                Box::pin(async move {
                    entered.send(()).await.unwrap();
                }),
            );
        }),
    );
    assert!(!tasks.seal_joined_publication().unwrap());
    assert!(!context.publication_finished());
    release.send(()).unwrap();
    observed.recv().await.unwrap();
    for _ in 0..32 {
        if tasks.seal_joined_publication().unwrap() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(tasks.seal_joined_publication().unwrap());
    assert!(context.publication_finished());
    tasks.settle().unwrap();
}

#[tokio::test]
async fn dropped_author_task_is_not_joined_settlement() {
    let context = settlement::ResponseContext::new(settlement::ResponseId {
        session_id: uuid::Uuid::new_v4(),
        sequence: 1,
    });
    let tasks = AuthorTasks {
        context: Some(Arc::clone(&context)),
        ..AuthorTasks::new()
    };
    tasks.spawn(
        &tokio::runtime::Handle::current(),
        Box::pin(std::future::pending()),
    );
    tasks.handles.lock().unwrap()[0].abort();
    tokio::task::yield_now().await;
    assert!(tasks.seal_joined_publication().is_err());
    assert!(!context.publication_finished());
    assert!(tasks.settle().is_err());
}

#[tokio::test]
async fn operations_take_turns_and_closing_retains_active_work() {
    let author = AuthorFrontend {
        context: PluginCreateContext {
            cli_command: None,
            runtime_scope: RuntimeScopeId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            instance: LoadedInstanceId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            role: crate::definition::ComponentRole::Frontend,
        },
        factory: registry,
        registry: std::sync::Mutex::new(None),
        state: tokio::sync::Mutex::new(State::default()),
        closed: AtomicBool::new(false),
        executor: RetainedExecutor::starting_with(AuthorExecutor::new),
        tasks: Arc::new(AuthorTasks::new()),
        retained_session: std::sync::Mutex::new(None),
        callbacks: std::sync::Mutex::new(None),
        recovery_session: std::sync::Mutex::new(None),
        settlement: std::sync::Mutex::new(None),
        settlement_busy: AtomicBool::new(false),
    };
    let turn = author.state.lock().await;
    // What only the registry answers does not wait for a surface's work.
    assert!(matches!(
        author.execute(Request::Describe).await.unwrap(),
        Response::Descriptor(_)
    ));
    {
        let mut waiting = std::pin::pin!(author.execute(Request::DrainText));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        drop(turn);
        assert!(matches!(waiting.await.unwrap(), Response::Text { .. }));
    }
    let turn = author.state.lock().await;
    assert!(author.close().is_err(), "active work retains cleanup state");
    drop(turn);
    author.close().unwrap();
    assert!(author.execute(Request::Describe).await.is_err());
}

#[tokio::test]
async fn author_updates_use_attached_bounded_stream_without_replaying_overflow() {
    let adapter = extension(
        registry,
        PluginCreateContext {
            cli_command: None,
            runtime_scope: RuntimeScopeId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            instance: LoadedInstanceId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            role: crate::definition::ComponentRole::Frontend,
        },
    );
    let Response::Opened { resource, .. } = invoke(
        &adapter,
        Request::Open {
            kind: "probe".to_owned(),
            request: PluginTuiSurfaceOpenRequest {
                instance_id: "bounded-updates".to_owned(),
                repo_path: None,
                session_id: None,
                target: None,
                options: serde_json::Value::Null,
            },
        },
    )
    .await
    else {
        panic!("open")
    };
    for index in 0..32 {
        assert!(matches!(
            invoke(
                &adapter,
                Request::Update {
                    resource,
                    update: PluginTuiSurfaceUpdate::Disconnected {
                        message: index.to_string()
                    },
                }
            )
            .await,
            Response::Applied
        ));
    }
    assert!(
        adapter
            .invoke(
                call(),
                (Request::Update {
                    resource,
                    update: PluginTuiSurfaceUpdate::Disconnected {
                        message: "overflow-must-not-replace-first".to_owned()
                    },
                })
                .call()
                .unwrap()
            )
            .await
            .is_err()
    );
    let Response::Projection(projection) = invoke(
        &adapter,
        Request::Prepare {
            resource,
            viewport: Box::new(Viewport {
                width: 4,
                height: 1,
                logical_row_offset: 0,
                theme: None,
            }),
            bindings: Bindings::default(),
        },
    )
    .await
    else {
        panic!("updated projection")
    };
    assert_eq!(
        scene_text(&projection.scene).next().map(String::as_str),
        Some("0")
    );
    adapter.close().unwrap();
}

async fn open_rich_scene_probe() -> (Arc<dyn ProductComponentExtension>, uuid::Uuid) {
    let context = PluginCreateContext {
        cli_command: None,
        runtime_scope: RuntimeScopeId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
        instance: LoadedInstanceId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
        role: crate::definition::ComponentRole::Frontend,
    };
    let adapter = extension(registry, context);
    let Response::Opened { resource, .. } = invoke(
        &adapter,
        Request::Open {
            kind: "probe".to_owned(),
            request: PluginTuiSurfaceOpenRequest {
                instance_id: "instance".to_owned(),
                repo_path: None,
                session_id: None,
                target: None,
                options: serde_json::Value::Null,
            },
        },
    )
    .await
    else {
        panic!("open")
    };
    (adapter, resource)
}

async fn verify_rich_scene_and_input_revision_fences(
    adapter: &Arc<dyn ProductComponentExtension>,
    resource: uuid::Uuid,
) {
    let viewport = Viewport {
        width: 4,
        height: 1,
        logical_row_offset: 0,
        theme: None,
    };
    let Response::Projection(first) = invoke(
        adapter,
        Request::Prepare {
            resource,
            viewport: Box::new(viewport.clone()),
            bindings: Bindings::default(),
        },
    )
    .await
    else {
        panic!("projection")
    };
    assert!(matches!(
        first.scene.surface.target,
        bmux_plugin::surface::PluginSurfaceTarget::Embedded
    ));
    assert_eq!(first.scene.frame.images.len(), 1);
    assert_eq!(first.scene.frame.modal_scopes.len(), 1);
    assert_eq!(
        scene_text(&first.scene).next().map(String::as_str),
        Some("界")
    );
    // Superseded input is reported as not applied, never silently consumed.
    assert!(matches!(invoke(adapter, Request::Input {
        resource,
        expected_revision: 0,
        event: Event::Paste("e\u{301}".to_owned()),
        bindings: Bindings::default(),
        focused: false,
    }).await, Response::Stale { revision } if revision == first.revision));
    invoke(
        adapter,
        Request::Input {
            resource,
            expected_revision: first.revision,
            event: Event::Paste("ab".to_owned()),
            bindings: Bindings::default(),
            focused: false,
        },
    )
    .await;
    let Response::Projection(second) = invoke(
        adapter,
        Request::Prepare {
            resource,
            viewport: Box::new(viewport),
            bindings: Bindings::default(),
        },
    )
    .await
    else {
        panic!("projection")
    };
    assert!(second.revision > first.revision);
    assert_eq!(
        scene_text(&second.scene).next().map(String::as_str),
        Some("ab")
    );
}

#[tokio::test]
async fn author_wire_factory_preserves_rich_scene_and_revision_fences() {
    let (adapter, resource) = open_rich_scene_probe().await;
    verify_rich_scene_and_input_revision_fences(&adapter, resource).await;
    invoke(
        &adapter,
        Request::Update {
            resource,
            update: PluginTuiSurfaceUpdate::Disconnected {
                message: "更新".to_owned(),
            },
        },
    )
    .await;
    let Response::Projection(third) = invoke(
        &adapter,
        Request::Prepare {
            resource,
            viewport: Box::new(Viewport {
                width: 4,
                height: 1,
                logical_row_offset: 0,
                theme: None,
            }),
            bindings: Bindings::default(),
        },
    )
    .await
    else {
        panic!("updated projection")
    };
    assert_eq!(
        scene_text(&third.scene).next().map(String::as_str),
        Some("更新")
    );
    let command = "plugin-owned-command".to_owned();
    invoke(
        &adapter,
        Request::Input {
            resource,
            expected_revision: third.revision,
            event: Event::User(command.clone()),
            bindings: Bindings::default(),
            focused: false,
        },
    )
    .await;
    let Response::Action(effect) = invoke(&adapter, Request::Effects { resource }).await else {
        panic!("effect")
    };
    assert_eq!(effect, PluginTuiAction::RunCommand { command });
    assert!(matches!(
        invoke(&adapter, Request::Effects { resource }).await,
        Response::Action(PluginTuiAction::None)
    ));
    let other = extension(
        registry,
        PluginCreateContext {
            cli_command: None,
            runtime_scope: RuntimeScopeId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            instance: LoadedInstanceId::from_uuid(uuid::Uuid::new_v4().into_bytes().into()),
            role: crate::definition::ComponentRole::Frontend,
        },
    );
    assert!(
        other
            .invoke(call(), (Request::Close { resource }).call().unwrap())
            .await
            .is_err()
    );
    adapter.close().unwrap();
    assert!(
        adapter
            .invoke(call(), (Request::Describe).call().unwrap())
            .await
            .is_err()
    );
}

/// Logical selection text a projected surface carries.
fn scene_text(
    scene: &bmux_plugin::surface::embedded::EmbeddedSurface,
) -> impl Iterator<Item = &String> {
    scene
        .surface
        .metadata
        .iter()
        .flat_map(|metadata| metadata.text.values())
}

#[test]
fn a_failed_executor_start_is_retried_and_a_started_one_is_kept() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static STARTS: AtomicUsize = AtomicUsize::new(0);
    let executor = RetainedExecutor::starting_with(|| {
        if STARTS.fetch_add(1, Ordering::SeqCst) == 0 {
            Err("frontend author worker unavailable".to_owned())
        } else {
            AuthorExecutor::new()
        }
    });

    assert_eq!(
        executor.get().err().as_deref(),
        Some("frontend author worker unavailable")
    );
    // Operations racing to retry start one executor and share it.
    std::thread::scope(|scope| {
        let used =
            [(); 4].map(|()| scope.spawn(|| std::ptr::from_ref(executor.get().unwrap()) as usize));
        let used = used.map(|thread| thread.join().unwrap());
        assert!(used.iter().all(|address| *address == used[0]));
    });
    assert_eq!(STARTS.load(Ordering::SeqCst), 2);
    let worker = executor.get().unwrap().handle.spawn(async { 7 });
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(worker);
    assert_eq!(result.unwrap(), 7);
}
