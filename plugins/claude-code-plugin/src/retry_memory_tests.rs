//! Sessions against the fake Claude Code process: the memory for retries never fills up in a long
//! one, and one whose process ends at once can still be resumed.
use super::*;
use bcode_harness_models::{HarnessConfigureRequest, HarnessPermissionMode, HarnessSessionSetting};

/// More than [`MAX_RETAINED_MUTATIONS`].
const MANY: usize = 300;
const SESSION: &str = "11111111-1111-4111-8111-111111111111";

struct Session {
    state: PluginState,
    instance: HarnessInstance,
    target: HarnessSessionTarget,
    directory: tempfile::TempDir,
}

impl Session {
    async fn open(case: &str) -> Self {
        let (opened, session) = Self::open_unread(case).await;
        let stream = Arc::clone(&opened.state.processes[SESSION].stream);
        tokio::spawn(drain_session(session, stream, None, 0));
        opened
    }

    /// Open without reading what the native side sends.
    async fn open_unread(case: &str) -> (Self, ClaudeSession) {
        Self::open_for(case, SESSION).await
    }

    async fn open_for(case: &str, id: &str) -> (Self, ClaudeSession) {
        let directory = tempfile::tempdir().unwrap();
        let executable = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/claude-code/tests/fixtures/fake-claude.sh")
            .canonicalize()
            .unwrap();
        let home = directory.path().to_str().unwrap().to_owned();
        let mut instance = harness_instance();
        instance.executable = executable.to_str().unwrap().to_owned();
        instance.config_namespace.clone_from(&home);
        instance.auth.credential_namespace.clone_from(&home);
        let selected: InstanceConfig = serde_json::from_value(json!({
            "executable": executable, "config_directory": home,
            "exact_version": "2.1.308 (Claude Code)", "setting_sources": [],
            "verified_native_auth": true,
        }))
        .unwrap();
        let open = HarnessOpenRequest {
            context: None,
            open_id: "open".into(),
            session_id: id.into(),
            generation: 1,
            working_directory: home,
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        };
        let mut options = selected
            .options(&instance, directory.path().to_owned(), None)
            .unwrap();
        options
            .environment
            .0
            .insert("FAKE_CASE".into(), case.into());
        let session = ClaudeSession::spawn_new(options, id).await.unwrap();
        let prepared = prepare_stream(&session, &instance, &open, &selected, None, None)
            .await
            .unwrap();
        let target = HarnessSessionTarget::Prepared {
            session: prepared.prepared.clone(),
        };
        let mut state = PluginState::default();
        state.processes.insert(
            id.into(),
            Process {
                instance: instance.clone(),
                open,
                prepared: prepared.prepared,
                models: prepared.models,
                client: prepared.client,
                stream: prepared.stream,
                submissions: BTreeMap::new(),
                responses: RetryMemory::new(MAX_RETAINED_MUTATIONS),
                controls: RetryMemory::new(MAX_RETAINED_MUTATIONS),
                released_close: None,
            },
        );
        let opened = Self {
            state,
            instance,
            target,
            directory,
        };
        (opened, session)
    }

    /// Wait until the native side asks for `request_id`, and take its observations like the host.
    async fn asked(&self, request_id: &str) {
        let stream = &self.state.processes[self.target.session_id()].stream;
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                {
                    let mut stream = stream.lock().unwrap();
                    stream.observations.clear();
                    if stream.normalizer.pending.contains_key(request_id) {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{request_id} was not asked for"));
    }

    async fn submit(&mut self) -> Result<(), HarnessFailure> {
        let submission = HarnessSubmission {
            submission_id: "submission".into(),
            attempt_id: "00000000-0000-4000-8000-000000000001".into(),
            session_id: self.target.session_id().into(),
            generation: 1,
            text: "ask".into(),
            placement: HarnessPlacement::NextTurn,
        };
        self.state
            .submit(&self.instance, &self.target, &submission)
            .await
            .map(|_| ())
    }

    async fn approve(&mut self, number: usize) -> Result<(), HarnessFailure> {
        let response = HarnessResponse {
            response_id: format!("response-{number}"),
            request_id: format!("approval-{number}"),
            session_id: self.target.session_id().into(),
            generation: 1,
            value: HarnessResponseValue::Approval {
                approved: true,
                reason: None,
            },
        };
        self.state
            .respond(&self.instance, &self.target, &response)
            .await
            .map(|_| ())
    }

    async fn change_model(&mut self, model_id: &str) -> Result<(), HarnessFailure> {
        let configure = HarnessConfigureRequest {
            target: self.target.clone(),
            mutation_id: format!("model-{model_id}"),
            setting: HarnessSessionSetting::Model {
                model_id: model_id.into(),
            },
        };
        self.state
            .configure(&self.instance, &configure)
            .await
            .map(|_| ())
    }

    async fn change_mode(&mut self, number: usize) -> Result<(), HarnessFailure> {
        let configure = HarnessConfigureRequest {
            target: self.target.clone(),
            mutation_id: format!("mode-{number}"),
            setting: HarnessSessionSetting::PermissionMode {
                mode: HarnessPermissionMode::Plan,
            },
        };
        self.state
            .configure(&self.instance, &configure)
            .await
            .map(|_| ())
    }
}

/// Otherwise its conversation is never resumed, and what is queued for it waits forever.
#[tokio::test]
async fn a_conversation_is_confirmed_although_its_process_ended_before_it_was_read() {
    let (mut opened, session) = Session::open_unread("identity_exit").await;
    // The process may be gone before the write is acknowledged.
    let _ = opened.submit().await;
    session.client().wait_reaped().await.unwrap();
    let stream = Arc::clone(&opened.state.processes[SESSION].stream);
    drain_session(session, Arc::clone(&stream), None, 0).await;
    let stream = stream.lock().unwrap();
    assert!(matches!(
        &stream.normalizer.target,
        HarnessSessionTarget::Confirmed { session } if session.native_session_id == SESSION
    ));
    let position = |wanted: fn(&HarnessObservationKind) -> bool| {
        let mut kinds = stream.observations.iter().map(|value| &value.kind);
        kinds.position(wanted).unwrap()
    };
    let confirmed =
        position(|kind| matches!(kind, HarnessObservationKind::BindingConfirmed { .. }));
    let ended = position(
        |kind| matches!(kind, HarnessObservationKind::Diagnostic { code, .. } if code == "native_process_ended"),
    );
    drop(stream);
    assert!(confirmed < ended);
}

#[tokio::test]
async fn a_long_session_takes_every_approval_and_sends_none_twice() {
    let mut session = Session::open("approvals").await;
    session.submit().await.unwrap();
    for number in 1..=MANY {
        session.asked(&format!("approval-{number}")).await;
        assert_eq!(session.approve(number).await, Ok(()), "approval {number}");
    }
    session.asked(&format!("approval-{}", MANY + 1)).await;
    // Remembered, and one forgotten long ago, whose request is gone.
    assert_eq!(session.approve(MANY).await, Err(HarnessFailure::Uncertain));
    assert_eq!(
        session.approve(1).await,
        Err(HarnessFailure::StaleGeneration)
    );
}

#[tokio::test]
async fn a_long_session_takes_every_change_of_its_settings() {
    let mut session = Session::open("configure").await;
    for number in 1..=MANY {
        assert_eq!(session.change_mode(number).await, Ok(()), "change {number}");
    }
    assert_eq!(
        session.change_mode(MANY).await,
        Err(HarnessFailure::Uncertain)
    );
}

#[tokio::test]
async fn a_session_full_of_open_controls_can_still_be_closed() {
    let mut session = Session::open("configure").await;
    let controls = &mut session.state.processes.get_mut(SESSION).unwrap().controls;
    for number in 0..MAX_RETAINED_MUTATIONS {
        assert!(controls.begin(&format!("open-{number}"), ()));
    }
    assert_eq!(
        session.change_mode(1).await,
        Err(HarnessFailure::Unavailable)
    );
    let close = HarnessControlRequest {
        target: session.target.clone(),
        mutation_id: "close".into(),
        expected_submission_id: None,
    };
    let closed = session.state.control(&session.instance, &close, true).await;
    assert_eq!(
        closed,
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: "close".into()
        })
    );
    assert!(session.state.processes[SESSION].closed());
}

/// Starting another conversation discards closed processes. The host may not have asked for the
/// proof of the release yet, and without it the conversation is never resumed.
#[tokio::test]
async fn the_proof_of_a_release_outlives_the_closed_process() {
    use bcode_harness_models::{
        HARNESS_RECOVERY_SCHEMA_VERSION, HarnessRecoveryRequest, HarnessRecoveryRequestKind,
    };
    let mut session = Session::open("configure").await;
    let selected: InstanceConfig = serde_json::from_value(json!({
        "executable": session.instance.executable,
        "config_directory": session.instance.config_namespace,
        "exact_version": "2.1.308 (Claude Code)",
    }))
    .unwrap();
    let prove = |session: &mut Session, close: &HarnessControlRequest| {
        let request = HarnessRecoveryRequest {
            schema_version: HARNESS_RECOVERY_SCHEMA_VERSION,
            request_id: close.mutation_id.clone(),
            instance: session.instance.clone(),
            kind: HarnessRecoveryRequestKind::ReleaseTransport {
                request: close.clone(),
            },
        };
        session
            .state
            .recovery_evidence(request, &selected)
            .map(|_| ())
    };
    let close = |target: &HarnessSessionTarget, id: &str| HarnessControlRequest {
        target: target.clone(),
        mutation_id: id.into(),
        expected_submission_id: None,
    };
    let (first, again, last) = (
        close(&session.target, "first"),
        close(&session.target, "again"),
        close(&session.target, "last"),
    );
    assert!(prove(&mut session, &first).is_err(), "it runs");
    // Closed, closed again while it is still there, and once more after it made room.
    for (close, discard) in [(&first, false), (&again, true), (&last, false)] {
        let closed = session.state.control(&session.instance, close, true).await;
        assert!(closed.is_ok(), "{closed:?}");
        if discard {
            session.state.release_closed_processes();
            assert!(session.state.processes.is_empty());
        }
        assert_eq!(prove(&mut session, close), Ok(()));
    }
    assert!(prove(&mut session, &first).is_err());
}

/// The picker offers full IDs that Claude Code takes and does not list.
#[tokio::test]
async fn a_conversation_changes_to_a_model_that_claude_code_does_not_list() {
    let mut session = Session::open("configure").await;
    assert_eq!(session.change_model("sonnet").await, Ok(()));
    assert_eq!(session.change_model("claude-opus-4-6").await, Ok(()));
    // Refusals are certain: the model stays.
    for (model_id, failure) in [
        ("claude-opus-4-1", HarnessFailure::InvalidRequest),
        ("opus-of-tomorrow", HarnessFailure::InvalidRequest),
        ("claude-busy-1", HarnessFailure::Unavailable),
    ] {
        assert_eq!(session.change_model(model_id).await, Err(failure));
    }
}

async fn offered(session: &Session, id: &str) -> HarnessObservationPage {
    let process = &session.state.processes[session.target.session_id()];
    tokio::time::timeout(Duration::from_secs(5), async {
        while !process
            .stream
            .lock()
            .unwrap()
            .normalizer
            .pending
            .contains_key(id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let request = eof_observe_request(session.target.clone());
    let HarnessServiceResponseKind::Observations { response } = process
        .stream
        .lock()
        .unwrap()
        .observation_page(&process.prepared, &request, &process.client.settlement())
        .unwrap()
    else {
        panic!("expected an observation page")
    };
    assert!(response.observations.iter().any(|obs| matches!(
        &obs.kind, HarnessObservationKind::Interaction { interaction } if interaction.request_id == id
    )));
    response
}

#[tokio::test]
async fn an_acknowledged_approval_can_be_answered_after_five_minutes() {
    let host = Box::pin(background_store_tests::Host::submitted()).await;
    let id = host.owner.session_id;
    let client = bcode_session_models::ClientId::new();
    host.sessions
        .attach_session_recent(id, client, 8)
        .await
        .unwrap();
    let (mut session, native) = Session::open_for("approvals", &id.to_string()).await;
    let stream = Arc::clone(&session.state.processes[session.target.session_id()].stream);
    tokio::spawn(drain_session(native, stream, None, 0));
    session.submit().await.unwrap();
    let mut page = offered(&session, "approval-1").await;
    page.approval_inputs.clear();
    host.sessions
        .commit_external_harness_page(&host.owner, None, &page, Vec::new())
        .await
        .unwrap();
    let target = host
        .sessions
        .session_external_harness_state(id)
        .await
        .unwrap()
        .unwrap()
        .target
        .unwrap();
    let process = &session.state.processes[session.target.session_id()];
    let mut request = eof_observe_request(session.target.clone());
    request.retention = host
        .sessions
        .session_harness_retention_context(&host.owner, &target, page.next_after.as_deref())
        .await
        .unwrap();
    assert!(request.retention.is_some());
    process
        .stream
        .lock()
        .unwrap()
        .advance(&process.prepared, &request)
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(12)).await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    tokio::time::resume();
    assert!(process.client.awaiting_response("approval-1"));
    session.approve(1).await.unwrap();
    session.asked("approval-2").await;
    assert!(host.sessions.detach_session(id, client).await.unwrap());
}

/// Close the real session database and obstruct its path for one commit. The
/// identical page must commit once the original storage is accessible again.
async fn failed_commit(host: &background_store_tests::Host, mut page: HarnessObservationPage) {
    use bcode_session::db::session_db_path;
    let id = host.owner.session_id;
    let sessions = &host.sessions;
    let path = session_db_path(&sessions.session_store_root().unwrap(), id);
    let saved = path.with_extension("saved");
    assert!(
        sessions
            .release_session_database_resources(id)
            .await
            .unwrap()
    );
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    // The host never persists transient inputs or hook calls.
    page.approval_inputs.clear();
    page.native_calls.clear();
    let commit = || sessions.commit_external_harness_page(&host.owner, None, &page, Vec::new());
    let result = commit().await;
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(saved, path).unwrap();
    assert!(result.is_err());
    commit()
        .await
        .expect("same page is writable after restoring the database");
}

#[tokio::test]
async fn native_questions_are_refused_without_a_client_or_a_writable_observation_log() {
    for write_fails in [false, true] {
        let host = Box::pin(background_store_tests::Host::submitted()).await;
        let id = host.owner.session_id;
        let client = bcode_session_models::ClientId::new();
        if !write_fails {
            host.sessions
                .attach_session_recent(id, client, 8)
                .await
                .unwrap();
        }
        let (mut session, native) = Session::open_for("unattended", &id.to_string()).await;
        let process = &session.state.processes[session.target.session_id()];
        let stream = Arc::clone(&process.stream);
        let transport = process.client.clone();
        let start = Instant::now();
        tokio::spawn(drain_session(native, Arc::clone(&stream), None, 0));
        session.submit().await.unwrap();
        let page = offered(&session, "ask").await;
        // Both callbacks arrived between submission and this page.
        let latest = Instant::now() + Duration::from_mins(5);
        assert_eq!(page.native_calls.len(), 1);
        if write_fails {
            Box::pin(failed_commit(&host, page)).await;
        } else {
            assert!(host.sessions.detach_session(id, client).await.unwrap());
        }
        tokio::time::pause();
        tokio::time::advance(
            Duration::from_secs(299)
                .checked_sub(start.elapsed())
                .unwrap(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(transport.awaiting_response("gate"));
        assert!(transport.awaiting_response("ask"));
        tokio::time::advance(latest.saturating_duration_since(Instant::now())).await;
        // Allow timer-wheel rounding, then keep simulated time fixed during pipe I/O.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let wall = std::time::Instant::now();
        while transport.awaiting_response("gate") || transport.awaiting_response("ask") {
            assert!(
                wall.elapsed() < Duration::from_secs(5),
                "missed refusal deadline"
            );
            tokio::task::yield_now().await;
        }
        tokio::time::resume();
        // Only the child, after checking both replies on stdin, asks this.
        session.asked("both-refused").await;
        let mut state = stream.lock().unwrap();
        assert_eq!(state.native_calls.offer(), Vec::new());
        assert!(!state.normalizer.pending.contains_key("ask"));
        drop(state);
    }
}

#[tokio::test]
async fn unattended_interrupt_is_acknowledged_and_does_not_resubmit() {
    interrupt_case("announced", true).await;
    interrupt_case("refused-interrupt", false).await;
}

async fn interrupt_case(case: &str, acknowledged: bool) {
    let (mut opened, session) = Session::open_unread(case).await;
    let stream = Arc::clone(&opened.state.processes[SESSION].stream);
    tokio::spawn(drain_session(session, Arc::clone(&stream), None, 4));
    opened.submit().await.unwrap();
    let notices = || {
        stream
            .lock()
            .unwrap()
            .observations
            .iter()
            .filter_map(|obs| match &obs.kind {
                HarnessObservationKind::Diagnostic { code, message }
                    if code == "native_tool_wait" =>
                {
                    Some(message.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.lock().unwrap().normalizer.pump_state().0 == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(3)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), async {
        while notices().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        notices(),
        ["Bash announced 3 minutes ago. No start confirmed."]
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(1)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), async {
        while notices().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let expected = if acknowledged {
        "Interrupt acknowledged."
    } else {
        "Interrupt unconfirmed."
    };
    assert!(notices()[1].starts_with(expected));
    assert!(notices()[1].contains("Tool outcome unknown."));
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(10)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    tokio::time::resume();
    assert_eq!(notices().len(), 2);
    // A later control reply fences all earlier writes to the child's stdin.
    opened.change_mode(1).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(opened.directory.path().join("user-frames")).unwrap(),
        "user\n"
    );
    let state = stream.lock().unwrap();
    let details = |name: &str| {
        state
            .observations
            .iter()
            .filter_map(|obs| match &obs.kind {
                HarnessObservationKind::Vendor { namespace, detail } if namespace == name => {
                    Some(detail.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let waits = details(bcode_harness_models::NATIVE_TOOL_WAIT_NAMESPACE);
    let acks = details(bcode_harness_models::NATIVE_INTERRUPT_ACK_NAMESPACE);
    drop(state);
    assert_eq!(waits[0]["tool"], "Bash");
    assert!(waits[0]["since_ms"].as_u64().unwrap() > 0);
    if acknowledged {
        assert_eq!(waits.len(), 2);
        assert_eq!(waits[1], Value::Null);
        assert_eq!(acks, [json!(true)]);
    } else {
        assert_eq!(waits.len(), 1);
        assert_eq!(acks, Vec::<Value>::new());
    }
}

#[tokio::test]
async fn quiet_tool_warns_by_default_but_progress_or_a_question_disarms_the_timer() {
    use bcode_claude_code::{CallbackRequest, NativeMessage};
    let stream = &Mutex::new(eof_stream_fixture().2);
    let announcement = Event::Message(NativeMessage::Assistant(json!({
        "message":{"content":[{"type":"tool_use", "name":"Bash", "id":"one"}]}
    })));
    tokio::time::pause();
    let mut watch = watchdog::Watch::new(0);
    watch.observe(&announcement, stream);
    tokio::time::advance(Duration::from_mins(60)).await;
    assert!(!watch.tick(stream));
    assert!(stream.lock().unwrap().observations.iter().any(|obs| matches!(
        &obs.kind, HarnessObservationKind::Diagnostic { message, .. } if message.contains("Bash")
    )));
    for event in [
        Event::Message(NativeMessage::Notice(
            json!({"type":"tool_progress","tool_use_id":"one"}),
        )),
        Event::Message(NativeMessage::System(
            json!({"subtype":"task_started","tool_use_id":"one"}),
        )),
        Event::Message(NativeMessage::Result(json!({}))),
        Event::Callback {
            request_id: "check".into(),
            request: CallbackRequest::HookCallback {
                callback_id: "bcode-deny-rules".into(),
                input: json!({}),
                tool_use_id: Some("one".into()),
            },
        },
        Event::Callback {
            request_id: "ask".into(),
            request: CallbackRequest::CanUseTool {
                tool_name: "Bash".into(),
                input: json!({}),
                tool_use_id: Some("one".into()),
            },
        },
    ] {
        let mut watch = watchdog::Watch::new(4);
        watch.observe(&announcement, stream);
        watch.observe(&event, stream);
        tokio::time::advance(Duration::from_mins(60)).await;
        let before = stream.lock().unwrap().observations.len();
        assert!(!watch.tick(stream));
        assert_eq!(stream.lock().unwrap().observations.len(), before);
    }
}

#[tokio::test(start_paused = true)]
async fn background_activity_does_not_hide_the_foreground_wait_or_move_its_deadline() {
    let stream = &Mutex::new(eof_stream_fixture().2);
    let mut watch = watchdog::Watch::new(1);
    watch.observe(
        &Event::Message(NativeMessage::Assistant(json!({
            "message":{"content":[{"type":"tool_use", "name":"Bash", "id":"one"}]}
        }))),
        stream,
    );
    tokio::time::advance(Duration::from_secs(179)).await;
    let child = json!({"parent_tool_use_id":"other","event":{"type":"content_block_delta"}});
    for message in [
        NativeMessage::Assistant(child.clone()),
        NativeMessage::User(child.clone()),
        NativeMessage::Stream(child),
        NativeMessage::Notice(json!({"type":"tool_progress","tool_use_id":"other"})),
        NativeMessage::System(json!({"subtype":"task_started","tool_use_id":"other"})),
        NativeMessage::System(json!({"subtype":"task_notification","task_id":"background"})),
    ] {
        watch.observe(&Event::Message(message), stream);
    }
    assert!(!watch.tick(stream));
    assert_eq!(stream.lock().unwrap().observations.len(), 0);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(watch.tick(stream));
    assert!(!watch.tick(stream));
    assert_eq!(stream.lock().unwrap().observations.len(), 2);
    watch.observe(
        &Event::Message(NativeMessage::Notice(
            json!({"type":"tool_progress","tool_use_id":"one"}),
        )),
        stream,
    );
    assert!(
        matches!(&stream.lock().unwrap().observations.back().unwrap().kind,
        HarnessObservationKind::Vendor { namespace, detail } if namespace == bcode_harness_models::NATIVE_TOOL_WAIT_NAMESPACE && detail.is_null())
    );
}
