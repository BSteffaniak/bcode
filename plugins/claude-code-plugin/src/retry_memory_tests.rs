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
    _directory: tempfile::TempDir,
}

impl Session {
    async fn open(case: &str) -> Self {
        let (opened, session) = Self::open_unread(case).await;
        let stream = Arc::clone(&opened.state.processes[SESSION].stream);
        tokio::spawn(drain_session(session, stream, None));
        opened
    }

    /// Open without reading what the native side sends.
    async fn open_unread(case: &str) -> (Self, ClaudeSession) {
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
        let resume =
            (case == "resume_active").then(|| bcode_harness_models::HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: SESSION.into(),
                instance_id: instance.instance_id.clone(),
                generation: 2,
                native_session_id: SESSION.into(),
                native_version: "2.1.308 (Claude Code)".into(),
            });
        let open = HarnessOpenRequest {
            context: None,
            open_id: "open".into(),
            session_id: SESSION.into(),
            generation: if resume.is_some() { 2 } else { 1 },
            working_directory: home,
            resume,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        };
        let mut options = selected
            .options(
                &instance,
                directory.path().to_owned(),
                open.resume
                    .as_ref()
                    .map(|binding| binding.native_session_id.clone()),
            )
            .unwrap();
        options
            .environment
            .0
            .insert("FAKE_CASE".into(), case.into());
        let session = if open.resume.is_some() {
            ClaudeSession::spawn(options).await.unwrap()
        } else {
            ClaudeSession::spawn_new(options, SESSION).await.unwrap()
        };
        let prepared = prepare_stream(&session, &instance, &open, &selected, None, None)
            .await
            .unwrap();
        let target = prepared.stream.lock().unwrap().normalizer.target.clone();
        let mut state = PluginState::default();
        state.processes.insert(
            SESSION.into(),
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
            _directory: directory,
        };
        (opened, session)
    }

    /// Wait until the native side asks for `request_id`, and take its observations like the host.
    async fn asked(&self, request_id: &str) {
        let stream = &self.state.processes[SESSION].stream;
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
            session_id: SESSION.into(),
            generation: self.target.generation(),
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
            session_id: SESSION.into(),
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
    drain_session(session, Arc::clone(&stream), None).await;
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

#[tokio::test]
async fn first_resumed_prompt_waits_for_the_native_turn_then_accepts_restoration() {
    let mut session = Session::open("resume_active").await;
    let client = session.state.processes[SESSION].client.clone();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while client.can_submit_next_turn() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        session.change_model("claude-opus-4-6").await,
        Err(HarnessFailure::Conflict)
    );
    // The lower-level transport checks native activity even on the first prompt.
    assert_eq!(session.submit().await, Err(HarnessFailure::Conflict));
    assert!(session.state.processes[SESSION].submissions.is_empty());
    // The fixture reports idle before answering this control.
    session.change_mode(1).await.unwrap();
    assert!(client.can_submit_next_turn());
    session.change_model("claude-opus-4-6").await.unwrap();
    session.submit().await.unwrap();
}
