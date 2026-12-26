//! Antigravity-native subagents and turn-targeted interrupts against the fake `agy`, which
//! also serves a fake local language server like agy 1.5.15.
#![cfg(unix)]

use bcode_antigravity_harness_plugin::session::AcpSession;
use bcode_antigravity_harness_plugin::transport::{Clock, Launch};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessAttention, HarnessExecutionEvent,
    HarnessInteraction, HarnessObservation, HarnessObservationKind, HarnessPlacement,
    HarnessResponse, HarnessResponseValue, HarnessSessionBinding, HarnessSubmission,
    HarnessTerminalDisposition,
};
use serde_json::{Value, json};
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

/// A clock only the test moves. Deadlines judged by it (request timeouts, the subagent
/// bridge's discovery grace) never pass on their own, however slowly a loaded machine starts
/// the fake `agy`.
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

fn open(launch: &Launch) -> AcpSession {
    let binding = HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: "bcode-sess-1".into(),
        instance_id: "antigravity".into(),
        native_session_id: "open-1".into(),
        native_version: "unverified-acp-v1".into(),
        generation: 1,
    };
    AcpSession::open_with_model(launch, binding, false, None).expect("open")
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

/// Observe until `pred` holds, or until the transport closed and nothing more is queued (no
/// later observation can arrive then). `between` runs after every page that did not satisfy
/// `pred`.
fn drain_until<F>(
    session: &mut AcpSession,
    mut pred: F,
    mut between: impl FnMut(),
) -> Vec<HarnessObservation>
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
        between();
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn drain<F>(session: &mut AcpSession, pred: F) -> Vec<HarnessObservation>
where
    F: FnMut(&[HarnessObservation]) -> bool,
{
    drain_until(session, pred, || {})
}

fn subagent_approval(all: &[HarnessObservation]) -> Option<HarnessInteraction> {
    all.iter().find_map(|o| match &o.kind {
        HarnessObservationKind::Interaction { interaction }
            if interaction.request_id.starts_with("agy-subagent-") =>
        {
            Some(interaction.clone())
        }
        _ => None,
    })
}

fn terminal(all: &[HarnessObservation]) -> Option<HarnessTerminalDisposition> {
    all.iter().find_map(|o| match &o.kind {
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal { disposition, .. },
        } => Some(*disposition),
        _ => None,
    })
}

fn withdrawn(all: &[HarnessObservation], request: &str) -> bool {
    all.iter().any(|o| {
        matches!(
            &o.kind,
            HarnessObservationKind::InteractionWithdrawn { request_id } if request_id == request
        )
    })
}

fn has_diagnostic(all: &[HarnessObservation], wanted: &str) -> bool {
    all.iter().any(|o| {
        matches!(
            &o.kind,
            HarnessObservationKind::Diagnostic { code, .. } if code == wanted
        )
    })
}

fn subagent_answers(launch: &Launch) -> Vec<Value> {
    std::fs::read_to_string(launch.gemini_dir.join("subagent_answers.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("answer json"))
        .collect()
}

fn cancels_sent(launch: &Launch) -> usize {
    std::fs::read_to_string(launch.gemini_dir.join("cancels"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// A native subagent's approval, which agy never sends over ACP, is offered as an ordinary
/// approval carrying the native tool and input (what the agent policy decides on), and the
/// answer reaches the subagent so it and the parent turn can finish.
fn run_subagent_approval(prompt: &str, approved: bool) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session = open(&launch);
    session
        .submit(&submission("sub-agent", prompt))
        .expect("submit");
    let offered = drain(&mut session, |all| subagent_approval(all).is_some());
    let interaction = subagent_approval(&offered).expect("subagent approval offered");
    assert_eq!(interaction.tool_name.as_deref(), Some("run_command"));
    let preview: Value =
        serde_json::from_str(interaction.input_preview.as_deref().expect("preview"))
            .expect("preview is the native tool input");
    assert_eq!(preview["CommandLine"], "echo subagent-ok");
    assert!(interaction.prompt.contains("Command Runner"));
    assert!(offered.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Subagent { native_agent_id, status }
            if native_agent_id == "child-cascade-1"
                && status == "Command Runner · waiting for approval: echo subagent-ok"
    )));
    // Only descendants of this session are reported.
    assert!(!offered.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Subagent { native_agent_id, .. }
            if native_agent_id == "foreign-cascade"
    )));
    assert_eq!(session.status().attention, HarnessAttention::Approval);

    session
        .respond(&HarnessResponse {
            response_id: "resp-subagent".into(),
            request_id: interaction.request_id.clone(),
            session_id: "bcode-sess-1".into(),
            generation: 1,
            value: HarnessResponseValue::Approval {
                approved,
                reason: None,
            },
        })
        .expect("answer subagent approval");
    assert_eq!(session.status().attention, HarnessAttention::None);
    let finished = drain(&mut session, |all| terminal(all).is_some());
    assert_eq!(
        terminal(&finished),
        Some(HarnessTerminalDisposition::Completed)
    );
    let expected = if approved {
        "SUBAGENT_DONE_APPROVED"
    } else {
        "SUBAGENT_DONE_DENIED"
    };
    assert!(finished.iter().any(|o| matches!(
        &o.kind,
        HarnessObservationKind::Text { text, .. } if text == expected
    )));
    assert_eq!(
        subagent_answers(&launch),
        vec![json!({
            "cascadeId": "child-cascade-1",
            "interaction": {
                "trajectoryId": "child-trajectory-1",
                "stepIndex": 2,
                "permission": {"allow": approved},
            },
        })]
    );
}

#[test]
fn approving_a_native_subagent_request_lets_the_subagent_and_turn_finish() {
    run_subagent_approval("TRIGGER_SUBAGENT", true);
}

#[test]
fn denying_a_native_subagent_request_reaches_the_subagent() {
    run_subagent_approval("TRIGGER_SUBAGENT", false);
}

#[test]
fn a_subagent_step_that_stops_waiting_is_withdrawn_and_cancel_stops_the_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session = open(&launch);
    session
        .submit(&submission("sub-withdraw", "TRIGGER_SUBAGENT_WITHDRAW"))
        .expect("submit");
    let seen = drain(&mut session, |all| {
        subagent_approval(all).is_some_and(|interaction| withdrawn(all, &interaction.request_id))
    });
    let interaction = subagent_approval(&seen).expect("offered");
    assert!(withdrawn(&seen, &interaction.request_id));
    assert_eq!(session.status().activity, HarnessActivity::Running);
    assert_eq!(session.status().attention, HarnessAttention::None);

    assert!(
        session
            .interrupt_active(1, Some("sub-withdraw"))
            .expect("interrupt")
    );
    let finished = drain(&mut session, |all| terminal(all).is_some());
    assert_eq!(
        terminal(&finished),
        Some(HarnessTerminalDisposition::Interrupted)
    );
    assert!(subagent_answers(&launch).is_empty());
}

#[test]
fn without_the_local_api_the_session_says_subagent_approvals_are_not_visible() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let clock = HeldClock::new();
    let launch = test_launch_with(tmp.path(), &clock);
    std::fs::write(launch.gemini_dir.join("NO_LANGUAGE_SERVER"), b"1").expect("marker");
    let mut session = open(&launch);
    session
        .submit(&submission("sub-blind", "TRIGGER_SUBAGENT"))
        .expect("submit");
    // The bridge gives up on agy's port after looking for it for its discovery grace by the
    // launch's clock. Move the clock a second per page, however late the bridge starts looking.
    let seen = drain_until(
        &mut session,
        |all| has_diagnostic(all, "antigravity_subagent_approvals_unavailable"),
        || clock.advance(Duration::from_secs(1)),
    );
    assert!(has_diagnostic(
        &seen,
        "antigravity_subagent_approvals_unavailable"
    ));
    assert!(subagent_approval(&seen).is_none());
    assert!(session.interrupt_active(1, None).expect("interrupt"));
    let finished = drain(&mut session, |all| terminal(all).is_some());
    assert_eq!(
        terminal(&finished),
        Some(HarnessTerminalDisposition::Interrupted)
    );
}

#[test]
fn a_launch_known_only_by_its_title_offers_its_approvals() {
    run_subagent_approval("TRIGGER_SUBAGENT_BY_TITLE", true);
}

/// Esc Esc: the first interrupt stops the stuck turn, the queued follow-up starts at once, and
/// the second interrupt (still naming the first turn) must not cancel the follow-up.
#[test]
fn a_repeated_interrupt_for_an_ended_turn_never_cancels_the_next_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let launch = test_launch(tmp.path());
    let mut session = open(&launch);

    // Nothing runs: acknowledged without sending a cancel.
    assert!(!session.interrupt_active(1, None).expect("idle interrupt"));

    session
        .submit(&submission("stuck", "FINISH_ON_CANCEL"))
        .expect("stuck turn");
    assert!(
        session
            .interrupt_active(1, Some("stuck"))
            .expect("first Esc")
    );
    let ended = drain(&mut session, |all| terminal(all).is_some());
    assert!(terminal(&ended).is_some());

    session
        .submit(&submission("follow-up", "FINISH_ON_CANCEL"))
        .expect("queued follow-up");
    assert!(
        !session
            .interrupt_active(1, Some("stuck"))
            .expect("second Esc")
    );
    std::thread::sleep(Duration::from_millis(200));
    let (still, _) = session.observe(16).expect("observe");
    assert_eq!(terminal(&still), None, "the follow-up keeps running");
    assert_eq!(session.status().activity, HarnessActivity::Running);
    assert_eq!(cancels_sent(&launch), 1);

    // Naming the follow-up does stop it.
    assert!(
        session
            .interrupt_active(1, Some("follow-up"))
            .expect("stop follow-up")
    );
    let stopped = drain(&mut session, |all| terminal(all).is_some());
    assert!(terminal(&stopped).is_some());
    assert_eq!(cancels_sent(&launch), 2);
}
