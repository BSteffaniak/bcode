#![cfg(unix)]
//! Fake local processes only. These tests never invoke an installed Claude CLI.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
use bcode_claude_code::{
    BillingRoute, CallbackResponse, ClaudeSession, ControlRequest, Error, Event, IdentityState,
    LaunchOptions, Limits, NativeAuthSupport, NativeEnvironment, Refusal, SettingsInheritance,
    Settlement, SettlementSupport, auth_status,
};
use std::{collections::BTreeMap, time::Duration};

struct Fake {
    _directory: tempfile::TempDir,
    options: LaunchOptions,
}
impl Fake {
    fn new(case: &str) -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        // Never write an executable inode while parallel tests can spawn processes.
        // Only cwd/config/environment are per-test; the source fixture stays read-only.
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-claude.sh");
        assert!(path.is_file(), "checked-in fake CLI fixture");
        let mut env = BTreeMap::new();
        env.insert("FAKE_CASE".to_owned(), case.to_owned());
        let options = LaunchOptions {
            executable: path,
            expected_version: "2.1.308 (Claude Code)".to_owned(),
            cwd: directory.path().to_owned(),
            config_directory: directory.path().join("auth"),
            environment: NativeEnvironment(env),
            billing_route: BillingRoute::NativeAccount,
            settings: SettingsInheritance::ExplicitSources,
            setting_sources: vec![],
            resume_session_id: None,
            append_system_prompt: None,
            allowed_tools: Vec::new(),
            settlement_support: SettlementSupport::VerifiedSessionState,
            auth_support: NativeAuthSupport::VerifiedStatusAndLogin,
            limits: Limits {
                request_timeout: Duration::from_secs(2),
                ..Limits::default()
            },
        };
        Self {
            _directory: directory,
            options,
        }
    }
    async fn start(&self) -> ClaudeSession {
        let session = ClaudeSession::spawn(self.options.clone())
            .await
            .expect("spawn");
        session.client().initialize().await.expect("initialize");
        session
    }
}
async fn receive(session: &mut ClaudeSession) -> Result<Event, Error> {
    tokio::time::timeout(Duration::from_secs(4), session.next_event())
        .await
        .expect("bounded receive")
}
async fn settled(session: &mut ClaudeSession) {
    for _ in 0..24 {
        if matches!(
            receive(session).await.expect("event"),
            Event::Settlement(Settlement::Settled)
        ) {
            return;
        }
    }
    panic!("no authoritative settlement marker");
}

#[tokio::test(flavor = "current_thread")]
async fn uuid_wire_submission_emits_reply_and_result_evidence_before_raw_frames() {
    use bcode_claude_code::{AttributionStage, NativeMessage, SubmissionUuid};
    let fake = Fake::new("attribution");
    let mut session = fake.start().await;
    let client = session.client();
    let uuid = SubmissionUuid::new("00000000-0000-4000-8000-000000000001".into()).unwrap();
    client
        .submit_with_uuid("hello", None, uuid.clone())
        .await
        .unwrap();
    let mut stages = Vec::new();
    let mut saw_notice = false;
    let mut saw_settlement = false;
    for _ in 0..16 {
        match receive(&mut session).await.unwrap() {
            Event::Attribution(evidence) => {
                assert_eq!(evidence.primary, uuid);
                assert_eq!(evidence.consumed, vec![uuid.clone()]);
                stages.push(evidence.stage);
            }
            Event::Message(NativeMessage::Assistant(_)) => {
                assert_eq!(stages, [AttributionStage::Reply]);
            }
            Event::Message(NativeMessage::Result(_)) => assert_eq!(stages.len(), 2),
            Event::Message(NativeMessage::Notice(_)) => saw_notice = true,
            Event::Settlement(Settlement::Settled) => {
                saw_settlement = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_settlement && saw_notice);
    assert_eq!(
        stages,
        [
            AttributionStage::Reply,
            AttributionStage::Result {
                is_error: false,
                queued_turn_count: Some(0)
            }
        ]
    );
    assert!(client.submit_with_uuid("hello", None, uuid).await.is_err());
    assert!(client.submit("legacy", None).await.is_err());
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn result_then_idle_settles_but_interrupt_ack_is_not_settlement() {
    let fake = Fake::new("normal");
    let mut session = fake.start().await;
    let client = session.client();
    assert_eq!(client.settlement(), Settlement::Running);
    client.interrupt().await.expect("ack");
    assert_eq!(client.settlement(), Settlement::Running);
    client.submit("hello", None).await.expect("written");
    settled(&mut session).await;
    session.close().await;
    assert_eq!(client.settlement(), Settlement::Uncertain);
}
#[tokio::test(flavor = "current_thread")]
async fn background_task_keeps_result_and_idle_from_settling() {
    let fake = Fake::new("background");
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    for _ in 0..3 {
        let _ = receive(&mut session).await.expect("message");
    }
    assert_ne!(session.settlement(), Settlement::Settled);
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn task_completion_followup_result_and_idle_settle() {
    let fake = Fake::new("followup");
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    settled(&mut session).await;
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn callbacks_are_concurrent_and_cancelled_ids_cannot_be_answered() {
    let fake = Fake::new("callbacks");
    let mut session = fake.start().await;
    let client = session.client();
    client.submit("ask", None).await.expect("submit");
    assert!(
        matches!(receive(&mut session).await.expect("callback"), Event::Callback { request_id, .. } if request_id == "a")
    );
    assert!(
        matches!(receive(&mut session).await.expect("callback"), Event::Callback { request_id, .. } if request_id == "b")
    );
    assert!(
        matches!(receive(&mut session).await.expect("cancel"), Event::CallbackCancelled { request_id } if request_id == "a")
    );
    assert!(matches!(
        client
            .respond(
                "a",
                CallbackResponse::Deny {
                    message: "no".into(),
                    interrupt: false
                }
            )
            .await,
        Err(Error::StaleCallback)
    ));
    client
        .respond(
            "b",
            CallbackResponse::Hook {
                output: serde_json::json!({}),
            },
        )
        .await
        .expect("independent response");
    assert!(matches!(
        client.respond("b", CallbackResponse::Error).await,
        Err(Error::StaleCallback)
    ));
    session.close().await;
}
/// Codes of the skipped-frame notices among `events`.
fn skipped_codes(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Message(bcode_claude_code::NativeMessage::Notice(value))
                if value["type"] == bcode_claude_code::ADAPTER_NOTICE_TYPE =>
            {
                value["code"].as_str().map(ToOwned::to_owned)
            }
            _ => None,
        })
        .collect()
}
/// Receive until settlement, returning everything received before it.
async fn until_settled(session: &mut ClaudeSession) -> Vec<Event> {
    let mut received = Vec::new();
    for _ in 0..64 {
        let event = receive(session).await.expect("the session stays connected");
        if matches!(event, Event::Settlement(Settlement::Settled)) {
            return received;
        }
        received.push(event);
    }
    panic!("no settlement after skipped frames");
}
#[tokio::test(flavor = "current_thread")]
async fn unknown_state_is_skipped_and_the_session_continues() {
    let fake = Fake::new("unknown");
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    let mut received = Vec::new();
    while !skipped_codes(&received).contains(&"unreadable_lifecycle".to_owned()) {
        received.push(receive(&mut session).await.expect("still connected"));
    }
    assert_ne!(session.settlement(), Settlement::Uncertain);
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn frames_the_adapter_does_not_know_never_end_the_session() {
    let mut fake = Fake::new("tolerant");
    fake.options.limits.frame_bytes = 512;
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    let received = until_settled(&mut session).await;
    let codes = skipped_codes(&received);
    for code in [
        "unreadable_frame",
        "unreadable_lifecycle",
        "unsupported_control_request",
        "oversized_frame",
    ] {
        assert!(codes.contains(&code.to_owned()), "{code} in {codes:?}");
    }
    // Progress, keep-alive and newer frame kinds are relayed as they are.
    let relayed = received
        .iter()
        .filter_map(|event| match event {
            Event::Message(bcode_claude_code::NativeMessage::Notice(value)) => {
                value["type"].as_str().map(ToOwned::to_owned)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    for kind in ["tool_progress", "keep_alive", "future_frame_kind"] {
        assert!(relayed.contains(&kind.to_owned()), "{kind} in {relayed:?}");
    }
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn a_consumer_that_stops_draining_is_an_explicit_capacity_fault() {
    let mut fake = Fake::new("overflow");
    fake.options.limits.frame_bytes = 512;
    fake.options.limits.queued_event_bytes = 1024;
    let mut session = fake.start().await;
    let _ = session.client().submit("start", None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut capacity = false;
    for _ in 0..64 {
        if matches!(receive(&mut session).await, Err(Error::Capacity)) {
            capacity = true;
            break;
        }
    }
    assert!(capacity);
    assert_eq!(session.settlement(), Settlement::Uncertain);
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn an_oversized_frame_is_skipped_not_fatal() {
    let mut fake = Fake::new("oversized");
    fake.options.limits.frame_bytes = 512;
    let mut session = fake.start().await;
    let _ = session.client().submit("start", None).await;
    let event = receive(&mut session).await.expect("still connected");
    assert_eq!(skipped_codes(&[event]), ["oversized_frame"]);
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn stderr_is_drained_while_stdout_and_control_remain_live() {
    let fake = Fake::new("stderr");
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    settled(&mut session).await;
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn explicit_resume_and_auth_share_config_namespace() {
    let mut fake = Fake::new("resume");
    fake.options.resume_session_id = Some("native-123".into());
    let status = auth_status(&fake.options).await.expect("local auth status");
    assert_eq!(status.config_directory, fake.options.config_directory);
    let mut session = fake.start().await;
    session
        .client()
        .submit("resume", Some("native-123"))
        .await
        .expect("submit");
    settled(&mut session).await;
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn ambiguous_process_exit_never_becomes_success() {
    let fake = Fake::new("eof");
    let mut session = fake.start().await;
    let _ = session.client().submit("start", None).await;
    for _ in 0..4 {
        if receive(&mut session).await.is_err() {
            break;
        }
    }
    assert_eq!(session.settlement(), Settlement::Uncertain);
    session.close().await;
}
#[tokio::test(flavor = "current_thread")]
async fn unverified_mode_never_settles_and_a_selected_api_key_cannot_be_replaced() {
    let mut fake = Fake::new("normal");
    fake.options.settlement_support = SettlementSupport::Unknown;
    let mut session = fake.start().await;
    session
        .client()
        .submit("start", None)
        .await
        .expect("submit");
    let _ = receive(&mut session).await.expect("result");
    let _ = receive(&mut session).await.expect("idle");
    assert_eq!(session.settlement(), Settlement::Unsupported);
    session.close().await;
    fake.options.billing_route = BillingRoute::ApiKey;
    for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        fake.options
            .environment
            .0
            .insert(name.into(), "not-a-real-key".into());
    }
    assert!(matches!(
        ClaudeSession::spawn(fake.options).await,
        Err(Error::InvalidConfiguration(_))
    ));
}
#[tokio::test(flavor = "current_thread")]
async fn abandoned_request_does_not_block_other_requests_or_retry_itself() {
    let fake = Fake::new("normal");
    let session = fake.start().await;
    let client = session.client();
    let ticket = client
        .request(ControlRequest::SetModel {
            model: "fake-model".into(),
        })
        .await
        .expect("request");
    ticket.cancel();
    // The abandoned request was rust_2; no automatic replay creates rust_3.
    assert_eq!(
        client
            .request(ControlRequest::Interrupt)
            .await
            .expect("request")
            .request_id(),
        "rust_3"
    );
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn new_session_requires_native_confirmation_of_requested_uuid() {
    let fake = Fake::new("identity_confirm");
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let mut session = ClaudeSession::spawn_new(fake.options, uuid)
        .await
        .expect("spawn new");
    let client = session.client();
    client
        .initialize()
        .await
        .expect("control ready without native identity");
    assert!(client.is_control_ready());
    assert_eq!(
        client.identity_state(),
        IdentityState::Prepared {
            requested_session_id: uuid.into()
        }
    );
    assert!(matches!(
        client
            .submit("wrong association", Some("other-native"))
            .await,
        Err(Error::SessionIdentity)
    ));
    client
        .submit("actual authorized task", Some(uuid))
        .await
        .expect("first delivery allowed");
    let identity = client
        .wait_session_identity()
        .await
        .expect("first native init");
    assert_eq!(identity.native_session_id, uuid);
    assert!(
        matches!(client.identity_state(), IdentityState::Confirmed { native_session_id } if native_session_id == uuid)
    );
    assert!(matches!(
        receive(&mut session).await.expect("init observation"),
        Event::Message(bcode_claude_code::NativeMessage::System(_))
    ));
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_ended_process_still_tells_which_conversation_it_reported() {
    let fake = Fake::new("identity_exit");
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let session = ClaudeSession::spawn_new(fake.options, uuid)
        .await
        .expect("spawn new");
    let client = session.client();
    client.initialize().await.expect("control ready");
    assert_eq!(client.reported_session_id(), None);
    let _ = client.submit("task", None).await;
    client.wait_reaped().await.expect("the process ends");
    assert_eq!(client.identity_state(), IdentityState::Uncertain);
    assert_eq!(client.reported_session_id().as_deref(), Some(uuid));
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn create_and_resume_mismatches_fail_on_first_native_init() {
    for resume in [false, true] {
        let mut fake = Fake::new("identity_mismatch");
        let mut session = if resume {
            fake.options.resume_session_id = Some("native-123".into());
            ClaudeSession::spawn(fake.options)
                .await
                .expect("resume process")
        } else {
            ClaudeSession::spawn_new(fake.options, "550e8400-e29b-41d4-a716-446655440000")
                .await
                .expect("create process")
        };
        let client = session.client();
        client
            .initialize()
            .await
            .expect("control readiness is not identity");
        assert!(matches!(
            client.identity_state(),
            IdentityState::Prepared { .. }
        ));
        let _ = client.submit("actual task", None).await;
        assert!(matches!(
            receive(&mut session).await,
            Err(Error::SessionIdentity)
        ));
        assert_eq!(client.identity_state(), IdentityState::Uncertain);
        assert_eq!(client.reported_session_id(), None);
        assert!(client.submit("must not replay", None).await.is_err());
        session.close().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn missing_native_identity_cannot_be_replaced_by_requested_uuid() {
    // Keep the shared 2s bound: the same limit also governs the version probe,
    // `auth status` and the initialize round trip, which must not be raced
    // against process-spawn latency. Only the identity wait is expected to expire.
    let fake = Fake::new("identity_missing");
    let session = ClaudeSession::spawn_new(fake.options, "550e8400-e29b-41d4-a716-446655440000")
        .await
        .expect("create process");
    assert!(matches!(
        session.client().initialize_session().await,
        Err(Error::SessionIdentity)
    ));
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn sdk_host_idle_before_result_is_valid_settlement_order() {
    let fake = Fake::new("idle_first");
    let mut session = fake.start().await;
    session
        .client()
        .submit("actual task", None)
        .await
        .expect("submit");
    settled(&mut session).await;
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn creation_uuid_and_resume_are_mutually_exclusive() {
    let mut fake = Fake::new("normal");
    fake.options.resume_session_id = Some("native-123".into());
    assert!(matches!(
        ClaudeSession::spawn_new(fake.options, "550e8400-e29b-41d4-a716-446655440000").await,
        Err(Error::InvalidConfiguration(_))
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn version_drift_launches_with_probed_version_but_unparseable_output_fails_closed() {
    let mut fake = Fake::new("normal");
    fake.options
        .environment
        .0
        .insert("FAKE_VERSION".into(), "2.9.0 (Claude Code)".into());
    let session = fake.start().await;
    assert_eq!(session.client().native_version(), "2.9.0 (Claude Code)");
    assert!(!bcode_claude_code::is_tested_version(
        session.client().native_version()
    ));
    session.close().await;
    for output in [
        "fake-claude 1",
        "wrapper 2.1.308 (Claude Code)",
        "2.1 (Claude Code)",
    ] {
        let mut fake = Fake::new("normal");
        fake.options
            .environment
            .0
            .insert("FAKE_VERSION".into(), output.into());
        assert!(matches!(
            ClaudeSession::spawn(fake.options).await,
            Err(Error::VersionMismatch)
        ));
    }
    // Output exactly equal to the configured expected value still launches, untested.
    let mut fake = Fake::new("normal");
    fake.options.expected_version = "fake-claude 1".into();
    fake.options
        .environment
        .0
        .insert("FAKE_VERSION".into(), "fake-claude 1".into());
    let session = fake.start().await;
    assert_eq!(session.client().native_version(), "fake-claude 1");
    assert!(!bcode_claude_code::is_tested_version(
        session.client().native_version()
    ));
    session.close().await;
    let fake = Fake::new("normal");
    let session = fake.start().await;
    assert!(bcode_claude_code::is_tested_version(
        session.client().native_version()
    ));
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn model_and_permission_mode_switch_between_turns_after_native_acknowledgment() {
    use bcode_claude_code::{PermissionMode, available_models};
    let fake = Fake::new("configure");
    let mut session = ClaudeSession::spawn(fake.options.clone())
        .await
        .expect("spawn");
    let client = session.client();
    let initialize = client.initialize().await.expect("initialize");
    let models = available_models(&initialize).expect("advertised models");
    assert_eq!(models.len(), 2);
    client.submit("first turn", None).await.expect("submit");
    // An unadvertised key never reaches the native process.
    assert!(matches!(
        client.select_model(&models, "unadvertised").await,
        Err(Error::InvalidConfiguration(_))
    ));
    settled(&mut session).await;
    assert!(client.can_submit_next_turn());
    let selected = client
        .select_model(&models, "sonnet")
        .await
        .expect("switch");
    assert_eq!(selected.requested, "sonnet");
    assert_eq!(selected.effective.as_deref(), Some("claude-sonnet-4-6"));
    // Neither does the list have the full ID of a model that Claude Code takes.
    let selected = client
        .select_model(&models, "claude-opus-4-6")
        .await
        .expect("switch to a full ID");
    assert_eq!(selected.effective.as_deref(), Some("claude-opus-4-6"));
    // Native rejection is reported without terminating the session.
    assert!(matches!(
        client.select_model(&models, "claude-opus-4-1").await,
        Err(Error::Refused(Refusal::UnknownModel))
    ));
    assert!(client.is_control_ready());
    for mode in [
        PermissionMode::Plan,
        PermissionMode::AcceptEdits,
        PermissionMode::Default,
    ] {
        client.set_permission_mode(mode).await.expect("mode");
    }
    client.submit("second turn", None).await.expect("submit");
    settled(&mut session).await;
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn model_switch_is_rejected_while_a_foreground_turn_is_active() {
    use bcode_claude_code::available_models;
    let fake = Fake::new("background");
    let session = ClaudeSession::spawn(fake.options.clone())
        .await
        .expect("spawn");
    let client = session.client();
    let initialize = client.initialize().await.expect("initialize");
    let models = available_models(&initialize).expect("advertised models");
    client.submit("start", None).await.expect("submit");
    assert!(!client.can_submit_next_turn());
    assert!(matches!(
        client.select_model(&models, "sonnet").await,
        Err(Error::InvalidConfiguration(_))
    ));
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_full_model_id_that_is_not_listed_is_used_when_claude_code_takes_it() {
    let start = async || {
        let fake = Fake::new("configure");
        let session = ClaudeSession::spawn(fake.options.clone())
            .await
            .expect("spawn");
        let initialize = session.client().initialize().await.expect("initialize");
        (fake, session, initialize)
    };
    let (_fake, session, _) = start().await;
    let client = session.client();
    for (model, taken) in [
        ("claude-opus-4-6", true),
        ("claude-opus-4-1", false),
        ("opus-of-tomorrow", false),
    ] {
        let answer = client.takes_unlisted_model(model).await.expect("an answer");
        assert_eq!(answer, taken, "{model}");
    }
    // Not to know is no answer.
    let busy = client.takes_unlisted_model("claude-busy-1").await;
    assert!(matches!(busy, Err(Error::Refused(Refusal::Other))));
    let silent = client.takes_unlisted_model("claude-silent-1").await;
    assert!(matches!(silent, Err(Error::Uncertain)));
    session.close().await;

    let (_fake, session, initialize) = start().await;
    let client = session.client();
    let selected = client
        .select_model_before_prompt(&initialize, "claude-opus-4-6")
        .await
        .expect("a model that it takes");
    assert_eq!(selected.effective.as_deref(), Some("claude-opus-4-6"));
    session.close().await;

    let (_fake, session, initialize) = start().await;
    let client = session.client();
    let refused = client
        .select_model_before_prompt(&initialize, "claude-opus-4-1")
        .await;
    assert!(refused.is_err());
    // Nothing can be sent to another model instead.
    assert!(!client.is_control_ready());
    session.close().await;
}
