//! Cancellation through the real command path: a client's request, the session's cancel channel
//! and whichever phase of the turn has to read it.

use super::*;

/// Which provider answer makes the turn compact its context.
#[derive(Clone, Copy)]
enum Pressure {
    Overflow,
    OutputLimit,
}

/// Which provider request the compaction waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Local,
    Native,
}

/// Longest a cancelled turn may take to end; the held provider request never ends by itself, and
/// the native one takes [`NATIVE_DELAY`].
const PROMPT: Duration = Duration::from_secs(15);
const NATIVE_DELAY: Duration = Duration::from_secs(25);

async fn eventually(what: &str, mut reached: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

fn plugin_calls_running(state: &ServerState) -> usize {
    state
        .plugins
        .executor_statuses()
        .into_iter()
        .map(|status| status.running)
        .sum()
}

async fn admit(sessions: &SessionManager, session_id: SessionId, text: &str) -> SessionEvent {
    sessions
        .append_event(
            session_id,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: text.to_owned(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        )
        .await
        .unwrap()
}

fn compactions(history: &[SessionEvent]) -> usize {
    history
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                SessionEventKind::ContextCompacted { .. }
                    | SessionEventKind::ProviderContextCompacted { .. }
            )
        })
        .count()
}

/// While the turn compacts: steer it, then cancel it with a real command. Returns when the
/// cancel was answered.
async fn steer_and_cancel(
    state: &Arc<ServerState>,
    session_id: SessionId,
    handle: &SessionRuntimeHandle,
    backend: Backend,
    signal: &str,
) -> Instant {
    eventually("the compaction request starts", || match backend {
        Backend::Local => {
            bcode_fake_provider_plugin::fake_compaction_summary_signal_started(signal)
        }
        Backend::Native => bcode_fake_provider_plugin::fake_compaction_started(),
    })
    .await;
    assert_eq!(*handle.phase.lock().await, SessionRuntimePhase::Compacting);
    // Steering is taken while the provider still works.
    let (completion, steered) = oneshot::channel();
    handle
        .steering_commands
        .send(SteeringCommand {
            client_id: ClientId::new(),
            text: "steering during compaction".to_owned(),
            completion: Some(completion),
            execution: Box::default(),
        })
        .await
        .unwrap();
    let steered = tokio::time::timeout(PROMPT, steered)
        .await
        .expect("steering waited for the compaction")
        .unwrap();
    assert_eq!(steered.outcome, ModelTurnOutcome::Completed);
    let cancelled = tokio::time::timeout(
        PROMPT,
        enqueue_targeted_cancel_turn_command(state, session_id, false, None, None),
    )
    .await
    .expect("the cancel request was not answered")
    .unwrap();
    assert!(cancelled);
    Instant::now()
}

/// Cancel `cancels` turns in a row while they compact, each with a real command, and check that
/// each ends. Then run one more overflowing turn and check that it compacts and completes.
#[allow(clippy::too_many_lines)]
async fn cancel_during_compaction(pressure: Pressure, backend: Backend, cancels: usize) {
    let root = tempfile::tempdir().unwrap();
    let hold = root.path().join("hold");
    std::fs::write(&hold, b"").unwrap();
    let signal = root.path().display().to_string();
    let sessions = SessionManager::persistent(root.path().join("sessions")).unwrap();
    let session_id = sessions
        .create_session(None, test_working_directory())
        .await
        .unwrap()
        .id;
    append_test_history(&sessions, session_id, 8, 500).await;
    let state = Arc::new({
        let mut state = test_server_state_with_fake_provider(sessions);
        isolate_compaction_request_fixture(&mut state);
        state.startup_config.model.compaction.mode = bcode_config::CompactionMode::OnOverflow;
        state.startup_config.model.compaction.backend = match backend {
            Backend::Local => bcode_config::CompactionBackend::Local,
            Backend::Native => bcode_config::CompactionBackend::ProviderNative,
        };
        let settings = &mut state.selected_provider_context.settings;
        settings.insert("fake_compaction_summary_signal".to_owned(), signal.clone());
        if backend == Backend::Native {
            settings.insert("fake_native_compaction".to_owned(), "true".to_owned());
        }
        state
    });

    let (followup_commands, followups) = mpsc::channel(1);
    let mut followups = FollowupQueue::new(followups);
    let (steering_commands, mut steering) = mpsc::channel(1);
    let (cancel_commands, mut cancel_receiver) = mpsc::channel(1);
    let queued = Arc::new(ActivityCounter::new(0));
    let current_turn = Arc::new(Mutex::new(None));
    let phase = Arc::new(ActivityMutex::new(SessionRuntimePhase::Idle));
    let handle = SessionRuntimeHandle {
        followup_commands,
        steering_commands,
        cancel_commands,
        queued_followups: Arc::clone(&queued),
        queued_steering: Arc::new(ActivityCounter::new(0)),
        phase: Arc::clone(&phase),
        current_turn: Arc::clone(&current_turn),
    };
    state
        .session_runtimes
        .lock()
        .await
        .insert(session_id, handle.clone());
    let mut context = RuntimeCommandContext::new(
        &mut followups,
        &mut steering,
        &mut cancel_receiver,
        &queued,
        current_turn,
    );
    let mut permit = SessionTurnPermit::new(session_id);

    for round in 0..=cancels {
        let cancelled_round = round < cancels;
        let mut provider_context = state.selected_provider_context.clone();
        let settings = &mut provider_context.settings;
        match pressure {
            Pressure::OutputLimit if cancelled_round => {
                settings.insert("fake_max_tokens_once".to_owned(), "true".to_owned());
            }
            Pressure::Overflow | Pressure::OutputLimit => {
                settings.insert("fake_context_overflow_once".to_owned(), round.to_string());
            }
        }
        if cancelled_round {
            settings.insert("fake_turn_hold_file".to_owned(), hold.display().to_string());
            settings.insert(
                "fake_compaction_delay_ms".to_owned(),
                NATIVE_DELAY.as_millis().to_string(),
            );
        }
        state.session_model_selections.lock().await.insert(
            session_id,
            SessionModelSelection {
                provider_plugin_id: Some("bcode.fake-provider".to_owned()),
                model_id: Some("fake-echo".to_owned()),
                provider_context,
                ..SessionModelSelection::default()
            },
        );
        bcode_fake_provider_plugin::reset_fake_compaction_summary_signal(&signal);
        let trigger = admit(&state.sessions, session_id, &format!("turn {round}")).await;
        let turn = Box::pin(run_model_turn(
            &state,
            &mut permit,
            &trigger,
            ClientId::new(),
            None,
            &mut context,
            &phase,
            None,
            false,
        ));
        if !cancelled_round {
            let completion = tokio::time::timeout(Duration::from_secs(60), turn)
                .await
                .expect("the turn after the cancelled one did not end");
            let history = state.sessions.session_history(session_id).await.unwrap();
            assert_eq!(
                completion.outcome,
                ModelTurnOutcome::Completed,
                "{:?}",
                completion.message
            );
            assert_eq!(compactions(&history), 1);
            if backend == Backend::Local {
                // Each cancelled operation was superseded with its charge, not forgotten.
                let superseded = history
                    .iter()
                    .filter(|event| {
                        serde_json::to_string(event)
                            .unwrap()
                            .contains("bcode.compaction.supersession.v1")
                    })
                    .count();
                assert_eq!(superseded, cancels);
            }
            continue;
        }
        let client = steer_and_cancel(&state, session_id, &handle, backend, &signal);
        let (completion, cancelled_at) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(turn, client)
        })
        .await
        .expect("the cancelled turn did not end");
        assert_eq!(completion.outcome, ModelTurnOutcome::Cancelled);
        assert!(cancelled_at.elapsed() < PROMPT);
        if backend == Backend::Local {
            // The held request would never end by itself: the provider was told to stop.
            eventually("the provider request stops", || {
                plugin_calls_running(&state) == 0
            })
            .await;
            assert!(hold.exists());
        }
        let history = state.sessions.session_history(session_id).await.unwrap();
        assert_eq!(compactions(&history), 0);
    }
    drop(state);
}

/// Run on the daemon's thread stack instead of libtest's smaller one: a turn that replaces a
/// cancelled compaction nests a second one, which debug builds do not fit into the latter.
fn on_daemon_stack<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(crate::embedded_host::EMBEDDED_DAEMON_THREAD_STACK_BYTES)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
                .block_on(test());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn a_cancel_command_ends_overflow_compaction() {
    on_daemon_stack(|| cancel_during_compaction(Pressure::Overflow, Backend::Local, 2));
}

#[test]
fn a_cancel_command_ends_output_limit_compaction() {
    on_daemon_stack(|| cancel_during_compaction(Pressure::OutputLimit, Backend::Local, 1));
}

#[test]
fn a_cancel_command_ends_provider_native_compaction() {
    on_daemon_stack(|| async {
        let _guard = bcode_fake_provider_plugin::fake_compaction_test_guard().await;
        bcode_fake_provider_plugin::reset_fake_compaction_started();
        cancel_during_compaction(Pressure::Overflow, Backend::Native, 1).await;
    });
}

/// Skills the session started, oldest first.
async fn started_skills(state: &ServerState, session_id: SessionId) -> Vec<String> {
    state
        .sessions
        .session_history(session_id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::SkillInvoked { arguments, .. } => Some(arguments),
            _ => None,
        })
        .collect()
}

async fn until_skill_runs(state: &ServerState, session_id: SessionId, expected: &[&str]) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while started_skills(state, session_id).await != expected
            || state.session_current_turn(session_id).await.is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {expected:?}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_the_queue_removes_skills_the_session_loop_already_took() {
    let root = tempfile::tempdir().unwrap();
    let hold = root.path().join("hold");
    std::fs::write(&hold, b"").unwrap();
    let workspace = root.path().join("workspace");
    let skill = workspace.join(".bcode/skills/queued-skill");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nid: queued-skill\nname: Queued Skill\ndescription: Fixture\n---\nAnswer.",
    )
    .unwrap();
    let sessions = SessionManager::persistent(root.path().join("sessions")).unwrap();
    let session_id = sessions.create_session(None, workspace).await.unwrap().id;
    let state = Arc::new({
        let mut state = test_server_state_with_fake_provider(sessions);
        state.startup_config.invariants.enabled = false;
        // Every turn stays open until it is cancelled.
        state
            .selected_provider_context
            .settings
            .insert("fake_turn_hold_file".to_owned(), hold.display().to_string());
        state
    });
    state.session_model_selections.lock().await.insert(
        session_id,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".to_owned()),
            model_id: Some("fake-echo".to_owned()),
            provider_context: state.selected_provider_context.clone(),
            ..SessionModelSelection::default()
        },
    );
    let client = ClientId::new();
    let invoke = |name: &'static str| {
        session_operations::invoke_skill(
            &state,
            client,
            session_id,
            SkillId::new("queued-skill"),
            name.to_owned(),
            format!("run {name}"),
            bcode_session_models::TurnExecutionOptions::default(),
        )
    };
    let cancel = |clear_queue| {
        tokio::time::timeout(
            PROMPT,
            session_operations::cancel_turn(&state, session_id, clear_queue, client, None),
        )
    };

    assert!(Box::pin(invoke("first")).await.is_ok());
    until_skill_runs(&state, session_id, &["first"]).await;
    // Both wait in the channel; once the first turn ends, the loop takes both and starts x.
    assert!(Box::pin(invoke("x")).await.is_ok());
    assert!(Box::pin(invoke("y")).await.is_ok());
    assert!(Box::pin(cancel(false)).await.unwrap().unwrap());
    until_skill_runs(&state, session_id, &["first", "x"]).await;
    // One more waits in the channel.
    assert!(Box::pin(invoke("z")).await.is_ok());

    assert!(Box::pin(cancel(true)).await.unwrap().unwrap());
    // The runtime retires after two idle seconds, so by then nothing waited to run.
    tokio::time::timeout(Duration::from_secs(30), async {
        while state
            .session_runtimes
            .lock()
            .await
            .contains_key(&session_id)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the session settles");
    assert_eq!(started_skills(&state, session_id).await, ["first", "x"]);
    let history = state.sessions.session_history(session_id).await.unwrap();
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::SystemMessage { text, .. } if text.contains("cleared 2 queued")
    )));
    drop(state);
}

/// The continuation of an interrupted turn is not queued work: without it, the started turn
/// would hold up everything behind it.
#[tokio::test]
async fn clearing_the_queue_keeps_the_continuation_of_a_started_turn() {
    let sessions = SessionManager::default();
    let session_id = sessions
        .create_session(None, test_working_directory())
        .await
        .unwrap()
        .id;
    let event = sessions
        .append_event(
            session_id,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "turn".to_owned(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        )
        .await
        .unwrap();
    let (sender, receiver) = mpsc::channel(2);
    for recovering in [false, true] {
        let ownership = sessions
            .acquire_session_ownership(
                session_id,
                bcode_session::SessionOwnershipKind::QueuedCommand,
            )
            .await
            .unwrap();
        sender
            .send(FollowupCommand::ExecuteTurn {
                client_id: ClientId::new(),
                runtime_context: None,
                user_event: Box::new(event.clone()),
                queued_steering: None,
                cancel_state: None,
                completion: None,
                recovering,
                ownership,
            })
            .await
            .unwrap();
    }
    let queued = ActivityCounter::new(2);
    let mut queue = FollowupQueue::new(receiver);
    assert_eq!(queue.clear_unstarted(&queued, &BTreeSet::new()), 1);
    assert_eq!(queued.load(Ordering::Acquire), 0);
    assert!(matches!(
        queue.dispatch_hints.as_slice(),
        [FollowupCommand::ExecuteTurn {
            recovering: true,
            ..
        }]
    ));
}
