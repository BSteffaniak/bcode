//! Offline integration tests against the deterministic fake ACP server fixture.
#![cfg(unix)]

use bcode_antigravity_harness_plugin::AntigravityHarness;
use bcode_antigravity_harness_plugin::auth;
use bcode_antigravity_harness_plugin::session::AcpSession;
use bcode_antigravity_harness_plugin::transport::{
    AcpError, Clock, Launch, Readiness, probe_version, run_bounded_cli, run_models,
};
use bcode_harness_mcp_bridge::Queue as ToolQueue;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessAuthBinding, HarnessAuthCustody,
    HarnessCompleteness, HarnessConfigureRequest, HarnessConnectivity, HarnessControlRequest,
    HarnessExecutionEvent, HarnessFailure, HarnessInstance, HarnessModelSelection,
    HarnessModelsRequest, HarnessModelsRequestKind, HarnessModelsResponseKind, HarnessObservation,
    HarnessObservationKind, HarnessObserveRequest, HarnessOpenRequest, HarnessPermissionMode,
    HarnessPlacement, HarnessRequest, HarnessRequestKind, HarnessResponse, HarnessResponseValue,
    HarnessServiceResponseKind, HarnessSessionBinding, HarnessSessionSetting, HarnessSessionTarget,
    HarnessSubmission, HarnessTerminalDisposition, HarnessUsageLimit, MANAGED_TOOL_BRIDGE_VERSION,
    ManagedToolAdvertisement, ManagedToolOperation, ManagedToolOutcome, ManagedToolQueueRequest,
    ManagedToolQueueResponse, ManagedToolQueueScope, ManagedToolResponse,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bcode_provider_auth_models::managed::AuthReadiness;
use serde_json::{Value, json};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One executable wrapper per test binary, written before any test spawns a process: writing
/// an executable while another test thread forks can make its exec fail with `ETXTBSY`.
fn fake_agy_script(_dir: &Path) -> PathBuf {
    static WRAPPER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    WRAPPER
        .get_or_init(|| {
            let fixture =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp_server.py");
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("antigravity-fake-agy-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("wrapper dir");
            let wrapper = dir.join("agy");
            let body = format!("#!/bin/sh\nexec python3 {fixture:?} \"$@\"\n");
            std::fs::write(&wrapper, body).expect("write wrapper");
            let mut perms = std::fs::metadata(&wrapper).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&wrapper, perms).expect("chmod");
            wrapper
        })
        .clone()
}

/// A clock only the test moves. Deadlines judged by it (request timeouts, the cancellation
/// grace) never pass on their own, however slowly a loaded machine starts the fake `agy`.
#[derive(Clone)]
struct HeldClock(Arc<Mutex<Instant>>);

impl HeldClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn clock(&self) -> Clock {
        let now = Arc::clone(&self.0);
        Clock::injected(move || *now.lock().expect("held clock"))
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().expect("held clock") += by;
    }
}

/// A launch of the fake `agy` judged by a clock that never moves.
fn test_launch(dir: &Path) -> Launch {
    test_launch_with(dir, &HeldClock::new())
}

fn test_launch_with(dir: &Path, clock: &HeldClock) -> Launch {
    let exe = fake_agy_script(dir);
    let gemini_dir = dir.join("gemini");
    std::fs::create_dir_all(&gemini_dir).expect("mkdir gemini");
    Launch {
        executable: exe,
        gemini_dir,
        working_directory: dir.to_path_buf(),
        timeout: Duration::from_secs(10),
        clock: clock.clock(),
        instructions: None,
    }
}

/// A harness whose native processes are judged by a clock that never moves.
fn test_harness() -> AntigravityHarness {
    AntigravityHarness::with_clock(HeldClock::new().clock())
}

/// Wait until the supervisor reaped the native process. Closing stdin ends the fake `agy`.
fn wait_reaped(reaped: &std::sync::atomic::AtomicBool) {
    while !reaped.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn initial_binding() -> HarnessSessionBinding {
    HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: "bcode-sess-1".into(),
        instance_id: "antigravity".into(),
        native_session_id: "open-1".into(),
        native_version: "unverified-acp-v1".into(),
        generation: 1,
    }
}

/// Observe until `pred` holds, or until the transport closed and nothing more is queued (no
/// later observation can arrive then).
fn drain_until<F>(session: &mut AcpSession, mut pred: F) -> Vec<HarnessObservation>
where
    F: FnMut(&[HarnessObservation]) -> bool,
{
    let mut all = Vec::new();
    loop {
        let connected = session.is_connected();
        let (batch, _) = session.observe(16).expect("observe");
        let drained = batch.is_empty();
        all.extend(batch);
        if pred(&all) || (!connected && drained) {
            return all;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn version_models_and_auth_readiness_work_against_fake_acp() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());

    assert_eq!(probe_version(&launch).expect("version"), "1.5.15");
    let models_out = run_models(&launch).expect("models");
    assert!(models_out.contains("gemini-4-neon-high\tGemini 4 Neon (High)"));

    let auth_binding = HarnessAuthBinding {
        provider_id: "bcode.antigravity".into(),
        profile: "native".into(),
        credential_namespace: launch.gemini_dir.to_string_lossy().into_owned(),
        custody: HarnessAuthCustody::NativeManaged,
    };
    let ready = auth::inspect_status(&launch, &auth_binding).expect("ready status");
    assert_eq!(ready.readiness, AuthReadiness::Ready);

    // Mark namespace unauthenticated and confirm non-mutating LoginRequired detection.
    std::fs::write(launch.gemini_dir.join("UNAUTH"), b"1").expect("mark unauth");
    let unauth = auth::inspect_status(&launch, &auth_binding).expect("unauth status");
    assert_eq!(unauth.readiness, AuthReadiness::LoginRequired);
}

#[test]
fn open_streaming_configure_permission_cancel_and_resume_lifecycle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());

    let mut session = AcpSession::open_with_model(
        &launch,
        initial_binding(),
        false,
        Some("gemini-4-neon-medium"),
    )
    .expect("open with selected model");
    assert_eq!(session.binding().native_version, "1.5.15");
    assert_eq!(session.model(), Some("gemini-4-neon-medium"));

    // Mid-session mode switch
    session
        .configure(&HarnessSessionSetting::PermissionMode {
            mode: HarnessPermissionMode::Plan,
        })
        .expect("set_mode plan");

    // First turn with streaming thought + text + usage + SubmissionTerminal
    let sub1 = HarnessSubmission {
        submission_id: "sub-1".into(),
        attempt_id: "att-1".into(),
        session_id: "bcode-sess-1".into(),
        generation: 1,
        text: "hello world".into(),
        placement: HarnessPlacement::NextTurn,
    };
    let receipt = session.submit(&sub1).expect("submit 1");
    assert!(receipt.native_request_id.is_some());
    // Idempotent retry returns exact receipt
    assert_eq!(session.submit(&sub1).expect("retry 1"), receipt);

    let obs = drain_until(&mut session, |all| {
        all.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { .. }
                }
            )
        })
    });
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Reasoning { text, .. } if text == "thinking..."
    )));
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == "Echo(gemini-4-neon-medium,plan): hello world"
    )));
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..
        }
    )));
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                disposition: HarnessTerminalDisposition::Completed,
                ..
            }
        }
    )));

    // Second turn: permission callback -> approve -> tool result + DONE_APPROVED
    let sub2 = HarnessSubmission {
        submission_id: "sub-2".into(),
        attempt_id: "att-2".into(),
        session_id: "bcode-sess-1".into(),
        generation: 1,
        text: "TRIGGER_PERMISSION".into(),
        placement: HarnessPlacement::NextTurn,
    };
    session.submit(&sub2).expect("submit 2");
    let perm_obs = drain_until(&mut session, |all| {
        all.iter()
            .any(|o| matches!(&o.kind, HarnessObservationKind::Interaction { .. }))
    });
    let request_id = perm_obs
        .iter()
        .find_map(|o| match &o.kind {
            HarnessObservationKind::Interaction { interaction } => {
                Some(interaction.request_id.clone())
            }
            _ => None,
        })
        .expect("permission interaction");

    // Busy while permission pending
    let sub_busy = HarnessSubmission {
        submission_id: "sub-busy".into(),
        attempt_id: "att-busy".into(),
        session_id: "bcode-sess-1".into(),
        generation: 1,
        text: "should fail".into(),
        placement: HarnessPlacement::NextTurn,
    };
    assert_eq!(session.submit(&sub_busy), Err(AcpError::Busy));

    session
        .respond(&HarnessResponse {
            response_id: "resp-1".into(),
            request_id,
            session_id: "bcode-sess-1".into(),
            generation: 1,
            value: HarnessResponseValue::Approval {
                approved: true,
                reason: None,
            },
        })
        .expect("approve permission");

    let after_perm = drain_until(&mut session, |all| {
        all.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { .. }
                }
            )
        })
    });
    assert!(after_perm.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::ToolResult {
            is_error: false,
            ..
        }
    )));
    assert!(after_perm.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == "DONE_APPROVED"
    )));

    // Third turn: interrupt cancels pending permission and emits InteractionWithdrawn + Interrupted
    let sub3 = HarnessSubmission {
        submission_id: "sub-3".into(),
        attempt_id: "att-3".into(),
        session_id: "bcode-sess-1".into(),
        generation: 1,
        text: "TRIGGER_CANCEL".into(),
        placement: HarnessPlacement::NextTurn,
    };
    session.submit(&sub3).expect("submit 3");
    let _ = drain_until(&mut session, |all| {
        all.iter()
            .any(|o| matches!(&o.kind, HarnessObservationKind::Interaction { .. }))
    });
    session.interrupt_active(1, None).expect("interrupt");
    let cancel_obs = drain_until(&mut session, |all| {
        all.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal {
                        disposition: HarnessTerminalDisposition::Interrupted,
                        ..
                    }
                }
            )
        })
    });
    assert!(
        cancel_obs
            .iter()
            .any(|o| matches!(&o.kind, HarnessObservationKind::InteractionWithdrawn { .. }))
    );

    // Close and verify physical reap, then resume exact sessionId in generation 2
    let mut resume_binding = session.binding().clone();
    let reaped = session.reap_flag();
    session.send_close();
    drop(session);
    wait_reaped(&reaped);
    assert!(reaped.load(std::sync::atomic::Ordering::SeqCst));

    resume_binding.generation = 2;
    let resumed =
        AcpSession::open_with_model(&launch, resume_binding.clone(), true, None).expect("resume");
    assert_eq!(
        resumed.binding().native_session_id,
        resume_binding.native_session_id
    );
    assert_eq!(resumed.binding().generation, 2);
}

fn submission(id: &str, text: &str) -> HarnessSubmission {
    HarnessSubmission {
        submission_id: id.into(),
        attempt_id: format!("att-{id}"),
        session_id: "bcode-sess-1".into(),
        generation: 1,
        text: text.into(),
        placement: HarnessPlacement::NextTurn,
    }
}

fn is_disconnect_status(observation: &HarnessObservation) -> bool {
    matches!(
        &observation.kind,
        HarnessObservationKind::Status { status }
            if status.connectivity == HarnessConnectivity::Disconnected
    )
}

/// Observe until the disconnect status arrives, recording every page's completeness.
fn drain_until_disconnect(
    session: &mut AcpSession,
) -> (Vec<HarnessObservation>, Vec<HarnessCompleteness>) {
    let mut all = Vec::new();
    let mut completeness = Vec::new();
    loop {
        let (batch, page) = session.observe(8).expect("observe");
        completeness.push(page);
        all.extend(batch);
        if all.iter().any(is_disconnect_status) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (all, completeness)
}

#[test]
fn ignored_cancel_reaps_only_the_unresponsive_child_without_observation_or_settlement() {
    let stuck_dir = tempfile::tempdir().expect("tempdir");
    let responsive_dir = tempfile::tempdir().expect("tempdir");
    let clock = HeldClock::new();
    let stuck_launch = test_launch_with(stuck_dir.path(), &clock);
    let responsive_launch = test_launch_with(responsive_dir.path(), &clock);
    let open = |launch: &Launch| {
        AcpSession::open_with_model(launch, initial_binding(), false, None).expect("open")
    };
    let mut stuck = open(&stuck_launch);
    let mut responsive = open(&responsive_launch);
    responsive
        .submit(&submission("finish", "FINISH_ON_CANCEL"))
        .expect("prompt");
    responsive.interrupt_active(1, None).expect("cancel");
    stuck
        .submit(&submission("stuck", "IGNORE_CANCEL"))
        .expect("prompt");
    let reaped = stuck.reap_flag();
    stuck.interrupt_active(1, None).expect("cancel");
    assert_eq!(stuck.status().activity, HarnessActivity::Running);

    // Neither session is pumped until both cancellation deadlines have passed. The clock moves
    // past them once the stuck agy read its cancel and the responsive one's reply was read
    // (its prompt sends nothing else, so anything queued is that reply).
    while !stuck_launch.gemini_dir.join("cancel_seen").exists()
        || responsive.transport_readiness() == Readiness::Idle
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    clock.advance(Duration::from_secs(60));
    wait_reaped(&reaped);
    assert_lost_turn(&mut stuck);

    let (events, _) = responsive.observe(16).expect("observe reply");
    assert!(events.iter().any(|o| matches!(
        o.kind,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                disposition: HarnessTerminalDisposition::Completed,
                ..
            }
        }
    )));
    assert!(responsive.is_connected());
}

#[test]
fn process_loss_mid_turn_reports_a_gap_and_no_invented_outcome() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    session
        .submit(&submission("crash", "TRIGGER_CRASH"))
        .expect("submit");

    assert_lost_turn(&mut session);
}

fn assert_lost_turn(session: &mut AcpSession) {
    let (observations, completeness) = drain_until_disconnect(session);
    assert!(observations.iter().any(is_disconnect_status));
    assert!(completeness.contains(&HarnessCompleteness::Gap));
    assert!(!observations.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal { .. }
        }
    )));
    let status = session.status();
    assert_eq!(status.connectivity, HarnessConnectivity::Disconnected);
    assert_eq!(status.activity, HarnessActivity::Unknown);
}

#[test]
fn output_received_before_exit_is_normalized_before_the_disconnect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    session
        .submit(&submission("burst", "TRIGGER_BURST_EXIT"))
        .expect("submit");

    let (observations, _) = drain_until_disconnect(&mut session);
    let terminal = observations
        .iter()
        .position(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal {
                        disposition: HarnessTerminalDisposition::Completed,
                        ..
                    }
                }
            )
        })
        .expect("terminal outcome survives the exit");
    let disconnect = observations
        .iter()
        .position(is_disconnect_status)
        .expect("disconnect");
    assert!(terminal < disconnect);
    let expected = "x".repeat(200);
    assert!(observations.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if *text == expected
    )));
}

#[test]
fn acp_tool_kind_names_native_tools_without_an_explicit_name() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    session
        .submit(&submission("perm", "TRIGGER_PERMISSION"))
        .expect("submit");
    let observations = drain_until(&mut session, |all| {
        all.iter()
            .any(|o| matches!(&o.kind, HarnessObservationKind::Interaction { .. }))
    });
    assert!(observations.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Tool { name, .. } if name == "execute"
    )));
    assert!(observations.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Interaction { interaction }
            if interaction.tool_name.as_deref() == Some("execute")
    )));
}

fn observe_turn(
    session: &mut AcpSession,
    submission: &HarnessSubmission,
) -> (String, Vec<HarnessObservation>) {
    let receipt = session.submit(submission).expect("submit");
    (
        receipt.native_request_id.expect("native request"),
        drain_turn(session),
    )
}

fn drain_turn(session: &mut AcpSession) -> Vec<HarnessObservation> {
    drain_until(session, |all| {
        all.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { .. }
                }
            )
        })
    })
}

#[test]
fn quota_only_reply_waits_and_the_same_session_can_continue_after_reset() {
    check_quota_continuation("QUOTA");
}

#[test]
fn quota_after_long_narration_and_a_completed_tool_waits_without_replay() {
    check_quota_continuation("TOOL_QUOTA");
}

fn check_quota_continuation(prompt: &str) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut session =
        AcpSession::open_with_model(&test_launch(tmp.path()), initial_binding(), false, None)
            .unwrap();
    let request = session
        .submit(&submission("assignment", prompt))
        .unwrap()
        .native_request_id
        .unwrap();
    // Bracket just the observation that converts the countdown, excluding startup,
    // prompt delivery and time spent waiting for earlier chunks.
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let (before, after) = loop {
        assert!(Instant::now() < deadline, "missing quota terminal");
        let before = now();
        let (batch, _) = session.observe(16).unwrap();
        let after = now();
        let terminal = batch.iter().any(|o| {
            matches!(
                o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { .. }
                }
            )
        });
        events.extend(batch);
        if terminal {
            break (before, after);
        }
        assert!(session.is_connected());
        std::thread::sleep(Duration::from_millis(10));
    };
    if prompt == "TOOL_QUOTA" {
        assert!(events.iter().any(|o| matches!(&o.kind,
            HarnessObservationKind::Text { text, .. } if text.len() > 512
        )));
        assert!(events.iter().any(|o| matches!(&o.kind,
            HarnessObservationKind::ToolResult { native_tool_id, is_error: false, .. }
                if native_tool_id == "inspect"
        )));
    }
    let limits: Vec<_> = events
        .iter()
        .filter_map(|o| HarnessUsageLimit::from_observation(&o.kind))
        .collect();
    let [limit] = limits.as_slice() else {
        panic!("expected one usage limit")
    };
    let reset = u128::from(limit.resets_at_ms.unwrap());
    assert!((before + 1000..=after + 1000).contains(&reset));
    assert!(
        !events
            .iter()
            .any(|o| matches!(o.kind, HarnessObservationKind::Result { .. }))
    );
    assert!(events.windows(2).any(|pair| {
        pair[0].native_correlations.contains(&request)
            && HarnessUsageLimit::from_observation(&pair[0].kind).is_some()
            && matches!(&pair[1].kind, HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal {
                    attempt, disposition: HarnessTerminalDisposition::Failed, output: None, ..
                }
            } if attempt.submission_id == "assignment")
    }));

    std::thread::sleep(Duration::from_secs(1));
    let (_, continued) = observe_turn(&mut session, &submission("continue", "Go on"));
    assert!(continued.iter().any(|o| {
        matches!(
            &o.kind,
            HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal {
                    disposition: HarnessTerminalDisposition::Completed,
                    output: Some(text),
                    ..
                }
            } if text.ends_with("Go on")
        )
    }));
    let prompts = std::fs::read_to_string(tmp.path().join("prompts.jsonl")).unwrap();
    assert_eq!(
        prompts
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>(),
        [json!([prompt]), json!(["Go on"])]
    );
    assert!(
        continued
            .iter()
            .all(|o| HarnessUsageLimit::from_observation(&o.kind).is_none())
    );
}

#[test]
fn interrupt_before_a_normal_quota_end_turn_prevents_a_wait() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session =
        AcpSession::open_with_model(&test_launch(tmp.path()), initial_binding(), false, None)
            .unwrap();
    session
        .submit(&submission("stop", "QUOTA_ON_CANCEL"))
        .unwrap();
    assert!(session.interrupt_active(1, Some("stop")).unwrap());
    let events = drain_turn(&mut session);
    assert!(
        events
            .iter()
            .all(|o| HarnessUsageLimit::from_observation(&o.kind).is_none())
    );
    assert!(events.iter().any(|o| {
        matches!(
            &o.kind,
            HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal {
                    disposition: HarnessTerminalDisposition::Interrupted,
                    output: None,
                    ..
                }
            }
        )
    }));
}

#[test]
fn quoted_and_cancelled_quota_messages_do_not_start_waits() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session =
        AcpSession::open_with_model(&test_launch(tmp.path()), initial_binding(), false, None)
            .unwrap();
    for (prompt, expected) in [
        ("QUOTE_QUOTA", HarnessTerminalDisposition::Completed),
        ("TOOL_QUOTE_QUOTA", HarnessTerminalDisposition::Completed),
        ("CANCEL_QUOTA", HarnessTerminalDisposition::Interrupted),
    ] {
        let (_, events) = observe_turn(&mut session, &submission(prompt, prompt));
        if prompt == "TOOL_QUOTE_QUOTA" {
            assert!(events.iter().any(|o| matches!(&o.kind,
                HarnessObservationKind::Result { text } if text.starts_with("The provider said: ⚠ Individual quota reached.")
                    && text.ends_with("This was a previous warning.")
            )));
        }
        assert!(
            events
                .iter()
                .all(|o| HarnessUsageLimit::from_observation(&o.kind).is_none())
        );
        assert!(events.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { disposition, .. }
                } if *disposition == expected
            )
        }));
    }
}

/// One completed turn: the receipt's native request and every native correlation its
/// observations carried, including the turn's result and terminal frame.
fn completed_turn(
    session: &mut AcpSession,
    submission: &HarnessSubmission,
) -> (String, Vec<String>) {
    let (request, observations) = observe_turn(session, submission);
    let terminal_frame = observations.iter().find_map(|o| match &o.kind {
        HarnessObservationKind::Execution {
            event:
                HarnessExecutionEvent::SubmissionTerminal {
                    native_frame_id, ..
                },
        } => native_frame_id.clone(),
        _ => None,
    });
    assert_eq!(terminal_frame.as_deref(), Some(request.as_str()));
    assert!(
        observations
            .iter()
            .any(|o| matches!(&o.kind, HarnessObservationKind::Result { .. })
                && o.native_correlations.contains(&request))
    );
    let correlations = observations
        .into_iter()
        .flat_map(|o| o.native_correlations)
        .collect();
    (request, correlations)
}

#[test]
fn a_resumed_session_never_reuses_an_earlier_generations_native_correlation() {
    // JSON-RPC ids restart with every native process, so the first prompt after a resume has
    // the same id as an earlier generation's. Canonical storage refuses a second generation's
    // result for one native correlation, which would leave that turn unrecorded forever.
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut first =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    let (_, earlier) = completed_turn(&mut first, &submission("sub-1", "hello"));
    let mut resume_binding = first.binding().clone();
    let reaped = first.reap_flag();
    first.send_close();
    drop(first);
    wait_reaped(&reaped);
    resume_binding.generation = 2;
    let mut resumed =
        AcpSession::open_with_model(&launch, resume_binding, true, None).expect("resume");
    let next = HarnessSubmission {
        generation: 2,
        ..submission("sub-2", "again")
    };
    let (request, later) = completed_turn(&mut resumed, &next);
    assert!(
        later
            .iter()
            .all(|correlation| !earlier.contains(correlation)),
        "generation 2 reused {request} from {earlier:?}"
    );
}

fn plugin_instance(launch: &Launch) -> HarnessInstance {
    let ns = launch.gemini_dir.to_string_lossy().into_owned();
    HarnessInstance {
        instance_id: "antigravity".into(),
        plugin_id: "bcode.antigravity-harness".into(),
        executable: launch.executable.to_string_lossy().into_owned(),
        config_namespace: ns.clone(),
        auth: HarnessAuthBinding {
            provider_id: "bcode.antigravity".into(),
            profile: "native".into(),
            credential_namespace: ns,
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn service_context() -> ProductInvocationContext {
    bcode_plugin_sdk::ProductInvocationContext::default()
}

fn invoke_harness(
    harness: &AntigravityHarness,
    instance: &HarnessInstance,
    request_id: &str,
    kind: HarnessRequestKind,
) -> HarnessServiceResponseKind {
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request_id.into(),
        instance: instance.clone(),
        kind,
    };
    harness
        .serve(&request, &service_context())
        .expect("served")
        .kind
}

fn invoke_tool_queue(
    harness: &AntigravityHarness,
    request: &ManagedToolQueueRequest,
) -> ManagedToolQueueResponse {
    harness.tool_queue(request.clone())
}

fn observe_until<F>(
    harness: &AntigravityHarness,
    instance: &HarnessInstance,
    binding: &HarnessSessionBinding,
    after: &mut Option<String>,
    mut pred: F,
) -> Vec<HarnessObservation>
where
    F: FnMut(&[HarnessObservation]) -> bool,
{
    let mut all = Vec::new();
    let mut seq = 0_u64;
    loop {
        seq += 1;
        let kind = invoke_harness(
            harness,
            instance,
            &format!("obs-{seq}"),
            HarnessRequestKind::Observe {
                request: HarnessObserveRequest {
                    target: HarnessSessionTarget::Confirmed {
                        session: binding.clone(),
                    },
                    after: after.clone(),
                    limit: 16,
                    wait_millis: 50,
                    native_verdicts: Vec::new(),
                    retention: None,
                },
            },
        );
        let HarnessServiceResponseKind::Observations { response: page } = kind else {
            panic!("expected Observations, got {kind:?}");
        };
        if let Some(next) = page.next_after {
            *after = Some(next);
        }
        all.extend(page.observations);
        // Nothing follows the disconnect.
        if pred(&all) || all.iter().any(is_disconnect_status) {
            return all;
        }
    }
}

fn ocr_advertisement() -> ManagedToolAdvertisement {
    ManagedToolAdvertisement {
        canonical_name: "ocr.extract".into(),
        wire_name: "ocr_extract".into(),
        description: "Extract text from an image".into(),
        input_schema: json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string" }
            }
        }),
    }
}

#[test]
fn managed_tool_bridge_end_to_end_handshake_bound_call_revoke_and_resume() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let instance = plugin_instance(&launch);
    let harness = test_harness();

    let opened = invoke_harness(
        &harness,
        &instance,
        "open-1",
        HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: "open-1".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 1,
                working_directory: launch.working_directory.to_string_lossy().into_owned(),
                resume: None,
                parent_assistance: None,
                bridged_tools: vec![ocr_advertisement()],
            },
        },
    );
    let HarnessServiceResponseKind::Opened { response: binding } = opened else {
        panic!("expected Opened, got {opened:?}");
    };

    // During `session/new` (before any Bind), `acp_server.py` verified 401 auth rejection,
    // completed `server/discover`, `initialize`, `notifications/initialized`, and `tools/list`.
    let handshake: Value = serde_json::from_str(
        &std::fs::read_to_string(launch.gemini_dir.join("mcp_handshake.json"))
            .expect("mcp_handshake.json written during session/new"),
    )
    .expect("handshake json");
    assert_eq!(handshake["mcpServersCount"], 1);
    assert_eq!(handshake["unauthStatus"], 401);
    assert_eq!(handshake["wrongTokenStatus"], 401);
    assert_eq!(handshake["discoverStatus"], 200);
    assert_eq!(handshake["initStatus"], 200);
    assert_eq!(handshake["initProtocolVersion"], "2025-11-25");
    assert_eq!(handshake["initializedStatus"], 202);
    assert_eq!(handshake["toolsListStatus"], 200);
    assert_eq!(handshake["tools"][0]["name"], "ocr_extract");

    let mut after = None;
    let is_terminal = |all: &[HarnessObservation]| {
        all.iter().any(|o| {
            matches!(
                &o.kind,
                HarnessObservationKind::Execution {
                    event: HarnessExecutionEvent::SubmissionTerminal { .. }
                }
            )
        })
    };

    // 1. Unbound `tools/call` fails closed immediately.
    let _ = invoke_harness(
        &harness,
        &instance,
        "sub-unbound",
        HarnessRequestKind::Submit {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            submission: HarnessSubmission {
                submission_id: "sub-unbound".into(),
                attempt_id: "att-unbound".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 1,
                text: r#"TRIGGER_MCP_CALL:ocr_extract:{"path":"receipt.png"}"#.into(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    );
    let obs = observe_until(&harness, &instance, &binding, &mut after, is_terminal);
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == "MCP_ERROR:Host tool queue unavailable"
    )));

    // 2. Bind queue scope and complete bound `tools/list` via host Catalog.
    let scope = ManagedToolQueueScope {
        session_id: "bcode-sess-bridge".into(),
        generation: 1,
        bridge_id: "bridge-turn-1".into(),
    };
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }
        ),
        ManagedToolQueueResponse::Bound
    );
    let _ = invoke_harness(
        &harness,
        &instance,
        "sub-list",
        HarnessRequestKind::Submit {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            submission: HarnessSubmission {
                submission_id: "sub-list".into(),
                attempt_id: "att-list".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 1,
                text: "TRIGGER_MCP_LIST".into(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    );
    let catalog_req = loop {
        let ManagedToolQueueResponse::Requests { requests } = invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0,
            },
        ) else {
            panic!("expected Requests");
        };
        if let Some(req) = requests.into_iter().next() {
            break req;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(matches!(
        catalog_req.operation,
        ManagedToolOperation::Catalog { .. }
    ));
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: catalog_req.request_id,
                    outcome: ManagedToolOutcome::Catalog {
                        tools: vec![
                            json!({
                                "name": "ocr.extract",
                                "description": "Extract text",
                                "input_schema": {"type": "object", "properties": {}}
                            }),
                            json!({
                                "name": "docs.search",
                                "description": "Search docs",
                                "input_schema": {"type": "object", "properties": {}}
                            }),
                        ],
                        next: None,
                    },
                },
            },
        ),
        ManagedToolQueueResponse::Completed
    );
    let obs = observe_until(&harness, &instance, &binding, &mut after, is_terminal);
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == "MCP_LIST:ocr_extract,docs_search"
    )));

    // 3. Bound `tools/call` executes Prepare -> Prepared -> Invoke -> Recorded with canonical dot-name.
    let _ = invoke_harness(
        &harness,
        &instance,
        "sub-call",
        HarnessRequestKind::Submit {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            submission: HarnessSubmission {
                submission_id: "sub-call".into(),
                attempt_id: "att-call".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 1,
                text: r#"TRIGGER_MCP_CALL:ocr_extract:{"path":"receipt.png"}"#.into(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    );
    let prepare_req = loop {
        let ManagedToolQueueResponse::Requests { requests } = invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0,
            },
        ) else {
            panic!("expected Requests");
        };
        if let Some(req) = requests.into_iter().next() {
            break req;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let ManagedToolOperation::Prepare {
        invocation_id,
        tool_name,
        arguments,
    } = prepare_req.operation
    else {
        panic!("expected Prepare");
    };
    assert_eq!(tool_name, "ocr.extract");
    assert_eq!(arguments, json!({ "path": "receipt.png" }));

    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare_req.request_id,
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id: invocation_id.clone(),
                        preparation_sha256: "b".repeat(64),
                    },
                },
            },
        ),
        ManagedToolQueueResponse::Completed
    );
    let ManagedToolQueueResponse::Requests { mut requests } = invoke_tool_queue(
        &harness,
        &ManagedToolQueueRequest::Drain {
            scope: scope.clone(),
            wait_millis: 0,
        },
    ) else {
        panic!("expected Invoke");
    };
    assert_eq!(requests.len(), 1);
    let invoke_req = requests.remove(0);
    assert_eq!(
        invoke_req.operation,
        ManagedToolOperation::Invoke {
            invocation_id,
            preparation_sha256: "b".repeat(64),
        }
    );
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke_req.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: json!({
                            "model_output": "TOTAL $12.34",
                            "is_error": false,
                        }),
                    },
                },
            },
        ),
        ManagedToolQueueResponse::Completed
    );
    let obs = observe_until(&harness, &instance, &binding, &mut after, is_terminal);
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == "MCP_OK:False:TOTAL $12.34"
    )));

    // 4. Revoke unblocks an in-flight bound `tools/call` immediately.
    let _ = invoke_harness(
        &harness,
        &instance,
        "sub-revoke",
        HarnessRequestKind::Submit {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            submission: HarnessSubmission {
                submission_id: "sub-revoke".into(),
                attempt_id: "att-revoke".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 1,
                text: r#"TRIGGER_MCP_CALL:ocr_extract:{"path":"pending.png"}"#.into(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    );
    loop {
        let ManagedToolQueueResponse::Requests { requests } = invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0,
            },
        ) else {
            panic!("expected Requests");
        };
        if !requests.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        invoke_tool_queue(&harness, &ManagedToolQueueRequest::Revoke { scope }),
        ManagedToolQueueResponse::Revoked
    );
    let obs = observe_until(&harness, &instance, &binding, &mut after, is_terminal);
    assert!(obs.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if *text == format!("MCP_ERROR:{}", bcode_harness_models::managed_tools_ended(false))
    )));

    // 5. Close generation 1 and resume generation 2 with bridged tools.
    let _ = invoke_harness(
        &harness,
        &instance,
        "close-1",
        HarnessRequestKind::Close {
            request: HarnessControlRequest {
                mutation_id: "close-1".into(),
                target: HarnessSessionTarget::Confirmed {
                    session: binding.clone(),
                },
                expected_submission_id: None,
            },
        },
    );
    std::fs::remove_file(launch.gemini_dir.join("mcp_handshake.json")).expect("clear handshake");
    let mut resume_binding = binding;
    resume_binding.generation = 2;
    let resumed = invoke_harness(
        &harness,
        &instance,
        "open-2",
        HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: "open-2".into(),
                session_id: "bcode-sess-bridge".into(),
                generation: 2,
                working_directory: launch.working_directory.to_string_lossy().into_owned(),
                resume: Some(resume_binding),
                parent_assistance: None,
                bridged_tools: vec![ocr_advertisement()],
            },
        },
    );
    assert!(matches!(resumed, HarnessServiceResponseKind::Opened { .. }));
    let resume_handshake: Value = serde_json::from_str(
        &std::fs::read_to_string(launch.gemini_dir.join("mcp_handshake.json"))
            .expect("mcp_handshake.json written during session/resume"),
    )
    .expect("resume handshake json");
    assert_eq!(resume_handshake["mcpServersCount"], 1);
    assert_eq!(resume_handshake["toolsListStatus"], 200);
    assert_eq!(resume_handshake["tools"][0]["name"], "ocr_extract");
}

/// The next request the host gets from the tool queue, answered with `outcome`.
fn next_tool_request(
    harness: &AntigravityHarness,
    scope: &ManagedToolQueueScope,
    outcome: impl FnOnce(&ManagedToolOperation) -> Option<ManagedToolOutcome>,
) -> ManagedToolOperation {
    let deadline = Instant::now() + Duration::from_secs(30);
    let request = loop {
        let drain = ManagedToolQueueRequest::Drain {
            scope: scope.clone(),
            wait_millis: 0,
        };
        let ManagedToolQueueResponse::Requests { mut requests } =
            invoke_tool_queue(harness, &drain)
        else {
            panic!("expected Requests");
        };
        if let Some(request) = requests.pop() {
            assert!(requests.is_empty());
            break request;
        }
        assert!(Instant::now() < deadline, "no request arrived");
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(outcome) = outcome(&request.operation) {
        let complete = ManagedToolQueueRequest::Complete {
            scope: scope.clone(),
            response: ManagedToolResponse {
                version: MANAGED_TOOL_BRIDGE_VERSION,
                request_id: request.request_id,
                outcome,
            },
        };
        assert_eq!(
            invoke_tool_queue(harness, &complete),
            ManagedToolQueueResponse::Completed
        );
    }
    request.operation
}

#[test]
fn an_interrupted_turn_cancels_its_question() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let instance = plugin_instance(&launch);
    let harness = test_harness();
    let open = HarnessOpenRequest {
        context: None,
        open_id: "open-1".into(),
        session_id: "asking".into(),
        generation: 1,
        working_directory: launch.working_directory.to_string_lossy().into_owned(),
        resume: None,
        parent_assistance: None,
        bridged_tools: vec![ManagedToolAdvertisement {
            canonical_name: "question".into(),
            wire_name: "question".into(),
            ..ocr_advertisement()
        }],
    };
    let opened = invoke_harness(
        &harness,
        &instance,
        "open-1",
        HarnessRequestKind::Open { request: open },
    );
    let HarnessServiceResponseKind::Opened { response: session } = opened else {
        panic!("expected Opened, got {opened:?}");
    };
    let scope = ManagedToolQueueScope {
        session_id: "asking".into(),
        generation: 1,
        bridge_id: "bridge-1".into(),
    };
    let bind = ManagedToolQueueRequest::Bind {
        scope: scope.clone(),
    };
    assert_eq!(
        invoke_tool_queue(&harness, &bind),
        ManagedToolQueueResponse::Bound
    );
    let target = HarnessSessionTarget::Confirmed { session };
    let submit = HarnessRequestKind::Submit {
        target: target.clone(),
        submission: HarnessSubmission {
            session_id: "asking".into(),
            ..submission("sub-1", "TRIGGER_MCP_CALL:question:{}")
        },
    };
    invoke_harness(&harness, &instance, "sub-1", submit);
    next_tool_request(&harness, &scope, |operation| match operation {
        ManagedToolOperation::Prepare { invocation_id, .. } => Some(ManagedToolOutcome::Prepared {
            invocation_id: invocation_id.clone(),
            preparation_sha256: "b".repeat(64),
        }),
        other => panic!("expected Prepare, got {other:?}"),
    });
    let ManagedToolOperation::Invoke { invocation_id, .. } =
        next_tool_request(&harness, &scope, |_| None)
    else {
        panic!("expected Invoke");
    };
    let interrupt = HarnessRequestKind::Interrupt {
        request: HarnessControlRequest {
            mutation_id: "interrupt-1".into(),
            target,
            expected_submission_id: None,
        },
    };
    invoke_harness(&harness, &instance, "interrupt-1", interrupt);
    assert_eq!(
        next_tool_request(&harness, &scope, |_| Some(
            ManagedToolOutcome::CancelRequested
        )),
        ManagedToolOperation::Cancel { invocation_id }
    );
}

#[test]
fn empty_bridged_tools_passes_empty_mcp_servers_and_keeps_queue_service_bindable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let instance = plugin_instance(&launch);
    let harness = test_harness();

    let opened = invoke_harness(
        &harness,
        &instance,
        "open-empty",
        HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: "open-empty".into(),
                session_id: "bcode-sess-empty".into(),
                generation: 1,
                working_directory: launch.working_directory.to_string_lossy().into_owned(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        },
    );
    assert!(matches!(opened, HarnessServiceResponseKind::Opened { .. }));

    let handshake: Value = serde_json::from_str(
        &std::fs::read_to_string(launch.gemini_dir.join("mcp_handshake.json"))
            .expect("mcp_handshake.json written"),
    )
    .expect("handshake json");
    assert_eq!(handshake["mcpServersCount"], 0);

    // Host `ToolQueueHost::install` binds on `Submit` whenever the plugin declares
    // `harness-tool-queue/v1`; inert sessions stay bindable with an empty queue.
    let scope = ManagedToolQueueScope {
        session_id: "bcode-sess-empty".into(),
        generation: 1,
        bridge_id: "bridge-empty".into(),
    };
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }
        ),
        ManagedToolQueueResponse::Bound
    );
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0
            }
        ),
        ManagedToolQueueResponse::Requests {
            requests: Vec::new()
        }
    );
    assert_eq!(
        invoke_tool_queue(&harness, &ManagedToolQueueRequest::Revoke { scope }),
        ManagedToolQueueResponse::Revoked
    );
}

#[test]
fn session_close_shuts_down_mcp_bridge_listener_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let queue = Arc::new(Mutex::new(ToolQueue::with_advertisements(&[
        ocr_advertisement(),
    ])));
    let mut session = AcpSession::open_tracked(
        &launch,
        initial_binding(),
        false,
        None,
        Some(Arc::clone(&queue)),
        &mut None,
    )
    .expect("open with bridge");
    let addr = session.mcp_bridge_addr().expect("bridge listener active");
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok());

    let scope = ManagedToolQueueScope {
        session_id: "bcode-sess-1".into(),
        generation: 1,
        bridge_id: "bridge-close".into(),
    };
    assert!(queue.lock().expect("lock").bind(scope.clone()));
    session
        .submit(&submission(
            "close-inflight",
            r#"TRIGGER_MCP_CALL:ocr_extract:{"path":"pending.png"}"#,
        ))
        .expect("submit");
    loop {
        if !queue
            .lock()
            .expect("lock")
            .drain(&scope)
            .expect("bound")
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Closing the session immediately unblocks the pending HTTP handler and closes the listener.
    session.send_close();
    drop(session);
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
}

#[test]
fn bcode_instructions_precede_only_the_first_prompt_of_each_process() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut launch = test_launch(tmp.path());
    launch.instructions = Some("Use pages for diagrams.".into());
    let mut first =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    completed_turn(&mut first, &submission("sub-1", "hello"));
    completed_turn(&mut first, &submission("sub-2", "again"));
    let mut resume_binding = first.binding().clone();
    let reaped = first.reap_flag();
    first.send_close();
    drop(first);
    wait_reaped(&reaped);
    resume_binding.generation = 2;
    let mut resumed =
        AcpSession::open_with_model(&launch, resume_binding, true, None).expect("resume");
    completed_turn(
        &mut resumed,
        &HarnessSubmission {
            generation: 2,
            ..submission("sub-3", "resumed")
        },
    );
    let prompts: Vec<Vec<String>> = std::fs::read_to_string(tmp.path().join("prompts.jsonl"))
        .expect("prompt log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("prompt"))
        .collect();
    let block = "<bcode-instructions>\nUse pages for diagrams.\n</bcode-instructions>";
    assert_eq!(
        prompts,
        [
            vec![block.to_owned(), "hello".to_owned()],
            vec!["again".to_owned()],
            vec![block.to_owned(), "resumed".to_owned()],
        ]
    );
}

#[test]
fn a_late_retry_of_a_recent_message_is_not_sent_again() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session =
        AcpSession::open_with_model(&launch, initial_binding(), false, None).expect("open");
    // More than are remembered, and the newest has the smallest ID.
    let messages: Vec<_> = (0..70)
        .rev()
        .map(|number| submission(&format!("sub-{number:02}"), "hello"))
        .collect();
    let requests: Vec<_> = messages
        .iter()
        .map(|message| completed_turn(&mut session, message).0)
        .collect();
    for (message, request) in messages.iter().zip(&requests).skip(messages.len() - 64) {
        let retried = session.submit(message).expect("retry");
        assert_eq!(retried.native_request_id.as_ref(), Some(request));
    }
    let prompts = std::fs::read_to_string(tmp.path().join("prompts.jsonl")).expect("prompt log");
    assert_eq!(prompts.lines().count(), messages.len());
}

#[test]
fn a_late_retry_of_a_recent_setting_is_recognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let instance = plugin_instance(&launch);
    let harness = test_harness();
    let opened = invoke_harness(
        &harness,
        &instance,
        "open",
        HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: "open".into(),
                session_id: "session".into(),
                generation: 1,
                working_directory: launch.working_directory.to_string_lossy().into_owned(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        },
    );
    let HarnessServiceResponseKind::Opened { response: binding } = opened else {
        panic!("expected Opened, got {opened:?}");
    };
    let configure = |number: usize, mode| {
        let mutation_id = format!("mode-{number:02}");
        invoke_harness(
            &harness,
            &instance,
            &mutation_id,
            HarnessRequestKind::Configure {
                request: HarnessConfigureRequest {
                    target: HarnessSessionTarget::Confirmed {
                        session: binding.clone(),
                    },
                    mutation_id: mutation_id.clone(),
                    setting: HarnessSessionSetting::PermissionMode { mode },
                },
            },
        )
    };
    let acknowledged = |kind| matches!(kind, HarnessServiceResponseKind::Acknowledged { .. });
    for number in (0..70).rev() {
        assert!(acknowledged(configure(number, HarnessPermissionMode::Plan)));
    }
    // Known by its ID, a recent one cannot ask for something else. A forgotten one would.
    for number in 0..64 {
        assert!(!acknowledged(configure(
            number,
            HarnessPermissionMode::Default
        )));
    }
    harness.release();
}

#[test]
fn a_release_ends_the_native_process_and_refuses_what_follows() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let instance = plugin_instance(&launch);
    let harness = test_harness();
    let open = |open_id: &str| HarnessRequestKind::Open {
        request: HarnessOpenRequest {
            context: None,
            open_id: open_id.into(),
            session_id: open_id.into(),
            generation: 1,
            working_directory: launch.working_directory.to_string_lossy().into_owned(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        },
    };
    let opened = invoke_harness(&harness, &instance, "open-1", open("open-1"));
    assert!(matches!(opened, HarnessServiceResponseKind::Opened { .. }));
    let pid = std::fs::read_to_string(launch.gemini_dir.join("server.pid")).expect("server pid");
    assert!(is_running(&pid));
    harness.release();
    assert!(!is_running(&pid), "the native process outlived the release");
}

/// Whether a process, running or not yet reaped, has the id `pid`.
fn is_running(pid: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", "kill -0 \"$1\"", "sh", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("ps")
        .success()
}

#[test]
fn models_are_those_of_the_instances_own_account() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    std::fs::write(launch.gemini_dir.join("MODELS"), "own-model\tOwn Model\n").expect("models");
    let models = run_models(&launch).expect("models");
    assert!(models.contains("own-model\tOwn Model"), "{models}");
    // The temporary home directory is gone, but not the account it linked to.
    let home = std::fs::read_to_string(launch.working_directory.join("models-home")).expect("home");
    assert_ne!(Some(PathBuf::from(&home)), std::env::home_dir());
    assert!(!Path::new(&home).exists(), "{home}");
    assert!(launch.gemini_dir.join("MODELS").exists());
}

/// The time limit covers the output, which a process that `agy` started can keep open.
#[test]
fn a_program_that_keeps_the_output_open_does_not_outlast_the_time_limit() {
    for command in ["hold-pipe", "hold-pipe-and-hang"] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let clock = HeldClock::new();
        let launch = test_launch_with(tmp.path(), &clock);
        let run = std::thread::spawn({
            let launch = launch.clone();
            move || run_bounded_cli(&launch, &[command])
        });
        let held = tmp.path().join("held.pid");
        let started = Instant::now();
        while !held.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{command} did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        clock.advance(launch.timeout);
        assert_eq!(run.join().expect("run"), Err(AcpError::Disconnected));
        let pid = std::fs::read_to_string(held).expect("held pid");
        assert!(is_running(&pid), "{command}: the run waited for the output");
        std::process::Command::new("kill")
            .arg(&pid)
            .status()
            .expect("kill");
    }
}

fn open_selected(
    harness: &AntigravityHarness,
    launch: &Launch,
    session_id: &str,
    model_id: &str,
) -> HarnessModelsResponseKind {
    let request = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: session_id.into(),
        instance: plugin_instance(launch),
        kind: HarnessModelsRequestKind::OpenSelected {
            open: Box::new(HarnessOpenRequest {
                context: None,
                open_id: session_id.into(),
                session_id: session_id.into(),
                generation: 1,
                working_directory: launch.working_directory.to_string_lossy().into_owned(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            }),
            selection: HarnessModelSelection {
                model_id: model_id.into(),
            },
        },
    };
    harness
        .serve_models(&request, &service_context())
        .expect("served")
        .kind
}

#[test]
fn a_refused_model_leaves_at_most_one_native_session() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let harness = test_harness();
    let created = || {
        std::fs::read_to_string(launch.gemini_dir.join("created_sessions"))
            .expect("created sessions")
            .lines()
            .count()
    };
    // The same conversation again, or another one: every attempt gets the same clear answer.
    for session_id in ["first", "first", "second"] {
        assert!(matches!(
            open_selected(&harness, &launch, session_id, "invalid-model"),
            HarnessModelsResponseKind::Failure {
                response: HarnessFailure::Policy
            }
        ));
        assert_eq!(created(), 1);
    }
    // A model that works continues the session, which then belongs to that conversation alone.
    let opened = |session_id: &str| {
        assert!(matches!(
            open_selected(&harness, &launch, session_id, "gemini-4-neon-medium"),
            HarnessModelsResponseKind::Selected { .. }
        ));
    };
    opened("third");
    assert_eq!(created(), 1);
    opened("fourth");
    assert_eq!(created(), 2);
    // A session that the agent no longer has is replaced.
    assert!(matches!(
        open_selected(&harness, &launch, "fifth", "invalid-model"),
        HarnessModelsResponseKind::Failure { .. }
    ));
    assert_eq!(created(), 3);
    std::fs::write(launch.gemini_dir.join("FORGET_SESSIONS"), "").expect("forget");
    opened("sixth");
    assert_eq!(created(), 4);
}

/// An installation that says where it is signed in, as `agy` does since it has two places for that.
struct Stores {
    launch: Launch,
    harness: AntigravityHarness,
    opened: std::cell::Cell<u64>,
}

impl Stores {
    fn new(directory: &Path) -> Self {
        let launch = test_launch(directory);
        std::fs::write(launch.gemini_dir.join("STORES"), "").expect("stores");
        std::fs::create_dir(launch.gemini_dir.join("antigravity-cli")).expect("directory");
        Self {
            launch,
            harness: test_harness(),
            opened: std::cell::Cell::new(0),
        }
    }

    fn keyring(&self) -> PathBuf {
        self.launch.gemini_dir.join("KEYRING")
    }

    fn file(&self) -> PathBuf {
        let name = "antigravity-cli/antigravity-oauth-token-unified";
        self.launch.gemini_dir.join(name)
    }

    fn readiness(&self) -> AuthReadiness {
        let kind = HarnessRequestKind::AuthStatus { verify: false };
        let instance = plugin_instance(&self.launch);
        match invoke_harness(&self.harness, &instance, "status", kind) {
            HarnessServiceResponseKind::AuthStatus { response, .. } => response.readiness,
            other => panic!("expected AuthStatus, got {other:?}"),
        }
    }

    /// What the last process that uses the account got to read the file.
    fn over_ssh(&self) -> String {
        std::fs::read_to_string(self.launch.gemini_dir.join("over-ssh")).expect("launched")
    }

    /// Open a session, and close it again.
    fn opens(&self) -> bool {
        self.opened.set(self.opened.get() + 1);
        let id = format!("open-{}", self.opened.get());
        let binding = HarnessSessionBinding {
            session_id: id.clone(),
            native_session_id: id.clone(),
            ..initial_binding()
        };
        let kind = HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: id.clone(),
                session_id: binding.session_id,
                generation: 1,
                working_directory: self.launch.working_directory.to_string_lossy().into_owned(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        };
        let instance = plugin_instance(&self.launch);
        let opened = invoke_harness(&self.harness, &instance, &id, kind);
        matches!(opened, HarnessServiceResponseKind::Opened { .. })
    }
}

#[test]
fn a_sign_in_in_the_file_is_used_where_the_keyring_has_none() {
    let directory = tempfile::tempdir().expect("tempdir");
    let stores = Stores::new(directory.path());
    assert_eq!(stores.readiness(), AuthReadiness::LoginRequired);
    assert_eq!(stores.over_ssh(), "");
    // Without a file nobody asks where it is.
    assert!(!stores.launch.gemini_dir.join("asked").exists());
    std::fs::write(stores.file(), "").expect("one that ended");
    assert_eq!(stores.readiness(), AuthReadiness::LoginRequired);

    // Somebody signs in, which is known at once.
    std::fs::write(stores.file(), "a token").expect("token");
    assert_eq!(stores.readiness(), AuthReadiness::Ready);
    assert_eq!(stores.over_ssh(), "bcode");
    assert!(!run_models(&stores.launch).expect("models").is_empty());
    let asked = || std::fs::read(stores.launch.gemini_dir.join("asked")).expect("asked");
    let before = asked().len();
    assert!(stores.opens());
    assert_eq!(stores.over_ssh(), "bcode");
    assert_eq!(asked().len(), before, "it is remembered");
}

#[test]
fn a_sign_in_in_the_keyring_goes_over_the_one_in_the_file() {
    let directory = tempfile::tempdir().expect("tempdir");
    let stores = Stores::new(directory.path());
    std::fs::write(stores.file(), "a token").expect("token");
    std::fs::write(stores.keyring(), "").expect("keyring");
    assert_eq!(stores.readiness(), AuthReadiness::Ready);
    assert_eq!(stores.over_ssh(), "");
    assert!(!run_models(&stores.launch).expect("models").is_empty());

    // Signed out of the keyring: what fails for that has the next one ask again.
    std::fs::remove_file(stores.keyring()).expect("signed out");
    assert!(!stores.opens());
    assert!(stores.opens());
    assert_eq!(stores.over_ssh(), "bcode");
}
