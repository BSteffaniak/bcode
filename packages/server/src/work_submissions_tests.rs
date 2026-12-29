//! Queued skill invocations and compactions keep their place among messages, survive the loss of
//! the daemon, run at most once, and can be cancelled and cleared.

use crate::submission_recovery_tests::{recovery_fixture_with, wait_for_terminals};
use crate::{
    Arc, ClientId, Duration, ServerState, SessionEventKind, SessionId, SessionManager,
    live_submission_runtime, session_operations, submission_recovery, wake_pending_submission,
};
use bcode_session_models::{
    ModelTurnOutcome, PromptSubmission, SessionEvent, SubmissionExecutionDescriptor, SubmissionId,
    SubmissionPlacement, SubmissionStatus, SubmissionTarget, SubmissionWork, TurnAdmissionMetadata,
    TurnExecutionOptions, TurnId, WorkSubmissionChange, WorkSubmissionOutcome,
};
use bcode_skill_models::SkillId;
use std::path::PathBuf;

/// One stored session that several daemons serve one after another.
struct Stored {
    directory: tempfile::TempDir,
    descriptor: SubmissionExecutionDescriptor,
    runtime: crate::ClientRuntimeContext,
    session_id: SessionId,
}

impl Stored {
    fn hold(&self) -> PathBuf {
        self.directory.path().join("hold")
    }

    /// A daemon with the configuration that the session's client has.
    fn daemon(&self) -> Arc<ServerState> {
        let mut state = daemon_state(
            SessionManager::persistent(self.directory.path().join("sessions")).unwrap(),
        );
        state.selected_provider_context = self.runtime.provider_context.clone();
        Arc::new(state)
    }

    /// The client's configuration, with `model` as its default.
    fn runtime_with_default(&self, model: &str) -> crate::ClientRuntimeContext {
        let mut runtime = self.runtime.clone();
        let contents = runtime.effective_config_toml.as_deref().unwrap();
        let mut config = bcode_config::decode_effective_config(contents).unwrap();
        config.model.model_id = Some(model.to_owned());
        let contents = bcode_config::encode_effective_config(&config).unwrap();
        let path = self.directory.path().join("client.toml");
        std::fs::write(&path, &contents).unwrap();
        let launch = runtime.config_launch.as_mut().unwrap();
        launch
            .recovery_sources
            .as_mut()
            .unwrap()
            .exclusive_config_path = Some(path);
        runtime.effective_config_toml = Some(Box::new(contents));
        runtime.selected_model_id = Some(model.to_owned());
        runtime
    }

    /// A daemon that other daemons, though here in one process, are told apart from.
    fn named_daemon(&self, id: &str) -> Arc<ServerState> {
        Arc::new(daemon_state(
            SessionManager::persistent_with_metrics_and_lease_owner(
                self.directory.path().join("sessions"),
                bcode_metrics::MetricsRegistry::disabled(),
                bcode_session::lease::SessionLeaseOwnerContext {
                    build_fingerprint: Some("artifact".into()),
                    daemon_instance_id: Some(id.into()),
                    ..Default::default()
                },
            )
            .unwrap(),
        ))
    }

    async fn accept(&self, state: &ServerState, id: &str, work: Option<SubmissionWork>) {
        self.accept_with(state, id, work, |_| {}).await;
    }

    async fn accept_with(
        &self,
        state: &ServerState,
        id: &str,
        work: Option<SubmissionWork>,
        change: impl FnOnce(&mut PromptSubmission) + Send,
    ) {
        let mut submission = PromptSubmission {
            id: SubmissionId(id.into()),
            client_id: ClientId::new(),
            text: format!("input {id}"),
            admission: TurnAdmissionMetadata::default(),
            requested_placement: SubmissionPlacement::FollowUp,
            target: SubmissionTarget::OwnTurn {
                turn_id: TurnId(format!("turn-{id}")),
            },
            execution_descriptor: Some(Box::new(self.descriptor.clone())),
            redirected_from: None,
            steering_refusal: None,
            work: work.map(Box::new),
        };
        change(&mut submission);
        state
            .sessions
            .accept_submission(self.session_id, submission)
            .await
            .unwrap();
    }
}

fn daemon_state(sessions: SessionManager) -> ServerState {
    let mut state = crate::tests::test_server_state_with_fake_provider(sessions);
    state.startup_config.invariants.enabled = false;
    state
}

fn skill(arguments: &str) -> SubmissionWork {
    SubmissionWork::Skill {
        skill_id: SkillId::new("queued-skill"),
        arguments: arguments.to_owned(),
        source: None,
    }
}

fn write_skill(directory: &std::path::Path) {
    let skill = directory.join(".bcode/skills/queued-skill");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nid: queued-skill\nname: Queued Skill\ndescription: Fixture\n---\nAnswer.",
    )
    .unwrap();
}

/// Run one daemon's life. Whatever it still runs when `life` returns is dropped where it stands,
/// as when its process is killed.
fn daemon_life<T: Send + 'static>(
    life: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let value = runtime.block_on(life);
            runtime.shutdown_timeout(Duration::from_secs(2));
            value
        })
        .unwrap()
        .join()
        .unwrap()
}

/// A stored session; its turns stay open while the hold file exists.
async fn stored() -> Stored {
    let directory = tempfile::tempdir().unwrap();
    let hold = directory.path().join("hold");
    let (_, runtime, descriptor) = recovery_fixture_with(
        directory.path(),
        &[("fake_turn_hold_file", hold.to_str().unwrap())],
    );
    write_skill(directory.path());
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let session_id = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap()
        .id;
    sessions
        .release_idle_session_resources(session_id)
        .await
        .unwrap();
    Stored {
        directory,
        descriptor,
        runtime,
        session_id,
    }
}

/// Identities of the submissions that ran, in the order in which they started.
fn started(history: &[SessionEvent]) -> Vec<&str> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SubmissionActivated { submission_id, .. } => {
                Some(submission_id.0.as_str())
            }
            SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            } if matches!(**change, WorkSubmissionChange::Started) => {
                Some(submission_id.0.as_str())
            }
            _ => None,
        })
        .collect()
}

fn outcomes(history: &[SessionEvent]) -> Vec<(&str, WorkSubmissionOutcome)> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            } => match **change {
                WorkSubmissionChange::Finished { outcome } => {
                    Some((submission_id.0.as_str(), outcome))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Arguments of the skills that took effect.
fn invoked(history: &[SessionEvent]) -> Vec<&str> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SkillInvoked { arguments, .. } => Some(arguments.as_str()),
            _ => None,
        })
        .collect()
}

fn notices<'a>(history: &'a [SessionEvent], part: &str) -> Vec<&'a str> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SystemMessage { text, .. } if text.contains(part) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect()
}

async fn history_until(
    state: &ServerState,
    session_id: SessionId,
    what: &str,
    done: impl Fn(&[SessionEvent]) -> bool,
) -> Vec<SessionEvent> {
    let mut history = Vec::new();
    for _ in 0..3_000 {
        history = state.sessions.session_history(session_id).await.unwrap();
        if done(&history) {
            return history;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting until {what}: {history:#?}");
}

#[test]
fn mixed_work_accepted_before_a_crash_runs_once_in_acceptance_order() {
    let stored = daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        stored.accept(&state, "skill", Some(skill("review"))).await;
        stored.accept(&state, "message", None).await;
        stored
            .accept(&state, "compact", Some(SubmissionWork::Compaction))
            .await;
        stored
            .accept(&state, "last-skill", Some(skill("again")))
            .await;
        stored.accept(&state, "last-message", None).await;
        drop(state);
        stored
    });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        Box::pin(crate::recover_abandoned_session_runtime_work_best_effort(
            &state, session_id,
        ))
        .await;
        let _handle = live_submission_runtime(&state, session_id).await;
        let history = wait_for_terminals(&state, session_id, 4).await;
        assert_eq!(
            started(&history),
            ["skill", "message", "compact", "last-skill", "last-message"]
        );
        assert_eq!(invoked(&history), ["review", "again"]);
        let ended = outcomes(&history);
        assert_eq!(
            ended.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["skill", "compact", "last-skill"]
        );
        assert!(
            ended
                .iter()
                .all(|(_, outcome)| *outcome != WorkSubmissionOutcome::Interrupted)
        );
        assert_eq!(
            state
                .sessions
                .pending_submissions(session_id, None, 8)
                .await
                .unwrap(),
            Vec::new()
        );
        state.request_shutdown();
    });
}

#[test]
fn work_started_by_a_lost_daemon_is_reported_and_never_run_again() {
    let stored = daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        for (id, work) in [
            ("skill", Some(skill("lost"))),
            ("compact", Some(SubmissionWork::Compaction)),
        ] {
            stored.accept(&state, id, work).await;
            state
                .sessions
                .activate_submission(stored.session_id, SubmissionId(id.into()))
                .await
                .unwrap();
        }
        stored.accept(&state, "later", None).await;
        drop(state);
        stored
    });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        Box::pin(crate::recover_abandoned_session_runtime_work_best_effort(
            &state, session_id,
        ))
        .await;
        let history = wait_for_terminals(&state, session_id, 1).await;
        assert_eq!(started(&history), ["skill", "compact", "later"]);
        assert_eq!(
            outcomes(&history),
            [
                ("skill", WorkSubmissionOutcome::Interrupted),
                ("compact", WorkSubmissionOutcome::Interrupted)
            ]
        );
        assert_eq!(invoked(&history), Vec::<&str>::new());
        let told = notices(&history, "was interrupted when the daemon");
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].starts_with("input skill"));
        assert!(told[1].starts_with("input compact"));
        state.request_shutdown();
    });
}

/// The daemon may be lost between a compaction's own boundary and the end of its work.
#[test]
fn a_compaction_that_a_lost_daemon_completed_is_not_reported_as_interrupted() {
    let stored = daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        let session_id = stored.session_id;
        let through = append(&state, session_id, user_message(ClientId::new(), "earlier")).await;
        for id in ["done", "lost"] {
            stored
                .accept(&state, id, Some(SubmissionWork::Compaction))
                .await;
        }
        start_only(&state, session_id, "done").await;
        append(
            &state,
            session_id,
            SessionEventKind::ContextCompacted {
                summary: "what happened".to_owned(),
                compacted_through_sequence: through,
            },
        )
        .await;
        // The boundary before its start is not its own.
        start_only(&state, session_id, "lost").await;
        drop(state);
        stored
    });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        recover(&state, session_id).await;
        let history = history_until(&state, session_id, "both ended", |history| {
            outcomes(history).len() == 2
        })
        .await;
        assert_eq!(
            outcomes(&history),
            [
                ("done", WorkSubmissionOutcome::Ended),
                ("lost", WorkSubmissionOutcome::Interrupted)
            ]
        );
        let history = history_until(&state, session_id, "the user is told", |history| {
            !notices(history, "was interrupted").is_empty()
        })
        .await;
        let told = notices(&history, "was interrupted");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].starts_with("input lost"));
        state.request_shutdown();
    });
}

#[test]
fn a_daemon_lost_in_a_queued_skills_turn_does_not_invoke_the_skill_again() {
    let stored = daemon_life(async {
        let stored = stored().await;
        std::fs::write(stored.hold(), b"").unwrap();
        let state = stored.daemon();
        stored.accept(&state, "skill", Some(skill("held"))).await;
        stored.accept(&state, "later", None).await;
        let _handle = live_submission_runtime(&state, stored.session_id).await;
        history_until(
            &state,
            stored.session_id,
            "the skill's turn runs",
            |history| {
                history
                    .iter()
                    .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
            },
        )
        .await;
        drop(state);
        stored
    });
    std::fs::remove_file(stored.hold()).unwrap();
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        Box::pin(crate::recover_abandoned_session_runtime_work_best_effort(
            &state, session_id,
        ))
        .await;
        let history = history_until(&state, session_id, "the later message ran", |history| {
            history.iter().any(|event| {
                matches!(&event.kind, SessionEventKind::ModelTurnFinished { turn_id, .. }
                    if turn_id == "turn-later")
            })
        })
        .await;
        assert_eq!(started(&history), ["skill", "later"]);
        assert_eq!(invoked(&history), ["held"]);
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Interrupted)]
        );
        // The skill's own turn is an interrupted turn like any other and is not reported twice.
        assert_eq!(
            notices(&history, "was interrupted when the daemon"),
            Vec::<&str>::new()
        );
        assert_eq!(
            history
                .iter()
                .filter(
                    |event| matches!(&event.kind, SessionEventKind::UserMessage { text, .. }
                    if text == "input skill")
                )
                .count(),
            1
        );
        state.request_shutdown();
    });
}

#[test]
fn repeated_dispatch_of_queued_work_runs_it_once() {
    daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        let session_id = stored.session_id;
        stored.accept(&state, "skill", Some(skill("once"))).await;
        let handle = live_submission_runtime(&state, session_id).await;
        for _ in 0..3 {
            let ownership = state
                .sessions
                .acquire_session_ownership(
                    session_id,
                    bcode_session::SessionOwnershipKind::QueuedCommand,
                )
                .await
                .unwrap();
            wake_pending_submission(&handle, SubmissionId("skill".into()), None, ownership).await;
        }
        wait_for_terminals(&state, session_id, 1).await;
        // A message behind the repeated hints shows that they were all consumed.
        stored.accept(&state, "after", None).await;
        let history = wait_for_terminals(&state, session_id, 2).await;
        assert_eq!(started(&history), ["skill", "after"]);
        assert_eq!(invoked(&history), ["once"]);
        state.request_shutdown();
    });
}

/// A daemon with a session whose first turn is a skill held open.
struct Live {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    session_id: SessionId,
    client: ClientId,
}

impl Live {
    async fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let hold = root.path().join("hold");
        std::fs::write(&hold, b"").unwrap();
        write_skill(root.path());
        let sessions = SessionManager::persistent(root.path().join("sessions")).unwrap();
        let session_id = sessions
            .create_session(None, root.path().to_owned())
            .await
            .unwrap()
            .id;
        // Something for a compaction to reduce.
        for kind in [
            user_message(ClientId::new(), "history"),
            SessionEventKind::AssistantMessage {
                text: "observed evidence ".repeat(400),
            },
        ] {
            sessions.append_event(session_id, kind).await.unwrap();
        }
        let mut state = daemon_state(sessions);
        // A compaction asks the provider, and is held like any turn.
        state.startup_config.model.compaction.keep_recent_tokens = 1;
        state.startup_config.model.compaction.backend = bcode_config::CompactionBackend::Local;
        state
            .selected_provider_context
            .settings
            .insert("fake_turn_hold_file".to_owned(), hold.display().to_string());
        state.session_model_selections.lock().await.insert(
            session_id,
            crate::SessionModelSelection {
                provider_plugin_id: Some("bcode.fake-provider".to_owned()),
                model_id: Some("fake-echo".to_owned()),
                provider_context: state.selected_provider_context.clone(),
                ..crate::SessionModelSelection::default()
            },
        );
        let live = Self {
            root,
            state: Arc::new(state),
            session_id,
            client: ClientId::new(),
        };
        assert!(!live.skill("first").await.queued);
        history_until(&live.state, session_id, "the first turn runs", |history| {
            history
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
        })
        .await;
        live
    }

    async fn skill(&self, arguments: &str) -> crate::MessageQueueStatus {
        Box::pin(session_operations::invoke_skill(
            &self.state,
            self.client,
            self.session_id,
            SkillId::new("queued-skill"),
            arguments.to_owned(),
            format!("/skill queued-skill {arguments}"),
            TurnExecutionOptions::default(),
        ))
        .await
        .unwrap_or_else(|_| panic!("the skill is accepted"))
    }

    async fn compact(
        &self,
    ) -> tokio::sync::oneshot::Receiver<Result<String, crate::CompactionError>> {
        Box::pin(session_operations::compact(
            &self.state,
            self.client,
            self.session_id,
        ))
        .await
        .unwrap()
    }

    async fn message(&self, id: &str) {
        Box::pin(crate::enqueue_prompt_submission(
            &self.state,
            self.session_id,
            self.client,
            SubmissionId(id.into()),
            format!("message {id}"),
            SubmissionPlacement::FollowUp,
            false,
            TurnAdmissionMetadata::default(),
        ))
        .await
        .unwrap();
    }

    async fn cancel(&self, turn_id: &str) -> bool {
        Box::pin(session_operations::cancel_turn(
            &self.state,
            self.session_id,
            false,
            self.client,
            Some(turn_id.to_owned()),
        ))
        .await
        .unwrap()
    }

    async fn wait_for_compaction(&self) {
        let handle = live_submission_runtime(&self.state, self.session_id).await;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !handle
                .current_turn
                .lock()
                .await
                .as_ref()
                .is_some_and(|turn| turn.kind == crate::RuntimeOperationKind::ManualCompaction)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the compaction runs");
    }

    async fn pending(&self) -> Vec<bcode_session_models::SubmissionRecord> {
        self.state
            .sessions
            .pending_submissions(self.session_id, None, 16)
            .await
            .unwrap()
    }
}

#[test]
fn a_skill_queued_during_a_turn_runs_before_the_message_queued_after_it() {
    daemon_life(async {
        let live = Box::pin(Live::start()).await;
        let status = live.skill("review").await;
        assert!(status.queued);
        assert_eq!(status.queue_position, Some(1));
        live.message("commit").await;
        let compacted = live.compact().await;
        live.message("push").await;
        assert_eq!(
            live.pending()
                .await
                .iter()
                .map(|record| record.submission.text.as_str())
                .collect::<Vec<_>>(),
            [
                "/skill queued-skill review",
                "message commit",
                "/compact",
                "message push"
            ]
        );
        std::fs::remove_file(live.root.path().join("hold")).unwrap();
        let _result = compacted
            .await
            .expect("the requester hears of its compaction");
        let history = wait_for_terminals(&live.state, live.session_id, 4).await;
        let work = history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::WorkSubmissionChanged {
                    submission_id,
                    change,
                } => match change.as_ref() {
                    WorkSubmissionChange::Accepted { submission } => {
                        Some((submission_id.0.as_str(), submission.text.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            started(&history)
                .into_iter()
                .map(|id| work.get(id).copied().unwrap_or(id))
                .collect::<Vec<_>>(),
            [
                "/skill queued-skill first",
                "/skill queued-skill review",
                "commit",
                "/compact",
                "push"
            ]
        );
        live.state.request_shutdown();
        drop(live);
    });
}

#[test]
fn queued_work_is_cancelled_one_by_one_and_cleared_with_the_messages() {
    daemon_life(async {
        let live = Box::pin(Live::start()).await;
        live.skill("one").await;
        let one = live.compact().await;
        live.message("message").await;
        live.skill("two").await;
        let two = live.compact().await;
        let pending = live.pending().await;
        assert_eq!(pending.len(), 5);

        for (index, record) in pending[..2].iter().enumerate() {
            for duplicate in [false, true] {
                let result = submission_recovery::cancel(
                    &live.state,
                    live.session_id,
                    record.receipt.submission_id.clone(),
                    record.receipt.accepted_event_sequence,
                    format!("cancel-{index}"),
                )
                .await
                .unwrap();
                assert_eq!(result.duplicate, duplicate);
                assert!(matches!(
                    result.record.status,
                    SubmissionStatus::Cancelled { .. }
                ));
            }
        }
        assert!(matches!(
            one.await,
            Ok(Err(crate::CompactionError::Cancelled))
        ));
        assert_eq!(live.pending().await.len(), 3);

        // Its turn can be cancelled by id while it waits, as that of a message can.
        live.skill("three").await;
        let third = live.pending().await.pop().unwrap();
        assert!(
            Box::pin(session_operations::cancel_turn(
                &live.state,
                live.session_id,
                false,
                live.client,
                Some(third.submission.target.turn_id().0.clone()),
            ))
            .await
            .unwrap()
        );
        assert_eq!(live.pending().await, pending[2..]);

        assert!(
            Box::pin(session_operations::cancel_turn(
                &live.state,
                live.session_id,
                true,
                live.client,
                None,
            ))
            .await
            .unwrap()
        );
        assert!(matches!(
            two.await,
            Ok(Err(crate::CompactionError::Cancelled))
        ));
        let history = history_until(
            &live.state,
            live.session_id,
            "the queue is cleared",
            |all| !notices(all, "Cancelled the active turn and cleared").is_empty(),
        )
        .await;
        assert_eq!(started(&history).len(), 1);
        assert_eq!(invoked(&history), ["first"]);
        assert_eq!(live.pending().await, Vec::new());
        for record in pending {
            let record = live
                .state
                .sessions
                .submission(live.session_id, record.receipt.submission_id)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(record.status, SubmissionStatus::Cancelled { .. }));
        }
        live.state.request_shutdown();
        drop(live);
    });
}

/// Start `id` as a daemon does, without running it.
async fn start_only(state: &ServerState, session_id: SessionId, id: &str) {
    state
        .sessions
        .activate_submission(session_id, SubmissionId(id.into()))
        .await
        .unwrap();
}

async fn append(state: &ServerState, session_id: SessionId, kind: SessionEventKind) -> u64 {
    state
        .sessions
        .append_event(session_id, kind)
        .await
        .unwrap()
        .sequence
}

fn user_message(client_id: ClientId, text: &str) -> SessionEventKind {
    SessionEventKind::UserMessage {
        client_id,
        text: text.to_owned(),
        admission: TurnAdmissionMetadata::default(),
    }
}

async fn recover(state: &Arc<ServerState>, session_id: SessionId) {
    Box::pin(crate::recover_abandoned_session_runtime_work_best_effort(
        state, session_id,
    ))
    .await;
}

/// How far a queued skill got before its daemon was lost.
#[derive(Clone, Copy, Debug)]
enum LostAt {
    Invoked,
    /// After the skill was invoked, and with a message in the history that is not the skill's.
    InvokedWithOtherMessage,
    OwnMessage,
}

#[test]
fn a_skill_lost_before_its_turn_began_is_reported_whatever_it_had_recorded() {
    for at in [
        LostAt::Invoked,
        LostAt::InvokedWithOtherMessage,
        LostAt::OwnMessage,
    ] {
        let stored = daemon_life(async move {
            let stored = stored().await;
            let state = stored.daemon();
            let session_id = stored.session_id;
            stored.accept(&state, "skill", Some(skill("lost"))).await;
            stored.accept(&state, "later", None).await;
            start_only(&state, session_id, "skill").await;
            append(
                &state,
                session_id,
                SessionEventKind::SkillInvoked {
                    skill_id: SkillId::new("queued-skill"),
                    arguments: "lost".to_owned(),
                    source: None,
                    invoked_at_ms: 1,
                },
            )
            .await;
            match at {
                LostAt::Invoked => {}
                LostAt::InvokedWithOtherMessage => {
                    let other = user_message(ClientId::new(), "something else");
                    let sequence = append(&state, session_id, other).await;
                    append(
                        &state,
                        session_id,
                        SessionEventKind::ModelTurnStarted {
                            turn_id: format!("{session_id}-{sequence}"),
                        },
                    )
                    .await;
                }
                LostAt::OwnMessage => {
                    let record = state
                        .sessions
                        .submission(session_id, SubmissionId("skill".into()))
                        .await
                        .unwrap()
                        .unwrap();
                    let own = user_message(record.submission.client_id, "input skill");
                    append(&state, session_id, own).await;
                }
            }
            drop(state);
            stored
        });
        daemon_life(async move {
            let state = stored.daemon();
            let session_id = stored.session_id;
            recover(&state, session_id).await;
            let history = history_until(&state, session_id, "the later message ran", |history| {
                turn_ended(history, "turn-later")
            })
            .await;
            assert_eq!(
                outcomes(&history),
                [("skill", WorkSubmissionOutcome::Interrupted)],
                "{at:?}"
            );
            assert_eq!(invoked(&history), ["lost"], "{at:?}");
            assert_eq!(
                notices(&history, "input skill was interrupted when the daemon").len(),
                1,
                "{at:?}"
            );
            state.request_shutdown();
        });
    }
}

fn turn_ended(history: &[SessionEvent], turn: &str) -> bool {
    history.iter().any(|event| {
        matches!(&event.kind, SessionEventKind::ModelTurnFinished { turn_id, .. } if turn_id == turn)
    })
}

/// The turn a skill runs has no stored execution recipe to retry with, so it must end.
#[test]
fn a_daemon_lost_while_a_skills_turn_waited_to_retry_leaves_no_open_turn() {
    let stored = daemon_life(async {
        let stored = stored().await;
        std::fs::write(stored.hold(), b"").unwrap();
        let state = stored.daemon();
        let session_id = stored.session_id;
        stored.accept(&state, "skill", Some(skill("held"))).await;
        stored.accept(&state, "later", None).await;
        let _handle = live_submission_runtime(&state, session_id).await;
        let history = history_until(&state, session_id, "the skill's turn runs", |history| {
            history
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
        })
        .await;
        // As the turn records before it waits to ask the provider again.
        let message = history
            .iter()
            .find(|event| matches!(event.kind, SessionEventKind::UserMessage { .. }))
            .unwrap();
        let checkpoint = crate::provider_retry_recovery::compaction_checkpoint(
            message.sequence,
            (
                &crate::ModelTurnRecoveryState::default(),
                &crate::ModelTurnRoundState::new(None),
                0,
                0,
            ),
        )
        .unwrap();
        crate::provider_retry_recovery::persist(
            &state,
            session_id,
            &crate::execution_turn_id(message),
            Some(&checkpoint),
        )
        .await
        .unwrap();
        drop(state);
        stored
    });
    std::fs::remove_file(stored.hold()).unwrap();
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        recover(&state, session_id).await;
        let history = history_until(&state, session_id, "the later message ran", |history| {
            turn_ended(history, "turn-later")
        })
        .await;
        let turn = history
            .iter()
            .find_map(|event| match &event.kind {
                SessionEventKind::ModelTurnStarted { turn_id } => Some(turn_id.clone()),
                _ => None,
            })
            .unwrap();
        assert!(turn_ended(&history, &turn), "{history:#?}");
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Interrupted)]
        );
        assert_eq!(
            notices(&history, "was interrupted when the daemon"),
            Vec::<&str>::new()
        );
        assert_eq!(
            state
                .sessions
                .active_runtime_work(session_id)
                .await
                .unwrap(),
            Vec::new()
        );
        state.request_shutdown();
    });
}

#[test]
fn a_skills_preferred_model_does_not_replace_the_users_choice_after_a_restart() {
    let stored = daemon_life(async {
        let stored = stored().await;
        std::fs::write(
            stored
                .directory
                .path()
                .join(".bcode/skills/queued-skill/SKILL.md"),
            "---\nid: queued-skill\nname: Queued Skill\ndescription: Fixture\npreferred_model: fake-tool-artifact-references\n---\nAnswer.",
        )
        .unwrap();
        let state = stored.daemon();
        state
            .sessions
            .append_model_changed(
                stored.session_id,
                "bcode.fake-provider".to_owned(),
                "fake-echo".to_owned(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .unwrap();
        stored.accept(&state, "skill", Some(skill("review"))).await;
        drop(state);
        stored
    });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        let _handle = live_submission_runtime(&state, session_id).await;
        let history = history_until(&state, session_id, "the skill ran", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Ended)],
            "{history:#?}"
        );
        let models = history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::ModelChanged {
                    model,
                    selection_source,
                    ..
                } => Some((model.as_str(), *selection_source)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            models,
            [(
                "fake-echo",
                bcode_session_models::ModelSelectionSource::UserExplicit
            )]
        );
        state.request_shutdown();
    });
}

// The hold file keeps the turns of this model open, but not those of the cache models.
const SKILL_MODEL: &str = "fake-echo";
const CHOSEN_MODEL: &str = "fake-cache-prefix";
const OTHER_MODEL: &str = "fake-cache-explicit";

/// A daemon in the turn of a queued skill that requires [`SKILL_MODEL`], held open. The user chose
/// [`CHOSEN_MODEL`] before.
async fn running_skill_with_model() -> (Stored, Arc<ServerState>) {
    running_skill_for_client(SKILL_MODEL).await
}

/// As [`running_skill_with_model`], with `default` as the default model that the user's client
/// configures.
async fn running_skill_for_client(default: &str) -> (Stored, Arc<ServerState>) {
    let stored = stored().await;
    std::fs::write(stored.hold(), b"").unwrap();
    std::fs::write(
        stored
            .directory
            .path()
            .join(".bcode/skills/queued-skill/SKILL.md"),
        format!(
            "---\nid: queued-skill\nname: Queued Skill\ndescription: Fixture\nrequired_model: {SKILL_MODEL}\n---\nAnswer."
        ),
    )
    .unwrap();
    let state = stored.daemon();
    let session_id = stored.session_id;
    let runtime = stored.runtime_with_default(default);
    state
        .set_session_config_from_runtime_context(session_id, Some(&runtime))
        .await;
    choose(&state, session_id, CHOSEN_MODEL).await;
    let agent = crate::session_agent_selection(&state, session_id).await;
    stored
        .accept_with(&state, "skill", Some(skill("review")), |submission| {
            submission.admission.execution.agent_profile = Some(agent);
        })
        .await;
    let _handle = live_submission_runtime(&state, session_id).await;
    history_until(&state, session_id, "the skill's turn runs", |history| {
        history
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
    })
    .await;
    assert_eq!(model(&state, session_id).await, SKILL_MODEL);
    assert_eq!(
        crate::skill_models::governing_skill(&state, session_id).await,
        Some(SkillId::new("queued-skill"))
    );
    (stored, state)
}

async fn choose(state: &ServerState, session_id: SessionId, model: &str) {
    session_operations::set_model(
        state,
        session_id,
        Some("bcode.fake-provider".to_owned()),
        model.to_owned(),
        None,
    )
    .await
    .unwrap();
}

async fn model(state: &ServerState, session_id: SessionId) -> String {
    crate::session_model_selection(state, session_id)
        .await
        .model_id
        .unwrap()
}

/// The model of what the user sends now.
async fn accepted_model(state: &ServerState, session_id: SessionId) -> String {
    Box::pin(crate::admission_model_selection(
        state,
        session_id,
        None,
        &TurnExecutionOptions::default(),
    ))
    .await
    .model_id
    .unwrap()
}

#[test]
fn a_queued_skill_gives_back_the_model_that_the_user_chose_last() {
    for change in [false, true] {
        daemon_life(async move {
            let (stored, state) = running_skill_with_model().await;
            let session_id = stored.session_id;
            // A message sent meanwhile runs after the skill, so not on its model.
            assert_eq!(accepted_model(&state, session_id).await, CHOSEN_MODEL);
            let expected = if change { OTHER_MODEL } else { CHOSEN_MODEL };
            if change {
                choose(&state, session_id, expected).await;
                assert_eq!(accepted_model(&state, session_id).await, expected);
            }
            std::fs::remove_file(stored.hold()).unwrap();
            let history = history_until(&state, session_id, "the skill ended", |history| {
                !outcomes(history).is_empty()
            })
            .await;
            assert_eq!(
                outcomes(&history),
                [("skill", WorkSubmissionOutcome::Ended)],
                "{history:#?}"
            );
            assert_eq!(model(&state, session_id).await, expected);
            assert_eq!(
                stored_choice(&state, session_id).await,
                (expected.to_owned(), true)
            );
            state.request_shutdown();
        });
    }
}

/// The model in the session's stored state, and whether it is there as the user's choice.
async fn stored_choice(state: &ServerState, session_id: SessionId) -> (String, bool) {
    let stored = state
        .sessions
        .current_runtime_selection(session_id)
        .await
        .unwrap();
    (
        stored.model_id.unwrap(),
        stored.model_selection_source.is_sticky(),
    )
}

#[test]
fn a_skill_lost_with_its_daemon_gives_the_model_back() {
    let stored = daemon_life(async { running_skill_with_model().await.0 });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        assert_eq!(
            stored_choice(&state, session_id).await,
            (SKILL_MODEL.to_owned(), false)
        );
        recover(&state, session_id).await;
        assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);
        assert_eq!(
            stored_choice(&state, session_id).await,
            (CHOSEN_MODEL.to_owned(), true)
        );
        state.request_shutdown();
    });
}

fn model_changes(history: &[SessionEvent]) -> usize {
    history
        .iter()
        .filter(|event| matches!(event.kind, SessionEventKind::ModelChanged { .. }))
        .count()
}

fn turn_outcome(history: &[SessionEvent], turn: &str) -> Option<ModelTurnOutcome> {
    history.iter().find_map(|event| match &event.kind {
        SessionEventKind::ModelTurnFinished {
            turn_id, outcome, ..
        } if turn_id == turn => Some(*outcome),
        _ => None,
    })
}

/// A message whose turn waits for permission on the model of the active skill `queued-skill`, left
/// by a lost daemon. The user chose [`CHOSEN_MODEL`] before. With `ended`, the skill was ended
/// while the turn was open.
// The daemon is used until the end, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
async fn message_waiting_on_a_skills_model(ended: bool) -> (Stored, String) {
    let stored = stored().await;
    std::fs::write(
        stored
            .directory
            .path()
            .join(".bcode/skills/queued-skill/SKILL.md"),
        format!(
            "---\nid: queued-skill\nname: Queued Skill\nrequired_model: {SKILL_MODEL}\n---\nAnswer."
        ),
    )
    .unwrap();
    let state = stored.daemon();
    let session_id = stored.session_id;
    choose(&state, session_id, CHOSEN_MODEL).await;
    let skill_id = SkillId::new("queued-skill");
    session_operations::activate_skill(&state, session_id, skill_id.clone())
        .await
        .unwrap();
    // Recovery finds the turn by the sequence it was accepted at.
    let generation = state
        .sessions
        .current_session_generation(session_id)
        .await
        .unwrap();
    let turn = format!("{session_id}-{}", generation + 1);
    stored
        .accept_with(&state, "asks", None, |submission| {
            submission.target = SubmissionTarget::OwnTurn {
                turn_id: TurnId(turn.clone()),
            };
        })
        .await;
    state
        .sessions
        .activate_submission(session_id, SubmissionId("asks".into()))
        .await
        .unwrap();
    for kind in [
        SessionEventKind::RuntimeWorkStarted {
            work_id: bcode_session_models::WorkId::new(format!("model_{turn}")),
            kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
            label: format!("model turn {turn}"),
            parent_work_id: None,
            started_at_ms: Some(1),
            cancellable: true,
            tool_call_id: None,
            plugin_id: None,
            service_interface: None,
            operation: None,
        },
        SessionEventKind::PositionedToolCallRequested {
            turn_id: turn.clone(),
            output_position: bcode_session_models::TurnOutputPosition::new(0),
            tool_call_id: "call".into(),
            producer_plugin_id: Some("example".into()),
            tool_name: "example.write".into(),
            arguments_json: "{}".into(),
            working_directory: Some(stored.directory.path().to_owned()),
        },
    ] {
        append(&state, session_id, kind).await;
    }
    let request = SessionEventKind::PermissionRequested {
        permission_id: "permission".into(),
        tool_call_id: "call".into(),
        producer_plugin_id: Some("example".into()),
        tool_name: "example.write".into(),
        arguments_json: "{}".into(),
        batch: None,
        policy_source: None,
        policy_reason: None,
        owner: None,
    };
    state
        .sessions
        .append_permission_requested(session_id, request)
        .await
        .unwrap();
    if ended {
        session_operations::deactivate_skill(&state, session_id, skill_id)
            .await
            .unwrap();
    }
    (stored, turn)
}

#[test]
fn a_waiting_turn_goes_on_although_its_skill_ended() {
    for ended_before in [false, true] {
        let (stored, turn) = daemon_life(Box::pin(message_waiting_on_a_skills_model(ended_before)));
        daemon_life(async move {
            let state = stored.daemon();
            let session_id = stored.session_id;
            let before = model_changes(&state.sessions.session_history(session_id).await.unwrap());
            // Attaching does this each time.
            recover(&state, session_id).await;
            if !ended_before {
                session_operations::deactivate_skill(
                    &state,
                    session_id,
                    SkillId::new("queued-skill"),
                )
                .await
                .unwrap();
            }
            recover(&state, session_id).await;
            let history = state.sessions.session_history(session_id).await.unwrap();
            assert_eq!(model_changes(&history), before, "the turn is still open");
            // What is sent now, and what the user sees, does not wait for that.
            assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);
            assert_eq!(accepted_model(&state, session_id).await, CHOSEN_MODEL);
            assert!(
                crate::interaction_operations::resolve_permission(
                    &state,
                    "permission",
                    true,
                    false
                )
                .await
            );
            let history = history_until(&state, session_id, "the model is back", |history| {
                turn_outcome(history, &turn).is_some() && model_changes(history) > before
            })
            .await;
            assert_eq!(
                turn_outcome(&history, &turn),
                Some(ModelTurnOutcome::Completed),
                "{history:#?}"
            );
            assert_eq!(model_changes(&history), before + 1);
            assert_eq!(
                stored_choice(&state, session_id).await,
                (CHOSEN_MODEL.to_owned(), true)
            );
            state.request_shutdown();
        });
    }
}

#[test]
fn a_cancelled_skill_turn_gives_the_model_back() {
    daemon_life(async {
        let (stored, state) = running_skill_with_model().await;
        let session_id = stored.session_id;
        let cancelled = Box::pin(session_operations::cancel_turn(
            &state,
            session_id,
            false,
            ClientId::new(),
            None,
        ))
        .await;
        assert!(cancelled.unwrap());
        history_until(&state, session_id, "the skill ended", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);
        assert_eq!(
            stored_choice(&state, session_id).await,
            (CHOSEN_MODEL.to_owned(), true)
        );
        state.request_shutdown();
    });
}

#[test]
fn a_fork_taken_during_a_skills_turn_is_on_the_users_model() {
    daemon_life(async {
        let (stored, state) = running_skill_with_model().await;
        let source = state
            .sessions
            .session_derivation_snapshot(stored.session_id)
            .await
            .unwrap();
        let operation_id = bcode_session_models::SessionDerivationOperationId::new();
        let request = bcode_session_models::SessionDerivationRequest {
            version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id,
            idempotency_key: operation_id.to_string(),
            cutoff_sequence: source.latest_sequence,
            source,
            source_policy: bcode_session_models::SessionDerivationSourcePolicy::StablePrefix,
            destination_working_directory: None,
            destination_name: None,
            initial_draft: None,
            lineage: bcode_session_models::SessionDerivationLineage {
                producer: "bcode.test".into(),
                operation_kind: "bcode.test/fork".into(),
                selected_source_sequence: None,
            },
        };
        let outcome = session_operations::derive(&state, request).await.unwrap();
        let bcode_session_models::SessionDerivationTerminalOutcome::Succeeded { session: fork } =
            outcome
        else {
            panic!("the fork failed: {outcome:?}");
        };
        assert_eq!(model(&state, fork.id).await, CHOSEN_MODEL);
        assert_eq!(
            crate::skill_models::governing_skill(&state, fork.id).await,
            None
        );
        assert_eq!(model(&state, stored.session_id).await, SKILL_MODEL);
        std::fs::remove_file(stored.hold()).unwrap();
        state.request_shutdown();
    });
}

#[test]
fn a_message_queued_during_a_skills_turn_runs_on_the_users_model() {
    // Execution settings are stored only with a message on the client's configured default model.
    // Without them the message runs too, unless the user chose another model since.
    for (described, chosen_again) in [(true, false), (false, false), (false, true)] {
        daemon_life(async move {
            let default = if described { CHOSEN_MODEL } else { SKILL_MODEL };
            let (stored, state) = running_skill_for_client(default).await;
            let session_id = stored.session_id;
            // The choice is set again after each of the two skills.
            stored.accept(&state, "second", Some(skill("review"))).await;
            let record = send(
                &stored,
                &state,
                default,
                "later",
                SubmissionPlacement::FollowUp,
            )
            .await;
            assert_eq!(
                record
                    .effective_execution_descriptor()
                    .map(|descriptor| descriptor.model.as_str()),
                described.then_some(CHOSEN_MODEL)
            );
            let turn = record.submission.target.turn_id().0.clone();
            if chosen_again {
                choose(&state, session_id, OTHER_MODEL).await;
            }
            std::fs::remove_file(stored.hold()).unwrap();
            let history = history_until(&state, session_id, "the message ended", |history| {
                turn_outcome(history, &turn).is_some()
            })
            .await;
            assert_eq!(outcomes(&history).len(), 2, "the skills ended before it");
            assert_eq!(
                turn_outcome(&history, &turn),
                Some(if chosen_again {
                    ModelTurnOutcome::ProviderUnavailable
                } else {
                    ModelTurnOutcome::Completed
                }),
                "{history:#?}"
            );
            assert_eq!(
                model(&state, session_id).await,
                if chosen_again {
                    OTHER_MODEL
                } else {
                    CHOSEN_MODEL
                }
            );
            state.request_shutdown();
        });
    }
}

/// Send `text` as a client whose configured default model is `default`.
async fn send(
    stored: &Stored,
    state: &Arc<ServerState>,
    default: &str,
    text: &str,
    placement: SubmissionPlacement,
) -> bcode_session_models::SubmissionRecord {
    let client = ClientId::new();
    state
        .set_client_runtime_context(client, Some(stored.runtime_with_default(default)))
        .await;
    let id = SubmissionId(text.into());
    Box::pin(crate::enqueue_prompt_submission(
        state,
        stored.session_id,
        client,
        id.clone(),
        text.into(),
        placement,
        false,
        TurnAdmissionMetadata::default(),
    ))
    .await
    .unwrap();
    state
        .sessions
        .submission(stored.session_id, id)
        .await
        .unwrap()
        .unwrap()
}

#[test]
fn a_running_skill_turn_on_its_own_model_is_steered() {
    daemon_life(async {
        let (stored, state) = running_skill_for_client(CHOSEN_MODEL).await;
        let session_id = stored.session_id;
        let record = send(
            &stored,
            &state,
            CHOSEN_MODEL,
            "steer",
            SubmissionPlacement::Steer,
        )
        .await;
        assert_eq!(record.submission.steering_refusal, None);
        let SubmissionTarget::Steering { turn_id } = &record.submission.target else {
            panic!("not steering: {:?}", record.submission.target);
        };
        // Should the turn end first, it runs on the user's model.
        assert_eq!(
            record.effective_execution_descriptor().unwrap().model,
            CHOSEN_MODEL
        );
        std::fs::remove_file(stored.hold()).unwrap();
        let history = history_until(&state, session_id, "the skill ended", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        assert!(
            history.iter().any(|event| matches!(
                &event.kind,
                SessionEventKind::SubmissionActivated { submission_id, turn_id: joined, .. }
                    if submission_id.0 == "steer" && joined == turn_id
            )),
            "{history:#?}"
        );
        assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);
        state.request_shutdown();
    });
}

#[test]
fn a_message_queued_after_its_skill_was_ended_in_an_open_turn_runs() {
    daemon_life(async {
        let (stored, state) = running_skill_with_model().await;
        let session_id = stored.session_id;
        std::fs::remove_file(stored.hold()).unwrap();
        history_until(&state, session_id, "the skill ended", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        std::fs::write(stored.hold(), b"").unwrap();
        let skill_id = SkillId::new("queued-skill");
        session_operations::activate_skill(&state, session_id, skill_id.clone())
            .await
            .unwrap();
        let follow_up = SubmissionPlacement::FollowUp;
        let open = send(&stored, &state, SKILL_MODEL, "open", follow_up).await;
        let open = open.submission.target.turn_id().0.clone();
        history_until(&state, session_id, "the turn is open", |history| {
            history.iter().any(|event| {
                matches!(&event.kind, SessionEventKind::ModelTurnStarted { turn_id, .. } if *turn_id == open)
            })
        })
        .await;
        session_operations::deactivate_skill(&state, session_id, skill_id)
            .await
            .unwrap();
        let later = send(&stored, &state, SKILL_MODEL, "later", follow_up).await;
        assert!(later.effective_execution_descriptor().is_none());
        let later = later.submission.target.turn_id().0.clone();
        std::fs::remove_file(stored.hold()).unwrap();
        let history = history_until(&state, session_id, "the message ended", |history| {
            turn_outcome(history, &later).is_some()
        })
        .await;
        for turn in [&open, &later] {
            assert_eq!(
                turn_outcome(&history, turn),
                Some(ModelTurnOutcome::Completed),
                "{history:#?}"
            );
        }
        assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);
        state.request_shutdown();
    });
}

/// Let `to` own the session once `from` has released it.
pub async fn take_over(
    from: &SessionManager,
    to: &SessionManager,
    session: SessionId,
) -> bcode_session::SessionOwnershipGuard {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let _ = from.release_idle_session_resources(session).await;
            if let Ok(owned) = to
                .acquire_session_ownership(
                    session,
                    bcode_session::SessionOwnershipKind::QueuedCommand,
                )
                .await
            {
                return owned;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the session is released")
}

// The daemons are used until the end, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
#[test]
fn a_skill_whose_end_cannot_be_saved_does_not_keep_its_model() {
    daemon_life(async {
        let stored = stored().await;
        let session_id = stored.session_id;
        write_skill(stored.directory.path());
        let state = stored.named_daemon("observer");
        choose(&state, session_id, CHOSEN_MODEL).await;
        let skill_id = SkillId::new("queued-skill");
        let request = bcode_skill_models::SkillModelRequest {
            provider: None,
            model: SKILL_MODEL.to_owned(),
            thinking_effort: None,
        };
        std::fs::write(
            stored
                .directory
                .path()
                .join(".bcode/skills/queued-skill/SKILL.md"),
            format!("---\nid: queued-skill\nrequired_model: {SKILL_MODEL}\n---\nAnswer."),
        )
        .unwrap();
        state.session_skills.lock().await.clear();
        let under_way = state.skills_under_way.begin(session_id, &skill_id);
        crate::skill_models::apply(
            &state,
            session_id,
            &skill_id,
            ("bcode.fake-provider".to_owned(), SKILL_MODEL.to_owned()),
            &request,
            true,
        )
        .await
        .unwrap();
        assert_eq!(model(&state, session_id).await, SKILL_MODEL);
        let owner = stored.named_daemon("owner");
        let held = take_over(&state.sessions, &owner.sessions, session_id).await;
        crate::skill_models::end_turn(&state, session_id, &skill_id, under_way).await;
        drop(held);
        drop(take_over(&owner.sessions, &state.sessions, session_id).await);
        assert_eq!(
            stored_choice(&state, session_id).await,
            (SKILL_MODEL.to_owned(), false)
        );
        assert_eq!(model(&state, session_id).await, CHOSEN_MODEL);

        recover(&state, session_id).await;
        assert_eq!(
            stored_choice(&state, session_id).await,
            (CHOSEN_MODEL.to_owned(), true)
        );
        state.request_shutdown();
        owner.request_shutdown();
    });
}

#[test]
fn another_live_daemon_does_not_end_running_work() {
    daemon_life(async {
        let stored = stored().await;
        std::fs::write(stored.hold(), b"").unwrap();
        let owner = stored.named_daemon("owner");
        let session_id = stored.session_id;
        stored.accept(&owner, "skill", Some(skill("held"))).await;
        let _handle = live_submission_runtime(&owner, session_id).await;
        history_until(&owner, session_id, "the skill's turn runs", |history| {
            history
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
        })
        .await;

        let observer = stored.named_daemon("observer");
        recover(&observer, session_id).await;
        let _handle = live_submission_runtime(&observer, session_id).await;
        let refused = crate::work_submissions::settle_started(
            &observer,
            session_id,
            &crate::work_submissions::UnrecordedWork::new(),
        )
        .await
        .unwrap_err();
        // Only the owner of the session may end its work.
        assert_eq!(
            refused.observation_category(),
            "lease_unavailable",
            "{refused:?}"
        );
        // Its own actor tries as well.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let history = owner.sessions.session_history(session_id).await.unwrap();
        assert_eq!(outcomes(&history), []);

        std::fs::remove_file(stored.hold()).unwrap();
        let history = history_until(&owner, session_id, "the skill ended", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Ended)]
        );
        assert_eq!(notices(&history, "was interrupted"), Vec::<&str>::new());
        observer.request_shutdown();
        drop(observer);
        owner.request_shutdown();
    });
}

/// A daemon that was refused the start did not start the work itself.
#[test]
fn work_that_another_daemon_started_and_lost_is_reported_as_interrupted() {
    daemon_life(async {
        let stored = stored().await;
        let session_id = stored.session_id;
        let owner = stored.named_daemon("owner");
        stored.accept(&owner, "skill", Some(skill("lost"))).await;
        let ownership = owner
            .sessions
            .acquire_session_ownership(
                session_id,
                bcode_session::SessionOwnershipKind::QueuedCommand,
            )
            .await
            .unwrap();

        let observer = stored.named_daemon("observer");
        let id = SubmissionId("skill".into());
        let refused = observer
            .sessions
            .activate_submission(session_id, id.clone())
            .await
            .unwrap_err();
        let mut unrecorded = crate::work_submissions::UnrecordedWork::new();
        crate::work_submissions::start_failed(&mut unrecorded, id, &refused);

        start_only(&owner, session_id, "skill").await;
        drop(ownership);
        owner
            .sessions
            .release_idle_session_resources(session_id)
            .await
            .unwrap();
        drop(owner);
        crate::work_submissions::settle_started(&observer, session_id, &unrecorded)
            .await
            .unwrap();
        let history = observer.sessions.session_history(session_id).await.unwrap();
        drop(observer);
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Interrupted)]
        );
        assert_eq!(notices(&history, "was interrupted").len(), 1);
        assert_eq!(
            notices(&history, "could not be started"),
            Vec::<&str>::new()
        );
    });
}

#[test]
fn work_without_an_execution_recipe_waits_after_a_restart_until_it_is_resumed() {
    let stored = daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        stored
            .accept_with(&state, "skill", Some(skill("review")), |submission| {
                submission.execution_descriptor = None;
            })
            .await;
        drop(state);
        stored
    });
    daemon_life(async move {
        let state = stored.daemon();
        let session_id = stored.session_id;
        let client = ClientId::new();
        state
            .set_client_runtime_context(client, Some(stored.runtime.clone()))
            .await;
        let _handle = live_submission_runtime(&state, session_id).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let history = state.sessions.session_history(session_id).await.unwrap();
        assert_eq!(started(&history), Vec::<&str>::new());
        let waiting = submission_recovery::status(&state, session_id)
            .await
            .unwrap();
        assert_eq!(
            waiting.blocker,
            Some(bcode_session_models::SubmissionQueueBlocker::MissingContext)
        );
        let oldest = waiting.oldest.unwrap();
        let confirmation = submission_recovery::prepare(
            &state,
            session_id,
            client,
            oldest.receipt.submission_id,
            oldest.receipt.accepted_event_sequence,
        )
        .await
        .unwrap();
        for duplicate in [false, true] {
            let resumed = submission_recovery::resume(
                &state,
                session_id,
                client,
                confirmation.clone(),
                "resume".to_owned(),
            )
            .await
            .unwrap();
            assert_eq!(resumed.duplicate, duplicate);
        }
        let history = history_until(&state, session_id, "the skill ran", |history| {
            !outcomes(history).is_empty()
        })
        .await;
        assert_eq!(started(&history), ["skill"]);
        assert_eq!(invoked(&history), ["review"]);
        assert_eq!(
            outcomes(&history),
            [("skill", WorkSubmissionOutcome::Ended)]
        );
        state.request_shutdown();
    });
}

/// What was accepted in permission bypass and never started keeps it, message and skill alike.
#[test]
fn a_skill_keeps_bypass_across_a_restart_exactly_as_a_message_does() {
    use bcode_session_models::TurnPermissionMode;
    let mut modes = Vec::new();
    for work in [None, Some(skill("review"))] {
        let stored = daemon_life(async move {
            let stored = stored().await;
            std::fs::write(stored.hold(), b"").unwrap();
            let state = stored.daemon();
            stored
                .accept_with(&state, "input", work, |submission| {
                    submission.admission.execution.permission_mode = TurnPermissionMode::Bypass;
                })
                .await;
            drop(state);
            stored
        });
        modes.push(daemon_life(async move {
            let state = stored.daemon();
            let handle = live_submission_runtime(&state, stored.session_id).await;
            let mode = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if let Some(turn) = handle.current_turn.lock().await.as_ref()
                        && let Some(execution) = turn.execution.as_ref()
                    {
                        return execution.permission_mode;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the turn starts");
            state.request_shutdown();
            mode
        }));
    }
    assert_eq!(
        modes,
        [TurnPermissionMode::Bypass, TurnPermissionMode::Bypass]
    );
}

#[test]
fn running_work_is_cancelled_by_the_turn_it_was_listed_with() {
    daemon_life(async {
        let live = Box::pin(Live::start()).await;
        live.skill("second").await;
        let compacted = live.compact().await;
        let listed = live
            .pending()
            .await
            .iter()
            .map(|record| record.submission.target.turn_id().0.clone())
            .collect::<Vec<_>>();
        // A finished work's turn is nobody's any more, and never cancels what runs after it.
        let first = live
            .state
            .sessions
            .started_work_submissions(live.session_id)
            .await
            .unwrap()[0]
            .submission
            .target
            .turn_id()
            .0
            .clone();
        for _ in 0..2 {
            let cancelled = live.cancel(&first).await;
            if cancelled {
                history_until(&live.state, live.session_id, "the first ends", |history| {
                    outcomes(history).len() == 1
                })
                .await;
            }
        }
        history_until(&live.state, live.session_id, "the second runs", |history| {
            invoked(history).len() == 2
                && history
                    .iter()
                    .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
                    .count()
                    == 2
        })
        .await;
        assert!(live.cancel(&listed[0]).await, "the running skill");
        live.wait_for_compaction().await;
        assert!(live.cancel(&listed[1]).await, "the running compaction");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(20), compacted)
                .await
                .unwrap(),
            Ok(Err(crate::CompactionError::Cancelled))
        ));
        let history = history_until(&live.state, live.session_id, "all ended", |history| {
            outcomes(history).len() == 3
        })
        .await;
        assert_eq!(started(&history).len(), 3);
        assert_eq!(notices(&history, "was interrupted"), Vec::<&str>::new());
        live.state.request_shutdown();
        drop(live);
    });
}

#[test]
fn work_that_could_not_be_run_or_recorded_is_settled_for_what_it_is() {
    daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        let session_id = stored.session_id;
        let compaction = || Some(SubmissionWork::Compaction);
        for id in ["unread", "ran", "nobody"] {
            stored.accept(&state, id, compaction()).await;
            start_only(&state, session_id, id).await;
        }
        let (sender, unread) = tokio::sync::oneshot::channel();
        state
            .compaction_waiters
            .insert(session_id, SubmissionId("unread".into()), sender);
        let unrecorded = crate::work_submissions::UnrecordedWork::from([
            (SubmissionId("unread".into()), None),
            (
                SubmissionId("ran".into()),
                Some(WorkSubmissionOutcome::Ended),
            ),
            (SubmissionId("nobody".into()), None),
        ]);
        crate::work_submissions::settle_started(&state, session_id, &unrecorded)
            .await
            .unwrap();
        assert!(matches!(
            unread.await,
            Ok(Err(crate::CompactionError::NotStarted))
        ));
        let history = state.sessions.session_history(session_id).await.unwrap();
        assert_eq!(
            outcomes(&history),
            [
                ("unread", WorkSubmissionOutcome::Failed),
                ("ran", WorkSubmissionOutcome::Ended),
                ("nobody", WorkSubmissionOutcome::Failed),
            ]
        );
        // No daemon was lost, so nobody is told so; who waited has the answer already.
        assert_eq!(notices(&history, "was interrupted"), Vec::<&str>::new());
        let told = notices(&history, "could not be started");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].starts_with("input nobody"));
        state.request_shutdown();
    });
}

/// Work whose record cannot be read is not found again, so nothing answers its requester before
/// the idle runtime retires. The next runtime answers those who ask later.
#[test]
fn an_idle_runtime_that_retires_releases_requesters_it_cannot_answer() {
    daemon_life(async {
        let stored = stored().await;
        let state = stored.daemon();
        let session_id = stored.session_id;
        let (sender, unanswered) = tokio::sync::oneshot::channel();
        state
            .compaction_waiters
            .insert(session_id, SubmissionId("unreadable".into()), sender);
        let _handle = live_submission_runtime(&state, session_id).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(30), unanswered)
                .await
                .expect("the client does not wait for ever")
                .is_err()
        );
        {
            // The runtime retires under this lock.
            let admission = crate::turn_admission_lock(&state, session_id).await;
            let _retired = admission.lock().await;
            assert!(
                !state
                    .session_runtimes
                    .lock()
                    .await
                    .contains_key(&session_id)
            );
        }

        let answer = Box::pin(session_operations::compact(
            &state,
            ClientId::new(),
            session_id,
        ))
        .await
        .unwrap();
        // The session is empty, so what the answer says does not matter here.
        let _answer = tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .expect("the compaction ends")
            .expect("the next runtime answers");
        state.request_shutdown();
    });
}

#[test]
fn a_stopping_daemon_releases_requesters_and_keeps_their_work() {
    daemon_life(async {
        let live = Box::pin(Live::start()).await;
        let waiting = live.compact().await;
        live.state.request_shutdown();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("the client does not wait for ever")
                .is_err()
        );
        assert_eq!(live.pending().await.len(), 1);
        drop(live);
    });
}

/// A managed session's agent works outside of Bcode's queue. `/skill` and `/compact` sent through
/// the API are treated as a message sent there is: taken, run by Bcode, and never left waiting.
#[test]
fn work_sent_to_a_managed_session_is_handled_like_a_message_sent_there() {
    use bcode_harness_models as harness;
    use bcode_session_models::{SessionApplication as _, SessionCompactionOperation as _};
    daemon_life(async {
        let stored = stored().await;
        let state = stored.named_daemon("daemon");
        let session_id = stored.session_id;
        let supported = harness::HarnessCapability {
            support: harness::HarnessSupportLevel::Supported,
            constraints: vec![],
        };
        state
            .sessions
            .configure_external_harness(
                &bcode_session_models::ExternalHarnessOwner {
                    session_id,
                    generation: 1,
                    artifact_id: "artifact".into(),
                    daemon_id: "daemon".into(),
                },
                harness::HarnessInstance {
                    instance_id: "fixture".into(),
                    plugin_id: "bcode.fixture".into(),
                    executable: "/not-invoked".into(),
                    config_namespace: "fixture".into(),
                    auth: harness::HarnessAuthBinding {
                        provider_id: "fixture".into(),
                        profile: "native".into(),
                        credential_namespace: "fixture".into(),
                        custody: harness::HarnessAuthCustody::NativeManaged,
                    },
                },
                harness::HarnessCapabilities {
                    resume: supported.clone(),
                    steering: supported.clone(),
                    approval: supported.clone(),
                    questions: supported.clone(),
                    assistance: supported.clone(),
                    interrupt: supported.clone(),
                    authoritative_settlement: supported.clone(),
                    background_continuation: supported.clone(),
                    authentication: supported,
                    model_switch: harness::HarnessCapability::unsupported(),
                    permission_mode: harness::HarnessCapability::unsupported(),
                },
            )
            .await
            .unwrap();
        let client = ClientId::new();
        state
            .set_client_runtime_context(client, Some(stored.runtime.clone()))
            .await;
        Box::pin(crate::enqueue_prompt_submission(
            &state,
            session_id,
            client,
            SubmissionId("message".into()),
            "message".to_owned(),
            SubmissionPlacement::FollowUp,
            false,
            TurnAdmissionMetadata::default(),
        ))
        .await
        .unwrap();
        // Its agent never came, so that the user says who answers.
        choose(&state, session_id, "fake-echo").await;
        crate::SessionApplicationHandle::new(&state, client)
            .invoke_skill(
                session_id,
                SkillId::new("queued-skill"),
                "review".to_owned(),
                "/skill queued-skill review".to_owned(),
                TurnExecutionOptions::default(),
            )
            .await
            .unwrap();
        let compaction = crate::SessionApplicationHandle::new(&state, client)
            .begin_session_compaction(session_id)
            .await
            .unwrap();
        // Whatever it comes to, the requester hears of it.
        let _result = tokio::time::timeout(Duration::from_secs(20), compaction.complete())
            .await
            .expect("the compaction ends");
        let history = history_until(&state, session_id, "all ended", |history| {
            outcomes(history).len() == 2
        })
        .await;
        assert_eq!(started(&history).len(), 3);
        assert_eq!(invoked(&history), ["review"]);
        assert_eq!(
            state
                .sessions
                .pending_submissions(session_id, None, 8)
                .await
                .unwrap(),
            Vec::new()
        );
        state.request_shutdown();
    });
}
