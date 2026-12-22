use super::*;

const LOOPED_FRAGMENT: &str = "    let tile = Tile::Gravel;\\n";

/// A provider round that starts a tool call and then streams one fragment of its arguments
/// forever: every delta is real progress, so only repetition detection can end the round.
fn looping_tool_call_context() -> bcode_model::ProviderRequestContext {
    let step = |event| bcode_fake_provider_plugin::FakeProviderEventScriptStep {
        gate: None,
        delay_ms: None,
        event,
    };
    let mut steps = vec![
        step(ProviderTurnEvent::ToolCallStarted {
            call_id: "call-loop".into(),
            name: "filesystem.write".into(),
        }),
        step(ProviderTurnEvent::ToolCallDelta {
            call_id: "call-loop".into(),
            delta: r#"{"path":"plan.rs","content":"fn main() {\n"#.into(),
        }),
    ];
    // Enough copies to fill the default detection window several times over.
    steps.extend((0..1_000).map(|_| {
        step(ProviderTurnEvent::ToolCallDelta {
            call_id: "call-loop".into(),
            delta: LOOPED_FRAGMENT.into(),
        })
    }));
    // Without detection the provider stays open (cancellably) far beyond the test timeout.
    steps.push(bcode_fake_provider_plugin::FakeProviderEventScriptStep {
        gate: None,
        delay_ms: Some(3_600_000),
        event: ProviderTurnEvent::TurnFinished {
            stop_reason: bcode_model::StopReason::ToolCall,
        },
    });
    let script = bcode_fake_provider_plugin::FakeProviderEventScript { steps };
    bcode_model::ProviderRequestContext {
        settings: BTreeMap::from([(
            "fake_event_script".into(),
            serde_json::to_string(&script).unwrap(),
        )]),
        ..bcode_model::ProviderRequestContext::default()
    }
}

#[tokio::test]
async fn looping_tool_arguments_end_the_round_retry_once_then_fail_visibly() {
    let sessions = SessionManager::default();
    let session = sessions
        .create_session(None, test_working_directory())
        .await
        .unwrap();
    let state = Arc::new(test_server_state_with_fake_provider(sessions));
    state.session_model_selections.lock().await.insert(
        session.id,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: Some("fake-echo".into()),
            provider_context: looping_tool_call_context(),
            ..Default::default()
        },
    );
    enqueue_prompt_submission(
        &state,
        session.id,
        ClientId::new(),
        bcode_session_models::SubmissionId("repetition-loop".into()),
        "write the plan".into(),
        bcode_session_models::SubmissionPlacement::FollowUp,
        false,
        bcode_session_models::TurnAdmissionMetadata::default(),
    )
    .await
    .unwrap();
    wait_for_terminal_turn(&state, session.id).await;

    let history = state.sessions.session_history(session.id).await.unwrap();
    drop(state);
    let rounds = history
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                SessionEventKind::TraceEvent { trace }
                    if trace.phase == SessionTracePhase::ModelProviderRoundStarted
            )
        })
        .count();
    assert_eq!(
        rounds, 4,
        "a round that keeps looping is retried three times with a corrective instruction"
    );
    let finished = history
        .iter()
        .find_map(|event| match &event.kind {
            SessionEventKind::ModelTurnFinished {
                outcome, message, ..
            } => Some((*outcome, message.clone().unwrap_or_default())),
            _ => None,
        })
        .expect("terminal turn");
    assert_eq!(finished.0, ModelTurnOutcome::Error);
    assert!(
        finished.1.contains("repeated the same")
            && finished
                .1
                .contains(&format!("{}-byte", LOOPED_FRAGMENT.len()))
            && finished.1.contains("filesystem.write"),
        "{}",
        finished.1
    );
    assert!(
        history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::SystemMessage { text } if text.contains("repeated the same")
        )),
        "the final failure is visible in the transcript"
    );
    assert!(
        !history.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::ToolInvocationResultRecorded { .. }
        )),
        "the discarded tool call never runs"
    );
}

#[test]
fn stream_progress_reports_repetition_only_when_enabled() {
    let mut progress = ModelStreamProgress::default().with_tool_argument_repetition_window(0);
    progress.start_tool_call("call-loop".into(), "filesystem.write".into(), None);
    for _ in 0..1_000 {
        progress.record_tool_call_delta("call-loop", LOOPED_FRAGMENT);
    }
    assert!(progress.repetitive_tool_call().is_none());

    let mut progress = ModelStreamProgress::default().with_tool_argument_repetition_window(1024);
    progress.start_tool_call("call-loop".into(), "filesystem.write".into(), None);
    for _ in 0..1_000 {
        progress.record_tool_call_delta("call-loop", LOOPED_FRAGMENT);
    }
    let (call, repetition) = progress.repetitive_tool_call().expect("detected");
    assert_eq!(call.tool_call_id, "call-loop");
    assert_eq!(repetition.period_bytes, LOOPED_FRAGMENT.len());
    progress.finish_tool_call("call-loop");
    assert!(progress.repetitive_tool_call().is_none());
}

#[tokio::test]
async fn repetition_recovery_is_bounded_until_a_round_succeeds() {
    let state = test_server_state(SessionManager::default());
    let session = state
        .sessions
        .create_session(None, "/tmp/repetition-recovery".into())
        .await
        .expect("session");
    let error = repetitive_tool_arguments_error("looped".into());
    let selection = SessionModelSelection::default();
    assert!(
        matching_provider_retry_policy(&state.model_retry, &error, &selection, &[], &[]).is_none(),
        "repetition never enters the unlimited generic retry policy"
    );
    let mut recovery = ModelTurnRecoveryState::default();
    for _ in 0..3 {
        assert!(recover_repetitive_arguments(&state, session.id, "t", &error, &mut recovery).await);
    }
    assert_eq!(
        recovery.retry_instruction.as_deref(),
        Some(REPETITIVE_TOOL_ARGUMENTS_RETRY_INSTRUCTION)
    );
    assert!(
        !recover_repetitive_arguments(&state, session.id, "t", &error, &mut recovery).await,
        "a fourth consecutive repetition fails the turn"
    );
    recovery.record_successful_provider_round();
    assert!(
        recover_repetitive_arguments(&state, session.id, "t", &error, &mut recovery).await,
        "a later, unrelated repetition gets its own corrective retries"
    );
    drop(session);
    drop(state);
}
