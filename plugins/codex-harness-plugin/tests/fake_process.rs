#![cfg(unix)]
//! Behavioral offline subprocess tests. They never launch Codex or contact a provider.
use bcode_codex_harness_plugin::CodexHarness;
use bcode_codex_harness_plugin::{
    auth::CodexAuth,
    session::CodexSession,
    transport::{CodexError, Launch},
};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessAssistanceGrant, HarnessAuthBinding,
    HarnessCompleteness, HarnessDeliveryState, HarnessObservation, HarnessObservationKind,
    HarnessPlacement, HarnessReceipt, HarnessResponse, HarnessResponseValue, HarnessSessionBinding,
    HarnessSubmission, HarnessTerminalDisposition, HarnessUsageLimit,
};
use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthReadiness, ManagedAuthFailure};
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn fixture() -> (TempDir, Launch) {
    // Publish one immutable executable before any fixture process is spawned. Rewriting
    // per-test scripts concurrently with fork/exec can transiently fail with ETXTBSY
    // when a sibling child inherits a still-writable script descriptor before exec.
    // Only executable bytes are shared; protocol logs, markers and namespaces remain isolated.
    static EXECUTABLE: std::sync::OnceLock<(TempDir, std::path::PathBuf)> =
        std::sync::OnceLock::new();
    let (_, executable) = EXECUTABLE.get_or_init(|| {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("fake-codex");
        std::fs::write(&executable, include_str!("fixtures/app_server.py")).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        (directory, executable)
    });
    let temp = tempfile::tempdir().unwrap();
    let launch = Launch {
        executable: executable.clone(),
        codex_home: temp.path().join("codex-home"),
        working_directory: temp.path().to_owned(),
        ephemeral_credentials: false,
        timeout: Duration::from_secs(2),
        developer_instructions: None,
    };
    (temp, launch)
}
fn binding() -> HarnessSessionBinding {
    HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: "bcode-session".into(),
        instance_id: "instance".into(),
        native_session_id: "retained-open".into(),
        native_version: "pending".into(),
        generation: 7,
    }
}
fn submission(text: &str) -> HarnessSubmission {
    HarnessSubmission {
        submission_id: format!("submit-{text}"),
        attempt_id: format!("attempt-{text}"),
        session_id: "bcode-session".into(),
        generation: 7,
        text: text.into(),
        placement: HarnessPlacement::Steer {
            expected_native_turn_id: "turn-1".into(),
        },
    }
}
fn observations(session: &mut CodexSession, want_interaction: bool) -> Vec<HarnessObservation> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut all = Vec::new();
    while Instant::now() < deadline {
        let (page, _) = session.observe(16).unwrap();
        all.extend(page);
        if want_interaction
            && all.iter().any(|observation| {
                matches!(observation.kind, HarnessObservationKind::Interaction { .. })
            })
        {
            break;
        }
        if !want_interaction
            && all.iter().any(|observation| {
                matches!(
                    &observation.kind,
                    HarnessObservationKind::NativeTurnTerminal { .. }
                )
            })
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    all
}
fn calls(temp: &TempDir) -> Vec<serde_json::Value> {
    std::fs::read_to_string(temp.path().join("methods.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn start_resume_and_metadata_only_read_preserve_namespace() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    assert_eq!(session.binding().native_session_id, "native-thread");
    assert_eq!(session.binding().native_version, "0.0.0-pinned-fixture");
    assert_eq!(session.reconcile().unwrap().activity, HarnessActivity::Idle);
    let retained = session.binding().clone();
    drop(session);
    let resumed = CodexSession::open(&launch, retained, true).unwrap();
    assert_eq!(resumed.binding().native_session_id, "native-thread");
}

#[test]
fn bcode_instructions_reach_thread_start_and_resume() {
    let (temp, mut launch) = fixture();
    let session = CodexSession::open(&launch, binding(), false).unwrap();
    let retained = session.binding().clone();
    drop(session);
    launch.developer_instructions = Some("Use pages for diagrams.".into());
    let session = CodexSession::open(&launch, binding(), false).unwrap();
    drop(session);
    drop(CodexSession::open(&launch, retained, true).unwrap());
    let opens: Vec<_> = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "thread/start" || call["method"] == "thread/resume")
        .map(|call| {
            (
                call["method"].clone(),
                call["developerInstructions"].clone(),
            )
        })
        .collect();
    assert_eq!(
        opens,
        [
            ("thread/start".into(), serde_json::Value::Null),
            ("thread/start".into(), "Use pages for diagrams.".into()),
            ("thread/resume".into(), "Use pages for diagrams.".into()),
        ]
    );
    launch.developer_instructions = Some("   ".into());
    assert!(matches!(
        CodexSession::open(&launch, binding(), false),
        Err(CodexError::Configuration)
    ));
}

#[test]
fn resume_across_native_cli_upgrade_keeps_recorded_binding_version() {
    let (temp, launch) = fixture();
    let session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut retained = session.binding().clone();
    drop(session);
    // The thread was bound by an older CLI; the installed fixture now reports another version.
    retained.native_version = "0.163.0".into();
    let mut resumed = CodexSession::open(&launch, retained.clone(), true).unwrap();
    // The opened binding is exactly the host's resume binding: no conflicting confirmation.
    assert_eq!(resumed.binding(), &retained);
    assert_eq!(resumed.binding().native_version, "0.163.0");
    let mut input = submission("upgraded-next");
    input.placement = HarnessPlacement::NextTurn;
    assert_eq!(
        resumed.submit(&input).unwrap().state,
        HarnessDeliveryState::NativeAccepted
    );
    let resumes: Vec<_> = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "thread/resume")
        .collect();
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0]["threadId"], "native-thread");
}

#[test]
fn resume_rejects_malformed_recorded_version_before_thread_resume() {
    let (temp, launch) = fixture();
    let session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut retained = session.binding().clone();
    drop(session);
    retained.native_version = "not a version!".into();
    assert!(matches!(
        CodexSession::open(&launch, retained, true),
        Err(CodexError::Stale | CodexError::Unsupported)
    ));
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "thread/resume")
    );
}

#[test]
fn namespace_mismatch_fails_before_thread_mutation() {
    let (temp, launch) = fixture();
    std::fs::write(temp.path().join("wrong-home"), "").unwrap();
    assert!(matches!(
        CodexSession::open(&launch, binding(), false),
        Err(CodexError::Configuration)
    ));
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "thread/start")
    );
}

#[test]
fn steering_names_expected_turn_and_deduplicates_exact_attempt() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut input = submission("steer");
    input.placement = HarnessPlacement::Steer {
        expected_native_turn_id: "turn-1".into(),
    };
    let first = session.submit(&input).unwrap();
    assert_eq!(session.submit(&input).unwrap(), first);
    let mut stale = submission("stale");
    stale.generation = 6;
    assert_eq!(session.submit(&stale), Err(CodexError::Stale));
    input.text = "conflicting duplicate".into();
    assert_eq!(session.submit(&input), Err(CodexError::Stale));
    let calls = calls(&temp);
    let steer = calls
        .iter()
        .filter(|call| call["method"] == "turn/steer")
        .collect::<Vec<_>>();
    assert_eq!(steer.len(), 1);
    assert_eq!(steer[0]["expectedTurnId"], "turn-1");
}

#[test]
fn lost_ack_blocks_new_mutations_and_does_not_replay() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let input = submission("lost-ack");
    assert_eq!(
        session.submit(&input).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    assert_eq!(
        session.submit(&input).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    assert_eq!(
        session.submit(&submission("later")),
        Err(CodexError::Uncertain)
    );
    let (unaccepted, _) = session.observe(1).unwrap();
    assert!(!unaccepted.iter().any(|event| matches!(
        event.kind,
        HarnessObservationKind::SubmissionAccepted { .. }
    )));
    assert_eq!(
        calls(&temp)
            .iter()
            .filter(|call| call["method"] == "turn/steer")
            .count(),
        1
    );
}

#[test]
fn continuously_drains_stderr_and_normalizes_correlated_turn_completion() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    assert_eq!(
        session.submit(&submission("stderr")).unwrap().state,
        HarnessDeliveryState::NativeAccepted
    );
    let events = observations(&mut session, false);
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, HarnessObservationKind::Text { .. }))
    );
    assert!(events.iter().any(|event| matches!(&event.kind, HarnessObservationKind::NativeTurnTerminal { native_turn_id, disposition: HarnessTerminalDisposition::Completed } if native_turn_id == "turn-1")));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
    );
    assert!(
        events
            .iter()
            .filter(|event| matches!(
                event.kind,
                HarnessObservationKind::Status { .. } | HarnessObservationKind::Settlement { .. }
            ))
            .any(|event| event.native_correlations.contains(&"turn-1".to_owned()))
    );
}

#[test]
fn approvals_questions_and_assistance_are_generation_fenced_one_shot_callbacks() {
    for (text, value) in [
        (
            "approval",
            HarnessResponseValue::Approval {
                approved: false,
                reason: None,
            },
        ),
        (
            "question",
            HarnessResponseValue::Answer {
                choice_id: None,
                text: "choice".into(),
            },
        ),
        (
            "assistance",
            HarnessResponseValue::Assistance {
                text: "context".into(),
            },
        ),
    ] {
        let (_temp, launch) = fixture();
        let grant = HarnessAssistanceGrant {
            admission_id: "assistance-admission".into(),
            child_session_id: "bcode-session".into(),
            child_generation: 7,
            parent_session_id: "parent".into(),
            parent_generation: 1,
            scope: "context assistance".into(),
        };
        let mut session =
            CodexSession::open_admitted(&launch, binding(), false, None, Some(&grant)).unwrap();
        session.submit(&submission(text)).unwrap();
        let interaction = observations(&mut session, true)
            .into_iter()
            .find_map(|event| {
                if let HarnessObservationKind::Interaction { interaction } = event.kind {
                    Some(interaction)
                } else {
                    None
                }
            })
            .expect("native callback must be normalized");
        let mut response = HarnessResponse {
            response_id: "response".into(),
            request_id: interaction.request_id,
            session_id: "bcode-session".into(),
            generation: 6,
            value,
        };
        assert_eq!(session.respond(&response), Err(CodexError::Stale));
        response.generation = 7;
        session.respond(&response).unwrap();
        assert_eq!(session.respond(&response), Err(CodexError::Stale));
    }
}

fn result_fixture_events(session: &mut CodexSession, limit: usize) -> Vec<HarnessObservation> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        let (page, _) = session.observe(limit).unwrap();
        assert!(page.len() <= limit);
        let ended = page.iter().any(|event| {
            matches!(&event.kind,
            HarnessObservationKind::Text { text, .. } if text == "result-fixture-end")
        });
        events.extend(page);
        if ended {
            return events;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("fixture must reach the ordered end marker");
}

#[test]
fn completed_final_agent_item_is_complete_correlated_output_before_separate_terminal() {
    for limit in [1, 16] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission("result-final")).unwrap();
        let events = result_fixture_events(&mut session, limit);
        let results = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event.kind, HarnessObservationKind::Result { .. }))
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        let (result_index, result) = results[0];
        assert_eq!(result.completeness, HarnessCompleteness::Complete);
        assert_eq!(result.native_correlations, ["turn-1", "message-1"]);
        assert_eq!(
            result.kind,
            HarnessObservationKind::Result {
                text: "Complete answer: 界 👋".into(),
            }
        );
        // Streaming deltas are transient live text; the durable segment carries the full
        // message under the same native item identity, before the authoritative result.
        assert!(!events.iter().any(|event| matches!(&event.kind,
            HarnessObservationKind::Text { text, .. } if text == "partial streamed text")));
        assert!(
            events[..result_index]
                .iter()
                .any(|event| matches!(&event.kind,
            HarnessObservationKind::Text { text, segment_id: Some(segment) }
                if text == "Complete answer: 界 👋" && segment == "message-1"))
        );
        let live = session.take_live();
        assert!(live.iter().any(|update| update.segment_id == "message-1"
            && update.offset == 0
            && update.text == "partial streamed text"));
        let terminal_index = events.iter().position(|event| matches!(&event.kind,
            HarnessObservationKind::NativeTurnTerminal { native_turn_id, disposition: HarnessTerminalDisposition::Completed } if native_turn_id == "turn-1")).unwrap();
        assert!(result_index < terminal_index);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
        );
        assert!(events[..result_index].iter().any(|event| matches!(&event.kind,
            HarnessObservationKind::SubmissionAccepted { native_turn_id, .. } if native_turn_id == "turn-1")));
    }
}

#[test]
fn delta_started_partial_unphased_and_stale_items_never_become_authoritative_results() {
    for text in [
        "result-delta-only",
        "result-started",
        "result-commentary",
        "result-partial",
        "result-unphased",
        "result-unknown-phase",
        "result-wrong-turn",
        "result-missing-turn",
        "result-foreign-thread",
        "result-late",
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = result_fixture_events(&mut session, 1);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Result { .. })),
            "{text}"
        );
        // Terminal disposition without a final item is lifecycle evidence, not output.
        assert!(
            events.iter().any(|event| matches!(
                event.kind,
                HarnessObservationKind::NativeTurnTerminal { .. }
            )),
            "{text}"
        );
    }
}

#[test]
fn observed_but_unaccepted_turn_cannot_supply_an_assignment_result() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session
        .submit(&submission("result-unaccepted-turn"))
        .unwrap();
    let events = result_fixture_events(&mut session, 1);
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        HarnessObservationKind::Result { .. } | HarnessObservationKind::Settlement { .. }
    )));
}

#[test]
fn final_item_does_not_independently_prove_successful_terminal_lifecycle() {
    for text in ["result-held", "result-interrupted", "result-failed"] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = result_fixture_events(&mut session, 16);
        assert!(
            events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Result { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
        );
        if text == "result-held" {
            assert_eq!(session.status().activity, HarnessActivity::Running);
        }
    }
}

#[test]
fn oversized_or_malformed_final_item_fences_instead_of_truncating_output() {
    for (text, expected) in [
        ("result-oversized", CodexError::Bounds),
        ("result-malformed", CodexError::Protocol),
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let error = loop {
            match session.observe(1) {
                Ok((page, _)) => assert!(
                    !page
                        .iter()
                        .any(|event| matches!(event.kind, HarnessObservationKind::Result { .. }))
                ),
                Err(error) => break error,
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(error, expected);
        assert_eq!(session.observe(1).unwrap().1, HarnessCompleteness::Gap);
    }
}

#[test]
fn native_terminal_dispositions_are_complete_exact_and_never_assert_background_quiescence() {
    for (text, expected) in [
        ("terminal-completed", HarnessTerminalDisposition::Completed),
        ("terminal-failed", HarnessTerminalDisposition::Failed),
        (
            "terminal-interrupted",
            HarnessTerminalDisposition::Interrupted,
        ),
        ("terminal-background", HarnessTerminalDisposition::Completed),
        ("terminal-duplicate", HarnessTerminalDisposition::Completed),
    ] {
        for limit in [1, 16] {
            let (_temp, launch) = fixture();
            let mut session = CodexSession::open(&launch, binding(), false).unwrap();
            session.submit(&submission(text)).unwrap();
            let events = result_fixture_events(&mut session, limit);
            let terminals = events
                .iter()
                .filter(|event| {
                    matches!(
                        event.kind,
                        HarnessObservationKind::NativeTurnTerminal { .. }
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(terminals.len(), 1, "{text}");
            assert_eq!(terminals[0].completeness, HarnessCompleteness::Complete);
            assert_eq!(terminals[0].native_correlations, ["turn-1"]);
            assert_ne!(session.status().activity, HarnessActivity::Settled);
            assert_eq!(
                terminals[0].kind,
                HarnessObservationKind::NativeTurnTerminal {
                    native_turn_id: "turn-1".into(),
                    disposition: expected,
                }
            );
            assert!(!events.iter().any(|event| matches!(
                event.kind,
                HarnessObservationKind::Settlement { .. } | HarnessObservationKind::Result { .. }
            )));
            assert!(
                !serde_json::to_string(&events)
                    .unwrap()
                    .contains("sensitive native error")
            );
        }
    }
}

#[test]
fn foreign_and_stale_terminal_events_cannot_terminalize_the_accepted_turn() {
    for text in ["terminal-wrong-turn", "terminal-foreign"] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = result_fixture_events(&mut session, 1);
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            HarnessObservationKind::NativeTurnTerminal { .. }
                | HarnessObservationKind::Settlement { .. }
        )));
    }
}

#[test]
fn invalid_terminal_or_process_loss_never_supplies_terminal_or_settlement_proof() {
    for text in [
        "terminal-invalid",
        "terminal-contradictory",
        "terminal-lost",
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match session.observe(1) {
                Ok((events, completeness)) => {
                    assert!(!events.iter().any(|event| matches!(
                        event.kind,
                        HarnessObservationKind::NativeTurnTerminal { .. }
                            | HarnessObservationKind::Settlement { .. }
                    )));
                    if completeness == HarnessCompleteness::Gap {
                        break;
                    }
                }
                Err(error) => {
                    assert_eq!(error, CodexError::Protocol);
                    break;
                }
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn native_question_batch_is_answered_once_after_each_exact_question() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session.submit(&submission("multi-question")).unwrap();
    let first = observations(&mut session, true)
        .into_iter()
        .find_map(|event| match event.kind {
            HarnessObservationKind::Interaction { interaction } => Some(interaction),
            _ => None,
        })
        .unwrap();
    assert_eq!(first.prompt, "Choose one");
    assert_eq!(first.choices[0].label, "First");
    let first_response = HarnessResponse {
        response_id: "answer-first".into(),
        request_id: first.request_id,
        session_id: "bcode-session".into(),
        generation: 7,
        value: HarnessResponseValue::Answer {
            choice_id: Some("option-0".into()),
            text: String::new(),
        },
    };
    session.respond(&first_response).unwrap();
    assert_eq!(session.respond(&first_response), Err(CodexError::Stale));
    assert!(!calls(&temp).iter().any(|call| call["callback"] == 91));
    let second = observations(&mut session, true)
        .into_iter()
        .find_map(|event| match event.kind {
            HarnessObservationKind::Interaction { interaction } => Some(interaction),
            _ => None,
        })
        .unwrap();
    assert_eq!(second.prompt, "Explain why");
    assert!(second.choices.is_empty());
    assert_ne!(second.request_id, first_response.request_id);
    let mut second_response = HarnessResponse {
        response_id: "answer-second".into(),
        request_id: second.request_id,
        session_id: "bcode-session".into(),
        generation: 6,
        value: HarnessResponseValue::Answer {
            choice_id: None,
            text: "Because".into(),
        },
    };
    assert_eq!(session.respond(&second_response), Err(CodexError::Stale));
    second_response.generation = 7;
    session.respond(&second_response).unwrap();
    assert_eq!(session.respond(&second_response), Err(CodexError::Stale));
    observations(&mut session, false);
    let replies = calls(&temp)
        .into_iter()
        .filter(|call| call["callback"] == 91)
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["result"],
        serde_json::json!({"answers": {
            "q1": {"answers": ["First"]}, "q2": {"answers": ["Because"]}
        }})
    );
}

#[test]
fn cancelling_question_batch_discards_partial_answers() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session.submit(&submission("multi-question")).unwrap();
    for (index, value) in [
        HarnessResponseValue::Answer {
            choice_id: None,
            text: "partial".into(),
        },
        HarnessResponseValue::Cancel,
    ]
    .into_iter()
    .enumerate()
    {
        let interaction = observations(&mut session, true)
            .into_iter()
            .find_map(|event| match event.kind {
                HarnessObservationKind::Interaction { interaction } => Some(interaction),
                _ => None,
            })
            .unwrap();
        session
            .respond(&HarnessResponse {
                response_id: format!("response-{index}"),
                request_id: interaction.request_id,
                session_id: "bcode-session".into(),
                generation: 7,
                value,
            })
            .unwrap();
    }
    observations(&mut session, false);
    let replies = calls(&temp)
        .into_iter()
        .filter(|call| call["callback"] == 91)
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"], serde_json::json!({"answers": {}}));
}

#[test]
fn native_resolution_revokes_only_the_matching_owned_callback() {
    for (text, revoked) in [
        ("resolved-question", true),
        ("foreign-resolved-question", false),
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let mut interaction = None;
        // The fixture sends resolution before this text marker, so draining through
        // the marker proves the notification was consumed without a timing guess.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut marker = false;
        while !marker && Instant::now() < deadline {
            for event in session.observe(16).unwrap().0 {
                match event.kind {
                    HarnessObservationKind::Interaction { interaction: value } => {
                        interaction = Some(value)
                    }
                    HarnessObservationKind::Text { .. } => marker = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(marker);
        let response = HarnessResponse {
            response_id: "resolved-answer".into(),
            request_id: interaction.unwrap().request_id,
            session_id: "bcode-session".into(),
            generation: 7,
            value: HarnessResponseValue::Cancel,
        };
        assert_eq!(
            session.respond(&response),
            if revoked {
                Err(CodexError::Stale)
            } else {
                Ok(())
            }
        );
    }
}

#[test]
fn interrupt_requires_exact_retained_turn_and_observed_terminal_evidence() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    assert_eq!(session.interrupt_active(7), Err(CodexError::Busy));
    assert_eq!(session.interrupt(7, "turn-1"), Err(CodexError::Stale));
    session.submit(&submission("approval")).unwrap();
    let interaction = observations(&mut session, true)
        .into_iter()
        .find_map(|event| match event.kind {
            HarnessObservationKind::Interaction { interaction } => Some(interaction),
            _ => None,
        })
        .unwrap();
    assert_eq!(session.interrupt(6, "turn-1"), Err(CodexError::Stale));
    assert_eq!(session.interrupt(7, "wrong-turn"), Err(CodexError::Stale));
    session.interrupt_active(7).unwrap();
    // RPC acknowledgment alone must not mutate the observed lifecycle status.
    assert_ne!(session.status().activity, HarnessActivity::Interrupted);
    let events = observations(&mut session, false);
    assert!(events.iter().any(|event| matches!(&event.kind,
        HarnessObservationKind::Status { status } if status.activity == HarnessActivity::Interrupted)));
    // The host keeps a request until it hears that nobody can answer it any more.
    assert!(events.iter().any(|event| matches!(&event.kind,
        HarnessObservationKind::InteractionWithdrawn { request_id }
            if *request_id == interaction.request_id)));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
    );
    assert_eq!(
        session.respond(&HarnessResponse {
            response_id: "after-interrupt".into(),
            request_id: interaction.request_id,
            session_id: "bcode-session".into(),
            generation: 7,
            value: HarnessResponseValue::Approval {
                approved: true,
                reason: None,
            },
        }),
        Err(CodexError::Stale)
    );
    assert_eq!(session.interrupt_active(7), Err(CodexError::Busy));
    let interrupts = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "turn/interrupt")
        .collect::<Vec<_>>();
    assert_eq!(interrupts.len(), 1);
    assert_eq!(interrupts[0]["turnId"], "turn-1");
}

#[test]
fn lost_interrupt_ack_remains_uncertain_without_successful_settlement() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session.submit(&submission("approval")).unwrap();
    observations(&mut session, true);
    std::fs::write(temp.path().join("lost-interrupt-ack"), "").unwrap();
    assert_eq!(session.interrupt_active(7), Err(CodexError::Uncertain));
    let (events, completeness) = session.observe(16).unwrap();
    assert_eq!(completeness, HarnessCompleteness::Gap);
    assert!(events.is_empty());
    assert_ne!(session.status().activity, HarnessActivity::Interrupted);
    assert_eq!(session.status().completeness, HarnessCompleteness::Gap);
    // Already-queued execution coverage must not mask the sticky transport gap on
    // subsequent pages, nor can polling replay cancellation or invent settlement.
    for _ in 0..3 {
        let (events, completeness) = session.observe(1).unwrap();
        assert!(events.is_empty());
        assert_eq!(completeness, HarnessCompleteness::Gap);
        assert_eq!(session.status().completeness, HarnessCompleteness::Gap);
    }
    assert_eq!(session.interrupt_active(7), Err(CodexError::Uncertain));
    assert_eq!(
        calls(&temp)
            .iter()
            .filter(|call| call["method"] == "turn/interrupt")
            .count(),
        1
    );
}

#[test]
fn malformed_or_secret_question_batches_never_expose_a_partial_question() {
    for text in ["duplicate-question", "secret-question"] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut finished = false;
        while !finished && Instant::now() < deadline {
            match session.observe(16) {
                Ok((events, _)) => {
                    assert!(!events.iter().any(|event| matches!(
                        event.kind,
                        HarnessObservationKind::Interaction { .. }
                    )));
                    finished = events.iter().any(|event| {
                        matches!(
                            &event.kind,
                            HarnessObservationKind::NativeTurnTerminal { .. }
                        )
                    });
                }
                Err(error) => {
                    assert_eq!(text, "duplicate-question");
                    assert_eq!(error, CodexError::Protocol);
                    finished = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(finished);
    }
}

#[test]
fn unregistered_dynamic_tool_is_denied_not_dispatched_and_foreign_requests_are_ignored() {
    for text in ["dynamic", "foreign"] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = observations(&mut session, false);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Interaction { .. }))
        );
    }
}

#[test]
fn acknowledgment_mapping_requires_exact_response_shape_and_retained_attempt() {
    for placement in [
        HarnessPlacement::NextTurn,
        HarnessPlacement::Steer {
            expected_native_turn_id: "turn-1".into(),
        },
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        let mut input = submission("wrong-ack-shape");
        input.placement = placement;
        assert_eq!(
            session.submit(&input).unwrap().state,
            HarnessDeliveryState::Uncertain
        );
        let (events, _) = session.observe(1).unwrap();
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            HarnessObservationKind::SubmissionAccepted { .. }
        )));
    }
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut rejected = submission("rejected-turn");
    rejected.placement = HarnessPlacement::Steer {
        expected_native_turn_id: "wrong-turn".into(),
    };
    assert_eq!(
        session.submit(&rejected).unwrap().state,
        HarnessDeliveryState::Rejected
    );
    let events = observations(&mut session, false);
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        HarnessObservationKind::SubmissionAccepted { .. }
    )));
}

#[test]
fn steering_mapping_is_drained_once_and_backpressures_unobserved_acceptance() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let input = submission("steer-mapping");
    let receipt = session.submit(&input).unwrap();
    assert_ne!(receipt.native_request_id.as_deref(), Some("turn-1"));
    assert_eq!(session.submit(&input).unwrap(), receipt);
    assert_eq!(
        session.submit(&submission("second-mapping")),
        Err(CodexError::Bounds)
    );
    let (events, _) = session.observe(1).unwrap();
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0].kind, HarnessObservationKind::SubmissionAccepted { submission_id, attempt_id, native_turn_id }
        if submission_id == &input.submission_id && attempt_id == &input.attempt_id && native_turn_id == "turn-1")
    );
    assert_eq!(events[0].session_id, input.session_id);
    assert_eq!(events[0].generation, input.generation);
    let remaining = observations(&mut session, false);
    assert!(!remaining.iter().any(|event| matches!(
        event.kind,
        HarnessObservationKind::SubmissionAccepted { .. }
    )));
}

#[test]
fn vault_key_requires_verified_ephemeral_store_before_delivery() {
    let (temp, mut launch) = fixture();
    launch.ephemeral_credentials = true;
    std::fs::write(temp.path().join("wrong-store"), "").unwrap();
    let result = CodexSession::open_with_key(&launch, binding(), false, Some("sensitive-key"));
    assert!(
        matches!(&result, Err(CodexError::Configuration)),
        "expected effective-storage policy rejection before key delivery, got {:?}",
        result.as_ref().err()
    );
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "account/login/start")
    );
}

#[test]
fn native_device_login_returns_sensitive_auth_effect_and_correlated_completion() {
    let (_temp, launch) = fixture();
    let binding = HarnessAuthBinding {
        provider_id: "codex".into(),
        profile: "native".into(),
        credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
        custody: AuthCustodyMode::NativeManaged,
    };
    let mut auth = CodexAuth::open(&launch, binding).unwrap();
    let step = auth.begin("flow", "device").unwrap();
    assert!(step.interaction.is_some());
    assert!(!step.complete);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let step = auth.poll("flow").unwrap();
        if step.complete {
            assert_eq!(step.status.readiness, AuthReadiness::Ready);
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(auth.poll("flow").unwrap().complete);
}

#[test]
fn a_refused_login_says_so_and_the_next_attempt_starts_fresh() {
    let (temp, launch) = fixture();
    let refuse = temp.path().join("refuse-login");
    std::fs::write(&refuse, "").unwrap();
    let binding = HarnessAuthBinding {
        provider_id: "codex".into(),
        profile: "native".into(),
        credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
        custody: AuthCustodyMode::NativeManaged,
    };
    let mut auth = CodexAuth::open(&launch, binding).unwrap();
    for flow in ["first", "second"] {
        let step = auth.begin(flow, "browser").unwrap();
        assert!(step.complete && step.interaction.is_none());
        assert_eq!(
            step.status.readiness,
            AuthReadiness::Blocked {
                failure: ManagedAuthFailure::Rejected
            }
        );
        assert_eq!(auth.poll(flow).unwrap(), step);
    }
    std::fs::remove_file(refuse).unwrap();
    let step = auth.begin("third", "browser").unwrap();
    assert!(!step.complete && step.interaction.is_some());
}

/// A login whose outcome is lost ends with its app-server, which is replaced.
#[test]
fn a_lost_login_ends_and_the_next_attempt_starts_fresh() {
    let lost = AuthReadiness::Blocked {
        failure: ManagedAuthFailure::Uncertain,
    };
    for failure in ["exit-on-login", "malformed-login", "silent-login"] {
        let (temp, mut launch) = fixture();
        if failure == "silent-login" {
            launch.timeout = Duration::from_secs(2);
        }
        let marker = temp.path().join(failure);
        std::fs::write(&marker, "").unwrap();
        let binding = HarnessAuthBinding {
            provider_id: "codex".into(),
            profile: "native".into(),
            credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
            custody: AuthCustodyMode::NativeManaged,
        };
        let mut auth = CodexAuth::open(&launch, binding).unwrap();
        let step = auth.begin("first", "browser").unwrap();
        assert!(step.complete && step.interaction.is_none(), "{failure}");
        assert_eq!(step.status.readiness, lost, "{failure}");
        std::fs::remove_file(marker).unwrap();
        assert_eq!(
            auth.status().unwrap().readiness,
            AuthReadiness::LoginRequired,
            "{failure}"
        );
        assert_eq!(auth.poll("first").unwrap(), step, "{failure}");

        // The app-server is lost while the user signs in.
        std::fs::write(temp.path().join("pending-login"), "").unwrap();
        let step = auth.begin("second", "browser").unwrap();
        assert!(!step.complete && step.interaction.is_some(), "{failure}");
        let pid = std::fs::read_to_string(temp.path().join("server.pid")).unwrap();
        assert!(
            std::process::Command::new("kill")
                .arg(pid.trim())
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let step = loop {
            let step = auth.poll("second").unwrap();
            if step.complete {
                break step;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(step.status.readiness, lost, "{failure}");
        let step = auth.begin("third", "browser").unwrap();
        assert!(!step.complete && step.interaction.is_some(), "{failure}");
    }
}

/// The start of the app-server and the login share one deadline, also when the app-server is
/// started again.
#[test]
fn a_sign_in_step_ends_by_its_deadline_however_long_its_calls_may_take() {
    let (temp, mut launch) = fixture();
    launch.timeout = Duration::from_secs(60);
    for marker in ["slow-start", "silent-login"] {
        std::fs::write(temp.path().join(marker), "").unwrap();
    }
    let binding = HarnessAuthBinding {
        provider_id: "codex".into(),
        profile: "native".into(),
        credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
        custody: AuthCustodyMode::NativeManaged,
    };
    let step_time = Duration::from_secs(4);
    let mut deadline = Instant::now() + step_time;
    let mut auth = CodexAuth::open_until(&launch, binding, Some(deadline)).unwrap();
    for flow in ["first", "replaced app-server"] {
        auth.end_by(deadline);
        let step = auth.begin(flow, "browser").unwrap();
        assert!(step.complete, "{flow}");
        assert_eq!(
            step.status.readiness,
            AuthReadiness::Blocked {
                failure: ManagedAuthFailure::Uncertain
            },
            "{flow}"
        );
        // The start alone takes 1.5 seconds; a deadline of the login's own would end later.
        assert!(
            deadline.elapsed() < Duration::from_secs(1),
            "{flow}: {:?} late",
            deadline.elapsed()
        );
        deadline = Instant::now() + step_time;
    }
}

#[test]
fn next_turn_is_admitted_only_after_the_previous_completion_is_observed() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut input = submission("first");
    input.placement = HarnessPlacement::NextTurn;
    let receipt = session.submit(&input).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::NativeAccepted);
    assert_eq!(session.submit(&input).unwrap(), receipt); // lost-ack retry: no resend
    assert_ne!(receipt.native_request_id.as_deref(), Some("turn-1"));
    let (accepted, _) = session.observe(1).unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].session_id, input.session_id);
    assert_eq!(accepted[0].generation, input.generation);
    assert!(
        matches!(&accepted[0].kind, HarnessObservationKind::SubmissionAccepted {
        submission_id, attempt_id, native_turn_id
    } if submission_id == &input.submission_id && attempt_id == &input.attempt_id && native_turn_id == "turn-1")
    );
    let mut second = submission("second");
    second.placement = HarnessPlacement::NextTurn;
    // The first turn's native completion has not been observed yet.
    assert_eq!(session.submit(&second), Err(CodexError::Busy));
    let remaining = observations(&mut session, false);
    assert!(!remaining.iter().any(|event| matches!(
        event.kind,
        HarnessObservationKind::SubmissionAccepted { .. }
    )));
    // Observed completion with no pending callback admits exactly one later turn.
    let receipt = session.submit(&second).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::NativeAccepted);
    let (accepted, _) = session.observe(1).unwrap();
    assert!(
        matches!(&accepted[..], [HarnessObservation { kind: HarnessObservationKind::SubmissionAccepted {
        submission_id, native_turn_id, .. }, .. }] if submission_id == &second.submission_id && native_turn_id == "turn-2")
    );
    let mut third = submission("third");
    third.placement = HarnessPlacement::NextTurn;
    assert_eq!(session.submit(&third), Err(CodexError::Busy));
    let second_turn = observations(&mut session, false);
    assert!(second_turn.iter().any(|event| matches!(&event.kind,
        HarnessObservationKind::NativeTurnTerminal { native_turn_id, .. } if native_turn_id == "turn-2")));
    let calls = calls(&temp);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["method"] == "turn/start")
            .count(),
        2
    );
    let disable = calls
        .iter()
        .position(|call| call["method"] == "remoteControl/disable")
        .unwrap();
    let verify = calls
        .iter()
        .position(|call| call["method"] == "remoteControl/status/read")
        .unwrap();
    let create = calls
        .iter()
        .position(|call| call["method"] == "thread/start")
        .unwrap();
    assert!(disable < verify && verify < create);
}

#[test]
fn a_thread_that_rejected_its_first_message_takes_the_next_one() {
    for resume in [false, true] {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        if resume {
            let retained = session.binding().clone();
            drop(session);
            session = CodexSession::open(&launch, retained, true).unwrap();
        }
        for (text, state) in [
            ("rejected-start-one", HarnessDeliveryState::Rejected),
            ("rejected-start-two", HarnessDeliveryState::Rejected),
            ("queued", HarnessDeliveryState::NativeAccepted),
        ] {
            let mut input = submission(text);
            input.placement = HarnessPlacement::NextTurn;
            let receipt = session.submit(&input);
            assert_eq!(receipt.unwrap().state, state, "resumed: {resume}, {text}");
        }
        // Each was sent once, and the last one runs now.
        let mut next = submission("next");
        next.placement = HarnessPlacement::NextTurn;
        assert_eq!(session.submit(&next), Err(CodexError::Busy));
        let started = calls(&temp);
        let started = started.iter().filter(|call| call["method"] == "turn/start");
        assert_eq!(started.count(), 3);
    }
}

#[test]
fn idle_resumed_thread_admits_one_next_turn_without_replaying_history() {
    let (temp, launch) = fixture();
    let session = CodexSession::open(&launch, binding(), false).unwrap();
    let retained = session.binding().clone();
    drop(session);
    let mut resumed = CodexSession::open(&launch, retained, true).unwrap();
    let mut input = submission("resumed-next");
    input.placement = HarnessPlacement::NextTurn;
    assert_eq!(
        resumed.submit(&input).unwrap().state,
        HarnessDeliveryState::NativeAccepted
    );
    // Still running: another NextTurn waits for observed completion.
    let mut second = submission("resumed-second");
    second.placement = HarnessPlacement::NextTurn;
    assert_eq!(resumed.submit(&second), Err(CodexError::Busy));
    let calls = calls(&temp);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["method"] == "turn/start")
            .count(),
        1
    );
    assert!(calls.iter().any(|call| call["method"] == "thread/resume"));
}

#[test]
fn fresh_first_turn_lost_ack_permanently_fences_and_is_never_replayed() {
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut input = submission("lost-ack");
    input.placement = HarnessPlacement::NextTurn;
    assert_eq!(
        session.submit(&input).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    assert_eq!(
        session.submit(&input).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    assert_eq!(
        session.submit(&submission("later-steer")),
        Err(CodexError::Uncertain)
    );
    let mut second = submission("later-next");
    second.placement = HarnessPlacement::NextTurn;
    assert_eq!(session.submit(&second), Err(CodexError::Uncertain));
    assert_eq!(
        calls(&temp)
            .iter()
            .filter(|call| call["method"] == "turn/start")
            .count(),
        1
    );
}

#[test]
fn remote_control_must_be_disabled_before_create_and_activation_fences_input() {
    let (temp, launch) = fixture();
    std::fs::write(temp.path().join("remote-refuses-disable"), "").unwrap();
    assert!(matches!(
        CodexSession::open(&launch, binding(), false),
        Err(CodexError::Unsupported)
    ));
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "thread/start")
    );
    let (temp, launch) = fixture();
    std::fs::write(temp.path().join("remote-activates"), "").unwrap();
    match CodexSession::open(&launch, binding(), false) {
        Ok(mut session) => {
            std::thread::sleep(Duration::from_millis(100));
            let mut input = submission("remote-blocked");
            input.placement = HarnessPlacement::NextTurn;
            assert_eq!(session.submit(&input), Err(CodexError::Uncertain));
        }
        Err(error) => assert_eq!(error, CodexError::Uncertain),
    }
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "turn/start")
    );
}

#[test]
fn failed_and_interrupted_turns_are_not_successful_settlement() {
    for text in ["failed", "interrupted"] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = observations(&mut session, false);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("sensitive native error")
        );
        if text == "failed" {
            assert!(events.iter().any(|event| matches!(&event.kind, HarnessObservationKind::Diagnostic { code, .. } if code == "native_turn_failed")));
        } else {
            assert_eq!(session.status().activity, HarnessActivity::Interrupted);
        }
    }
}

#[test]
fn a_turn_that_a_usage_limit_ended_says_when_the_limit_resets() {
    let known = HarnessUsageLimit::new(Some(1_790_000_000), Some("primary"));
    for (text, expected) in [
        ("usage-limit", known),
        ("usage-limit-unknown", HarnessUsageLimit::default()),
    ] {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open(&launch, binding(), false).unwrap();
        session.submit(&submission(text)).unwrap();
        let events = observations(&mut session, false);
        let position = |wanted: &dyn Fn(&HarnessObservationKind) -> bool| {
            events.iter().position(|event| wanted(&event.kind)).unwrap()
        };
        let limit = position(&|kind| HarnessUsageLimit::from_observation(kind).is_some());
        let end =
            position(&|kind| matches!(kind, HarnessObservationKind::NativeTurnTerminal { .. }));
        assert!(limit < end);
        assert_eq!(
            HarnessUsageLimit::from_observation(&events[limit].kind),
            Some(expected)
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("sensitive native error")
        );
    }
}

#[test]
fn server_callback_overflow_fails_closed_with_gap_and_never_settles() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session.submit(&submission("overflow")).unwrap();
    let (accepted, _) = session.observe(1).unwrap();
    assert!(matches!(
        accepted[0].kind,
        HarnessObservationKind::SubmissionAccepted { .. }
    ));
    // Allow continuous reader to hit its bound without observe driving the pipe.
    std::thread::sleep(Duration::from_millis(150));
    let (events, completeness) = session.observe(32).unwrap();
    assert_eq!(completeness, HarnessCompleteness::Gap);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, HarnessObservationKind::Settlement { .. }))
    );
    assert!(matches!(
        session.submit(&submission("after-gap")),
        Ok(HarnessReceipt {
            state: HarnessDeliveryState::Uncertain,
            ..
        }) | Err(CodexError::Uncertain)
    ));
}

#[test]
fn blocked_writer_timeout_fences_later_delivery_and_drop_does_not_wait() {
    // Keep the fixture's shared bound: the same timeout also governs the
    // `--version` probe and the open RPCs, which must not race interpreter
    // startup latency. The blocked fake sleeps 60s, so a drop that waited on the
    // writer would still blow far past the bound asserted below.
    let (temp, launch) = fixture();
    std::fs::write(temp.path().join("stop-reading"), "").unwrap();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let mut input = submission("blocked");
    input.text = "x".repeat(60 * 1024); // exceeds pipe capacity, within semantic input bound
    let started = Instant::now();
    assert_eq!(
        session.submit(&input).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    assert_eq!(
        session.submit(&submission("must-not-send")),
        Err(CodexError::Uncertain)
    );
    drop(session);
    assert!(started.elapsed() < launch.timeout + Duration::from_secs(3));
    assert!(
        !calls(&temp)
            .iter()
            .any(|call| call["method"] == "turn/steer")
    );
}

#[test]
fn login_cancel_distinguishes_not_found_and_does_not_replay() {
    for not_found in [false, true] {
        let (temp, launch) = fixture();
        std::fs::write(temp.path().join("pending-login"), "").unwrap();
        if not_found {
            std::fs::write(temp.path().join("cancel-not-found"), "").unwrap();
        }
        let binding = HarnessAuthBinding {
            provider_id: "codex".into(),
            profile: "native".into(),
            credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
            custody: AuthCustodyMode::NativeManaged,
        };
        let mut auth = CodexAuth::open(&launch, binding).unwrap();
        auth.begin("flow", "device").unwrap();
        let canceled = auth.cancel("flow").unwrap();
        assert_eq!(
            canceled.status.readiness,
            if not_found {
                AuthReadiness::Blocked {
                    failure: ManagedAuthFailure::Uncertain,
                }
            } else {
                AuthReadiness::LoginRequired
            }
        );
        assert_eq!(auth.cancel("flow").unwrap().status, canceled.status);
        assert_eq!(
            calls(&temp)
                .iter()
                .filter(|call| call["method"] == "account/login/cancel")
                .count(),
            1
        );
    }
}

fn execution_events(
    session: &mut CodexSession,
) -> Vec<bcode_harness_models::HarnessExecutionEvent> {
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        let (page, _) = session.observe(1).unwrap();
        assert!(page.len() <= 1);
        for observation in page {
            observation.validate().unwrap();
            assert_eq!(observation.session_id, "bcode-session");
            assert_eq!(observation.generation, 7);
            if let HarnessObservationKind::Execution { event } = observation.kind {
                events.push(event);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    events
}

#[test]
fn execution_foreground_survives_background_and_empty_inventory() {
    use bcode_harness_models::{
        HarnessExecutionEvent as E, HarnessTrackingCoverage, HarnessWorkState,
    };
    let (temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let input = submission("lifecycle-background");
    session.submit(&input).unwrap();
    let events = execution_events(&mut session);
    let terminal = events.iter().position(|event| matches!(event, E::SubmissionTerminal {
        attempt, native_turn_id: Some(turn), disposition: HarnessTerminalDisposition::Completed,
        output: Some(output), ..
    } if attempt.attempt_id == input.attempt_id && turn == "turn-1" && output == "foreground complete")).unwrap();
    let completed = events
        .iter()
        .position(|event| {
            matches!(event, E::BackgroundWork {
        native_task_id: Some(id), state: HarnessWorkState::Completed, ..
    } if id == "command-live")
        })
        .unwrap();
    assert!(terminal < completed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, E::BackgroundWork {
        native_task_id: Some(id), state: HarnessWorkState::Running, ..
    } if id == "persistent-tool"))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, E::BackgroundWork {
        native_task_id: Some(id), state: HarnessWorkState::Completed, ..
    } if id == "persistent-tool"))
    );
    assert!(events.iter().any(|event| matches!(event, E::BackgroundWork {
        native_task_id: Some(id), notification: bcode_harness_models::HarnessNotificationState::Pending, ..
    } if id == "command-live")));
    assert!(!events.iter().any(|event| matches!(
        event,
        E::Coverage {
            background: HarnessTrackingCoverage::Complete,
            ..
        }
    )));
    assert!(
        calls(&temp)
            .iter()
            .any(|call| call["method"] == "thread/backgroundTerminals/list")
    );
    // Foreground admission is not settlement: the next turn may start while retained
    // background work keeps its own unresolved evidence.
    let next = session.submit(&HarnessSubmission {
        placement: HarnessPlacement::NextTurn,
        ..submission("next-foreground")
    });
    assert!(
        matches!(
            next,
            Ok(HarnessReceipt {
                state: HarnessDeliveryState::NativeAccepted,
                ..
            })
        ),
        "{next:?}"
    );
}

#[test]
fn execution_notification_race_keeps_terminal_and_links_root_continuation() {
    use bcode_harness_models::{HarnessExecutionEvent as E, HarnessWorkState};
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let input = submission("lifecycle-race");
    session.submit(&input).unwrap();
    let events = execution_events(&mut session);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, E::SubmissionTerminal { .. }))
            .count(),
        1
    );
    let followups = events
        .iter()
        .filter_map(|event| match event {
            E::Continuation {
                continuation_id,
                origin: Some(origin),
                native_turn_id: Some(turn),
                state,
                output,
                ..
            } if turn == "automatic-turn" => {
                assert_eq!(origin.attempt_id, input.attempt_id);
                assert_ne!(continuation_id, turn);
                Some((continuation_id, *state, output))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(followups.len(), 2);
    assert_eq!(followups[0].0, followups[1].0);
    assert_eq!(followups[0].1, HarnessWorkState::Running);
    assert_eq!(followups[1].1, HarnessWorkState::Completed);
    assert_eq!(followups[1].2.as_deref(), Some("followup complete"));
    let command = events
        .iter()
        .filter_map(|event| match event {
            E::BackgroundWork {
                native_task_id: Some(id),
                state,
                ..
            } if id == "command-live" => Some(*state),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        command,
        vec![HarnessWorkState::Running, HarnessWorkState::Completed]
    );
}

#[test]
fn execution_foreign_completion_cannot_terminalize_owned_work() {
    use bcode_harness_models::{HarnessExecutionEvent as E, HarnessWorkState};
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    session.submit(&submission("lifecycle-foreign")).unwrap();
    let events = execution_events(&mut session);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, E::BackgroundWork {
        native_task_id: Some(id), state: HarnessWorkState::Completed, ..
    } if id == "command-live"))
    );
}

#[test]
fn correlated_login_completion_survives_followup_status_failure() {
    let (temp, launch) = fixture();
    std::fs::write(temp.path().join("fail-status"), "").unwrap();
    let binding = HarnessAuthBinding {
        provider_id: "codex".into(),
        profile: "native".into(),
        credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
        custody: AuthCustodyMode::NativeManaged,
    };
    let mut auth = CodexAuth::open(&launch, binding).unwrap();
    auth.begin("flow", "browser").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let step = auth.poll("flow").unwrap();
        if step.complete {
            assert_eq!(step.status.readiness, AuthReadiness::Unknown);
            assert!(auth.poll("flow").unwrap().complete);
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn bridged_ads() -> Vec<bcode_harness_models::ManagedToolAdvertisement> {
    vec![
        bcode_harness_models::ManagedToolAdvertisement {
            canonical_name: "ocr.extract".into(),
            wire_name: "ocr_extract".into(),
            description: "Extract text from an image".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        },
        bcode_harness_models::ManagedToolAdvertisement {
            canonical_name: "harness.delegate".into(),
            wire_name: "harness_delegate".into(),
            description: "Delegate a bounded task".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        },
    ]
}

fn queue_scope(
    session_id: &str,
    generation: u64,
    bridge_id: &str,
) -> bcode_harness_models::ManagedToolQueueScope {
    bcode_harness_models::ManagedToolQueueScope {
        session_id: session_id.into(),
        generation,
        bridge_id: bridge_id.into(),
    }
}

fn invocation() -> bcode_plugin_sdk::NativeServiceContext {
    bcode_plugin_sdk::NativeServiceContext {
        plugin_id: "bcode.codex-harness".into(),
        request: bcode_plugin_sdk::ServiceRequest {
            interface_id: String::new(),
            operation: String::new(),
            payload: Vec::new(),
        },
        config: bcode_plugin_sdk::PluginConfigContext::default(),
        events: bcode_plugin_sdk::ServiceEventEmitter::default(),
        cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        bridge: bcode_plugin_sdk::ServiceBridge::default(),
        host: bcode_plugin_sdk::InvocationHostPort::default(),
        transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
    }
}

fn invoke_harness(
    harness: &CodexHarness,
    request: &bcode_harness_models::HarnessRequest,
) -> bcode_harness_models::HarnessServiceResponse {
    harness
        .serve(request, &invocation(), Err(CodexError::Configuration))
        .unwrap()
}

fn invoke_tool_queue(
    harness: &CodexHarness,
    request: &bcode_harness_models::ManagedToolQueueRequest,
) -> bcode_harness_models::ManagedToolQueueResponse {
    harness
        .tool_queue(request.clone(), &invocation().cancellation)
        .unwrap()
}

#[test]
fn thread_start_advertises_bridged_tools_with_parent_assistance_and_ephemeral_stays_empty() {
    let (temp, launch) = fixture();
    let grant = HarnessAssistanceGrant {
        admission_id: "assistance-admission".into(),
        child_session_id: "bcode-session".into(),
        child_generation: 7,
        parent_session_id: "parent".into(),
        parent_generation: 1,
        scope: "context assistance".into(),
    };
    let mut ads = bridged_ads();
    ads.push(bcode_harness_models::ManagedToolAdvertisement {
        canonical_name: "bcode_parent_assistance".into(),
        wire_name: "bcode_parent_assistance".into(),
        description: "Must be skipped as reserved".into(),
        input_schema: serde_json::json!({"type": "object"}),
    });
    let session =
        CodexSession::open_with_tools(&launch, binding(), false, None, Some(&grant), None, &ads)
            .unwrap();
    drop(session);

    let starts: Vec<_> = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "thread/start")
        .collect();
    assert_eq!(starts.len(), 1);
    let dynamic_tools = starts[0]["dynamicTools"].as_array().unwrap();
    let names: Vec<&str> = dynamic_tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec!["bcode_parent_assistance", "ocr_extract", "harness_delegate"]
    );
    assert_eq!(dynamic_tools[1]["type"], "function");
    assert_eq!(
        dynamic_tools[1]["inputSchema"]["required"],
        serde_json::json!(["path"])
    );

    // Ephemeral ChatGPT subscription threads always pass dynamicTools: [].
    let (eph_temp, eph_launch) = fixture();
    std::fs::write(eph_temp.path().join("chatgpt-account"), "").unwrap();
    let eph = CodexSession::open_ephemeral(&eph_launch, binding()).unwrap();
    drop(eph);
    let eph_starts: Vec<_> = calls(&eph_temp)
        .into_iter()
        .filter(|call| call["method"] == "thread/start")
        .collect();
    assert_eq!(eph_starts.len(), 1);
    assert_eq!(eph_starts[0]["dynamicTools"], serde_json::json!([]));
}

#[test]
fn bridged_tool_call_end_to_end_via_the_tool_queue() {
    use bcode_harness_models::{
        HarnessInstance, HarnessObserveRequest, HarnessOpenRequest, HarnessRequest,
        HarnessRequestKind, HarnessServiceResponseKind, HarnessSessionTarget,
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOperation, ManagedToolOutcome,
        ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolResponse,
    };
    let (temp, launch) = fixture();
    let harness = CodexHarness::default();
    let instance = HarnessInstance {
        instance_id: "codex-instance".into(),
        plugin_id: "bcode.codex-harness".into(),
        executable: launch.executable.to_string_lossy().into_owned(),
        config_namespace: launch.codex_home.to_string_lossy().into_owned(),
        auth: HarnessAuthBinding {
            provider_id: "bcode.codex".into(),
            profile: "native".into(),
            credential_namespace: launch.codex_home.to_string_lossy().into_owned(),
            custody: AuthCustodyMode::NativeManaged,
        },
    };
    let open = invoke_harness(
        &harness,
        &HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "req-open".into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "open-1".into(),
                    session_id: "bcode-session".into(),
                    generation: 7,
                    working_directory: launch.working_directory.to_string_lossy().into_owned(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: bridged_ads(),
                },
            },
        },
    );
    let HarnessServiceResponseKind::Opened {
        response: confirmed_binding,
    } = open.kind
    else {
        panic!("expected Opened, got {:?}", open.kind);
    };

    let scope = queue_scope("bcode-session", 7, "bridge-e2e");
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }
        ),
        ManagedToolQueueResponse::Bound
    );
    // Wrong generation is rejected.
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Bind {
                scope: queue_scope("bcode-session", 8, "bridge-wrong-gen"),
            },
        ),
        ManagedToolQueueResponse::Rejected
    );

    let submit = invoke_harness(
        &harness,
        &HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "req-submit".into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Submit {
                target: HarnessSessionTarget::Confirmed {
                    session: confirmed_binding.clone(),
                },
                submission: HarnessSubmission {
                    placement: HarnessPlacement::NextTurn,
                    ..submission("bridged-ocr")
                },
            },
        },
    );
    assert!(matches!(
        submit.kind,
        HarnessServiceResponseKind::Receipt {
            response: HarnessReceipt {
                state: HarnessDeliveryState::NativeAccepted,
                ..
            }
        }
    ));

    let mut after = None;
    let mut all_observations = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let prepare = loop {
        assert!(Instant::now() < deadline, "timed out waiting for Prepare");
        let obs = invoke_harness(
            &harness,
            &HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: format!("req-obs-{}", all_observations.len()),
                instance: instance.clone(),
                kind: HarnessRequestKind::Observe {
                    request: HarnessObserveRequest {
                        target: HarnessSessionTarget::Confirmed {
                            session: confirmed_binding.clone(),
                        },
                        after: after.clone(),
                        limit: 16,
                        wait_millis: 20,
                        native_verdicts: Vec::new(),
                        retention: None,
                    },
                },
            },
        );
        if let HarnessServiceResponseKind::Observations { response: page } = obs.kind {
            after = page.next_after;
            all_observations.extend(page.observations);
        }
        if let ManagedToolQueueResponse::Requests { mut requests } = invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0,
            },
        ) && !requests.is_empty()
        {
            break requests.remove(0);
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    // Bridged tool calls must never emit a spurious parent-assistance interaction.
    assert!(
        !all_observations
            .iter()
            .any(|event| matches!(event.kind, HarnessObservationKind::Interaction { .. }))
    );

    let ManagedToolOperation::Prepare {
        invocation_id,
        tool_name,
        arguments,
    } = prepare.operation
    else {
        panic!("expected Prepare, got {:?}", prepare.operation);
    };
    assert_eq!(tool_name, "ocr.extract");
    assert_eq!(arguments, serde_json::json!({"path": "scan.png"}));

    let prep_hash = "c".repeat(64);
    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id: invocation_id.clone(),
                        preparation_sha256: prep_hash.clone(),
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
        panic!("expected Requests after Prepared");
    };
    assert_eq!(requests.len(), 1);
    let invoke = requests.remove(0);
    assert_eq!(
        invoke.operation,
        ManagedToolOperation::Invoke {
            invocation_id,
            preparation_sha256: prep_hash,
        }
    );

    assert_eq!(
        invoke_tool_queue(
            &harness,
            &ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: serde_json::json!({
                            "model_output": "hello from ocr",
                            "is_error": false,
                        }),
                    },
                },
            },
        ),
        ManagedToolQueueResponse::Completed
    );

    let mut terminal = false;
    while Instant::now() < deadline && !terminal {
        let obs = invoke_harness(
            &harness,
            &HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: format!("req-obs-end-{}", all_observations.len()),
                instance: instance.clone(),
                kind: HarnessRequestKind::Observe {
                    request: HarnessObserveRequest {
                        target: HarnessSessionTarget::Confirmed {
                            session: confirmed_binding.clone(),
                        },
                        after: after.clone(),
                        limit: 16,
                        wait_millis: 20,
                        native_verdicts: Vec::new(),
                        retention: None,
                    },
                },
            },
        );
        if let HarnessServiceResponseKind::Observations { response: page } = obs.kind {
            after = page.next_after;
            for event in page.observations {
                if matches!(
                    event.kind,
                    HarnessObservationKind::NativeTurnTerminal {
                        disposition: HarnessTerminalDisposition::Completed,
                        ..
                    }
                ) {
                    terminal = true;
                }
                all_observations.push(event);
            }
        }
    }
    assert!(terminal, "turn must complete after tool reply");
    assert!(all_observations.iter().any(|event| matches!(
        &event.kind,
        HarnessObservationKind::ToolResult { output, is_error: false, .. }
        if output == "hello from ocr"
    )));

    let reply = calls(&temp)
        .into_iter()
        .find(|call| call["callback"] == 92)
        .expect("fixture must receive JSON-RPC reply for id 92");
    assert_eq!(
        reply["result"],
        serde_json::json!({
            "contentItems": [{"type": "inputText", "text": "hello from ocr"}],
            "success": true
        })
    );
}

#[test]
fn bridged_tool_call_unbound_denied_revoked_and_namespaced_reply_with_failure() {
    use bcode_harness_models::{
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOutcome, ManagedToolResponse,
    };

    // 1. Unbound queue replies immediately with success: false.
    {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let events = observations(&mut session, false);
        assert!(events.iter().any(|event| matches!(
            event.kind,
            HarnessObservationKind::NativeTurnTerminal {
                disposition: HarnessTerminalDisposition::Completed,
                ..
            }
        )));
        let reply = calls(&temp)
            .into_iter()
            .find(|call| call["callback"] == 92)
            .unwrap();
        assert_eq!(reply["success"], false);
    }

    // 2. Denied Prepare replies with success: false and never queues Invoke.
    {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-deny");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let req = loop {
            assert!(Instant::now() < deadline);
            let _ = session.observe(16).unwrap();
            let mut drained = session.drain_tool_queue(&scope).unwrap();
            if !drained.is_empty() {
                break drained.remove(0);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            session
                .complete_tool_queue(
                    &scope,
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: req.request_id,
                        outcome: ManagedToolOutcome::Denied,
                    },
                )
                .is_some()
        );
        assert_eq!(session.drain_tool_queue(&scope).unwrap(), Vec::new());
        let _ = observations(&mut session, false);
        let reply = calls(&temp)
            .into_iter()
            .find(|call| call["callback"] == 92)
            .unwrap();
        assert_eq!(reply["success"], false);
    }

    // 2b. A tool's own preparation refusal reaches the model as a failed result with its text.
    {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-refuse");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let req = loop {
            assert!(Instant::now() < deadline);
            let _ = session.observe(16).unwrap();
            let mut drained = session.drain_tool_queue(&scope).unwrap();
            if !drained.is_empty() {
                break drained.remove(0);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            session
                .complete_tool_queue(
                    &scope,
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: req.request_id,
                        outcome: ManagedToolOutcome::Failed {
                            message: "path is required".into(),
                        },
                    },
                )
                .is_some()
        );
        assert_eq!(session.drain_tool_queue(&scope).unwrap(), Vec::new());
        let _ = observations(&mut session, false);
        let reply = calls(&temp)
            .into_iter()
            .find(|call| call["callback"] == 92)
            .unwrap();
        assert_eq!(reply["success"], false);
        assert_eq!(
            reply["result"]["contentItems"][0]["text"],
            "path is required"
        );
    }

    // 3. Revoke fails pending bridged call with "Host tool grant revoked".
    {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-revoke");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < deadline);
            let _ = session.observe(16).unwrap();
            if !session.drain_tool_queue(&scope).unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(session.revoke_tool_queue(&scope));
        assert!(session.drain_tool_queue(&scope).is_none());
        let _ = observations(&mut session, false);
        let reply = calls(&temp)
            .into_iter()
            .find(|call| call["callback"] == 92)
            .unwrap();
        assert_eq!(
            reply["result"],
            serde_json::json!({
                "contentItems": [{"type": "inputText", "text": "Host tool grant revoked"}],
                "success": false
            })
        );
    }

    // 4. Non-null namespace is rejected immediately without queueing.
    {
        let (temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-ns");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-namespaced")
            })
            .unwrap();
        let _ = observations(&mut session, false);
        assert_eq!(session.drain_tool_queue(&scope).unwrap(), Vec::new());
        let reply = calls(&temp)
            .into_iter()
            .find(|call| call["callback"] == 95)
            .unwrap();
        assert_eq!(reply["success"], false);
    }
}

#[test]
fn a_malformed_host_answer_fails_the_bridged_call_and_the_turn_goes_on() {
    use bcode_harness_models::{
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOperation, ManagedToolOutcome, ManagedToolResponse,
    };
    for bad_preparation in [true, false] {
        let (temp, launch) = fixture();
        let ads = bridged_ads();
        let mut session =
            CodexSession::open_with_tools(&launch, binding(), false, None, None, None, &ads)
                .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-malformed");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let prepare = loop {
            assert!(Instant::now() < deadline);
            let _ = session.observe(16).unwrap();
            if let Some(request) = session.drain_tool_queue(&scope).unwrap().pop() {
                break request;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let ManagedToolOperation::Prepare { invocation_id, .. } = prepare.operation else {
            panic!("expected Prepare");
        };
        let mut answer = |outcome| {
            let response = ManagedToolResponse {
                version: MANAGED_TOOL_BRIDGE_VERSION,
                request_id: prepare.request_id.clone(),
                outcome,
            };
            assert!(session.complete_tool_queue(&scope, response).is_some());
        };
        let digest = if bad_preparation {
            "short"
        } else {
            &"a".repeat(64)
        };
        answer(ManagedToolOutcome::Prepared {
            invocation_id,
            preparation_sha256: digest.into(),
        });
        if !bad_preparation {
            answer(ManagedToolOutcome::Recorded {
                result: serde_json::json!({"model_output": 1, "is_error": false}),
            });
        }
        // The turn ends only once the native call was answered.
        let _ = observations(&mut session, false);
        let replies: Vec<_> = calls(&temp)
            .into_iter()
            .filter(|call| call["callback"] == 92)
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["success"], false);
        let mut next = submission("queued");
        next.placement = HarnessPlacement::NextTurn;
        assert_eq!(
            session.submit(&next).unwrap().state,
            HarnessDeliveryState::NativeAccepted
        );
    }
}

#[test]
fn resumed_session_handles_bridged_tool_call_without_dynamic_tools_on_resume() {
    use bcode_harness_models::{
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOperation, ManagedToolOutcome, ManagedToolResponse,
    };
    let (temp, launch) = fixture();
    let ads = bridged_ads();
    let initial =
        CodexSession::open_with_tools(&launch, binding(), false, None, None, None, &ads).unwrap();
    let retained = initial.binding().clone();
    drop(initial);

    let mut resumed =
        CodexSession::open_with_tools(&launch, retained, true, None, None, None, &ads).unwrap();
    let resume_call = calls(&temp)
        .into_iter()
        .find(|call| call["method"] == "thread/resume")
        .expect("expected thread/resume RPC");
    assert_eq!(resume_call["hasDynamicTools"], false);

    let scope = queue_scope("bcode-session", 7, "bridge-resume");
    assert!(resumed.bind_tool_queue(scope.clone()));
    resumed
        .submit(&HarnessSubmission {
            placement: HarnessPlacement::NextTurn,
            ..submission("bridged-delegate-null-args")
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let prepare = loop {
        assert!(Instant::now() < deadline);
        let _ = resumed.observe(16).unwrap();
        let mut drained = resumed.drain_tool_queue(&scope).unwrap();
        if !drained.is_empty() {
            break drained.remove(0);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let ManagedToolOperation::Prepare {
        invocation_id,
        tool_name,
        arguments,
    } = prepare.operation
    else {
        panic!("expected Prepare");
    };
    assert_eq!(tool_name, "harness.delegate");
    assert_eq!(arguments, serde_json::json!({}));

    assert!(
        resumed
            .complete_tool_queue(
                &scope,
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id,
                        preparation_sha256: "d".repeat(64),
                    },
                },
            )
            .is_some()
    );
    let invoke = resumed.drain_tool_queue(&scope).unwrap().remove(0);
    assert!(
        resumed
            .complete_tool_queue(
                &scope,
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: serde_json::json!({
                            "model_output": "delegated ok",
                            "is_error": false,
                        }),
                    },
                },
            )
            .is_some()
    );
    let _ = observations(&mut resumed, false);
    let reply = calls(&temp)
        .into_iter()
        .find(|call| call["callback"] == 93)
        .unwrap();
    assert_eq!(
        reply["result"],
        serde_json::json!({
            "contentItems": [{"type": "inputText", "text": "delegated ok"}],
            "success": true
        })
    );
}

#[test]
fn server_request_resolved_and_turn_interrupt_clean_up_pending_bridged_calls() {
    use bcode_harness_models::{
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOutcome, ManagedToolResponse,
    };

    // serverRequest/resolved drops queued/pending call cleanly.
    {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-resolved");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-resolved")
            })
            .unwrap();
        let _ = observations(&mut session, false);
        assert_eq!(session.drain_tool_queue(&scope).unwrap(), Vec::new());
    }

    // turn/interrupt clears pending bridged call so stale completion is rejected.
    {
        let (_temp, launch) = fixture();
        let mut session = CodexSession::open_with_tools(
            &launch,
            binding(),
            false,
            None,
            None,
            None,
            &bridged_ads(),
        )
        .unwrap();
        let scope = queue_scope("bcode-session", 7, "bridge-interrupt");
        assert!(session.bind_tool_queue(scope.clone()));
        session
            .submit(&HarnessSubmission {
                placement: HarnessPlacement::NextTurn,
                ..submission("bridged-ocr")
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let req = loop {
            assert!(Instant::now() < deadline);
            let _ = session.observe(16).unwrap();
            let mut drained = session.drain_tool_queue(&scope).unwrap();
            if !drained.is_empty() {
                break drained.remove(0);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        session.interrupt(7, "turn-1").unwrap();
        assert!(
            session
                .complete_tool_queue(
                    &scope,
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: req.request_id,
                        outcome: ManagedToolOutcome::Denied,
                    },
                )
                .is_none()
        );
        assert_eq!(session.drain_tool_queue(&scope).unwrap(), Vec::new());
    }
}

#[test]
fn a_late_retry_of_a_recent_setting_is_not_sent_again() {
    use bcode_harness_models::{
        HarnessConfigureRequest, HarnessFailure, HarnessInstance, HarnessOpenRequest,
        HarnessRequest, HarnessRequestKind, HarnessServiceResponseKind, HarnessSessionSetting,
        HarnessSessionTarget,
    };
    let (temp, launch) = fixture();
    let harness = CodexHarness::default();
    let home = launch.codex_home.to_string_lossy().into_owned();
    let request = |kind| HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "request".into(),
        instance: HarnessInstance {
            instance_id: "codex-instance".into(),
            plugin_id: "bcode.codex-harness".into(),
            executable: launch.executable.to_string_lossy().into_owned(),
            config_namespace: home.clone(),
            auth: HarnessAuthBinding {
                provider_id: "bcode.codex".into(),
                profile: "native".into(),
                credential_namespace: home.clone(),
                custody: AuthCustodyMode::NativeManaged,
            },
        },
        kind,
    };
    let open = HarnessOpenRequest {
        context: None,
        open_id: "open".into(),
        session_id: "bcode-session".into(),
        generation: 7,
        working_directory: launch.working_directory.to_string_lossy().into_owned(),
        resume: None,
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let opened = invoke_harness(
        &harness,
        &request(HarnessRequestKind::Open { request: open }),
    );
    let HarnessServiceResponseKind::Opened { response: binding } = opened.kind else {
        panic!("expected Opened, got {:?}", opened.kind);
    };
    // The fixture refuses every setting, which settles each of them.
    let configure = |number: usize| {
        let configure = HarnessConfigureRequest {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            mutation_id: format!("model-{number:02}"),
            setting: HarnessSessionSetting::Model {
                model_id: "model".into(),
            },
        };
        let mut request = request(HarnessRequestKind::Configure { request: configure });
        request.request_id = format!("model-{number:02}");
        let answer = invoke_harness(&harness, &request).kind;
        assert!(
            matches!(
                answer,
                HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Policy
                }
            ),
            "{answer:?}"
        );
    };
    // More than are remembered, and the newest has the smallest ID.
    (0..70).rev().for_each(configure);
    (0..64).for_each(configure);
    let sent = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "thread/settings/update");
    assert_eq!(sent.count(), 70);
}

#[test]
fn a_stop_without_a_turn_does_not_keep_a_later_turn_from_being_stopped() {
    use bcode_harness_models::{
        HarnessControlRequest, HarnessFailure, HarnessInstance, HarnessOpenRequest, HarnessRequest,
        HarnessRequestKind, HarnessServiceResponseKind, HarnessSessionTarget,
    };
    let (temp, launch) = fixture();
    let harness = CodexHarness::default();
    let home = launch.codex_home.to_string_lossy().into_owned();
    let invoke = |id: &str, kind| {
        let request = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: id.into(),
            instance: HarnessInstance {
                instance_id: "codex-instance".into(),
                plugin_id: "bcode.codex-harness".into(),
                executable: launch.executable.to_string_lossy().into_owned(),
                config_namespace: home.clone(),
                auth: HarnessAuthBinding {
                    provider_id: "bcode.codex".into(),
                    profile: "native".into(),
                    credential_namespace: home.clone(),
                    custody: AuthCustodyMode::NativeManaged,
                },
            },
            kind,
        };
        invoke_harness(&harness, &request).kind
    };
    let open = HarnessOpenRequest {
        context: None,
        open_id: "open".into(),
        session_id: "bcode-session".into(),
        generation: 7,
        working_directory: launch.working_directory.to_string_lossy().into_owned(),
        resume: None,
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let opened = invoke("open", HarnessRequestKind::Open { request: open });
    let HarnessServiceResponseKind::Opened { response: session } = opened else {
        panic!("expected Opened, got {opened:?}");
    };
    let target = HarnessSessionTarget::Confirmed { session };
    let stop = |id: &str| {
        let request = HarnessControlRequest {
            target: target.clone(),
            mutation_id: id.into(),
            expected_submission_id: None,
        };
        invoke(id, HarnessRequestKind::Interrupt { request })
    };
    let submit = |text: &str| {
        let submission = HarnessSubmission {
            placement: HarnessPlacement::NextTurn,
            ..submission(text)
        };
        let target = target.clone();
        let id = submission.submission_id.clone();
        invoke(&id, HarnessRequestKind::Submit { target, submission })
    };
    let conflict = HarnessServiceResponseKind::Failure {
        response: HarnessFailure::Conflict,
    };
    for id in ["early", "early", "early-again"] {
        assert_eq!(stop(id), conflict);
    }
    let submitted = submit("approval");
    assert!(
        matches!(submitted, HarnessServiceResponseKind::Receipt { .. }),
        "{submitted:?}"
    );
    let stopped = stop("real");
    assert!(
        matches!(stopped, HarnessServiceResponseKind::Acknowledged { .. }),
        "{stopped:?}"
    );
    let interrupts = calls(&temp)
        .into_iter()
        .filter(|call| call["method"] == "turn/interrupt");
    assert_eq!(interrupts.count(), 1);
}

#[test]
fn a_stop_after_a_lost_message_stays_uncertain() {
    let (_temp, launch) = fixture();
    let mut session = CodexSession::open(&launch, binding(), false).unwrap();
    let _ = session.submit(&submission("lost-ack"));
    assert_eq!(session.interrupt_active(7), Err(CodexError::Uncertain));
}

#[test]
fn a_release_ends_the_native_process() {
    use bcode_harness_models::{
        HarnessInstance, HarnessOpenRequest, HarnessRequest, HarnessRequestKind,
        HarnessServiceResponseKind,
    };
    let (temp, launch) = fixture();
    let namespace = launch.codex_home.to_string_lossy().into_owned();
    let harness = CodexHarness::default();
    let opened = invoke_harness(
        &harness,
        &HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "open".into(),
            instance: HarnessInstance {
                instance_id: "codex-instance".into(),
                plugin_id: "bcode.codex-harness".into(),
                executable: launch.executable.to_string_lossy().into_owned(),
                config_namespace: namespace.clone(),
                auth: HarnessAuthBinding {
                    provider_id: "bcode.codex".into(),
                    profile: "native".into(),
                    credential_namespace: namespace,
                    custody: AuthCustodyMode::NativeManaged,
                },
            },
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "open-1".into(),
                    session_id: "bcode-session".into(),
                    generation: 7,
                    working_directory: temp.path().to_string_lossy().into_owned(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    );
    assert!(matches!(
        opened.kind,
        HarnessServiceResponseKind::Opened { .. }
    ));
    let pid = std::fs::read_to_string(temp.path().join("server.pid")).unwrap();
    assert!(is_running(&pid));
    harness.release();
    assert!(!is_running(&pid), "the native process outlived the release");
}

/// Whether a process, running or not yet reaped, has the id `pid`.
fn is_running(pid: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", "kill -0 \"$1\"", "sh", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}
