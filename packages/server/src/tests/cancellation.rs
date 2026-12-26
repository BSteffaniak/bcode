//! Cancellation through the real command path: a client's request, the session's cancel channel
//! and whichever phase of the turn has to read it.

use super::*;

/// Longest a cancel request may take to be answered.
const PROMPT: Duration = Duration::from_secs(15);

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
    assert_eq!(queue.clear_unstarted(&queued), 1);
    assert_eq!(queued.load(Ordering::Acquire), 0);
    assert!(matches!(
        queue.dispatch_hints.as_slice(),
        [FollowupCommand::ExecuteTurn {
            recovering: true,
            ..
        }]
    ));
}
