//! A long session against the fake Claude Code process: its memory for retries never fills up.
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
            session_id: SESSION.into(),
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
        let session = ClaudeSession::spawn_new(options, SESSION).await.unwrap();
        let prepared = prepare_stream(&session, &instance, &open, &selected, None, None)
            .await
            .unwrap();
        let target = HarnessSessionTarget::Prepared {
            session: prepared.prepared.clone(),
        };
        tokio::spawn(drain_session(session, Arc::clone(&prepared.stream), None));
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
                closed: false,
            },
        );
        Self {
            state,
            instance,
            target,
            _directory: directory,
        }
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

#[tokio::test]
async fn a_long_session_takes_every_approval_and_sends_none_twice() {
    let mut session = Session::open("approvals").await;
    let submission = HarnessSubmission {
        submission_id: "submission".into(),
        attempt_id: "00000000-0000-4000-8000-000000000001".into(),
        session_id: SESSION.into(),
        generation: 1,
        text: "ask".into(),
        placement: HarnessPlacement::NextTurn,
    };
    session
        .state
        .submit(&session.instance, &session.target, &submission)
        .await
        .unwrap();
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
    assert!(session.state.processes[SESSION].closed);
}
