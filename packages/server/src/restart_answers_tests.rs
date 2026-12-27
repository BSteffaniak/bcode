//! Answering what an earlier daemon asked settles the call once and lets the session go on.

use crate::{
    Arc, ClientId, Duration, ServerState, SessionEventKind, SessionId, SessionManager,
    SessionModelSelection, interaction_operations, recover_abandoned_session_runtime_work,
    recover_abandoned_session_runtime_work_best_effort,
};
use bcode_session_models::{
    ModelTurnOutcome, PermissionSummary, RuntimeWorkKind, SessionEvent, SubmissionTarget, TurnId,
    TurnOutputPosition, WorkId,
};

/// What the interrupted model asked for.
#[derive(Clone, Copy)]
struct Call {
    plugin: &'static str,
    tool: &'static str,
    arguments: &'static str,
}

/// A session an earlier daemon left with an activated submission.
struct Interrupted {
    state: Arc<ServerState>,
    session: SessionId,
    turn: String,
    call: Call,
    directory: tempfile::TempDir,
}

impl Interrupted {
    /// A turn whose model requested the calls `call-0` to `call-<count - 1>`.
    async fn new(count: u64) -> Self {
        let example = Call {
            plugin: "example",
            tool: "example.write",
            arguments: "{}",
        };
        Box::pin(Self::create(count, example, true, |_| {})).await
    }

    /// As [`Self::new`], for a skill: its submission is over with the daemon, and its turn starts
    /// with a message of its own, so later input does not wait behind it.
    async fn of_skill(count: u64) -> Self {
        let example = Call {
            plugin: "example",
            tool: "example.write",
            arguments: "{}",
        };
        Box::pin(Self::create(count, example, false, |_| {})).await
    }

    async fn create(
        count: u64,
        call: Call,
        submitted: bool,
        prepare: impl FnOnce(&mut ServerState),
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
        let mut state = crate::tests::test_server_state_with_fake_provider(sessions);
        prepare(&mut state);
        state.state_root = directory.path().join("state");
        let state = Arc::new(state);
        let session = state
            .sessions
            .create_session(None, directory.path().to_owned())
            .await
            .unwrap()
            .id;
        select_model(&state, session, "fake-echo").await;
        let turn = if submitted {
            let turn = submit(&state, session, "work").await;
            let id = bcode_session_models::SubmissionId("work".into());
            state
                .sessions
                .activate_submission(session, id)
                .await
                .unwrap();
            turn
        } else {
            let client_id = ClientId::new();
            let work = bcode_session_models::SubmissionWork::Skill {
                skill_id: bcode_skill_models::SkillId::new("work"),
                arguments: String::new(),
                source: None,
            };
            submit_as(&state, session, "/work", client_id, Some(work)).await;
            let id = bcode_session_models::SubmissionId("/work".into());
            state
                .sessions
                .activate_submission(session, id)
                .await
                .unwrap();
            let message = SessionEventKind::UserMessage {
                client_id,
                text: "/work".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            };
            let event = state.sessions.append_event(session, message).await.unwrap();
            format!("{session}-{}", event.sequence)
        };
        let interrupted = Self {
            state,
            session,
            turn: turn.clone(),
            call,
            directory,
        };
        interrupted
            .append(SessionEventKind::RuntimeWorkStarted {
                work_id: WorkId::new(format!("model_{turn}")),
                kind: RuntimeWorkKind::ModelTurn,
                label: format!("model turn {turn}"),
                parent_work_id: None,
                started_at_ms: Some(1),
                cancellable: true,
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
            })
            .await;
        for index in 0..count {
            interrupted
                .append(SessionEventKind::PositionedToolCallRequested {
                    turn_id: turn.clone(),
                    output_position: TurnOutputPosition::new(index),
                    tool_call_id: format!("call-{index}"),
                    producer_plugin_id: Some(call.plugin.into()),
                    tool_name: call.tool.into(),
                    arguments_json: call.arguments.into(),
                    working_directory: Some(
                        interrupted
                            .state
                            .sessions
                            .session_working_directory(session)
                            .await
                            .unwrap(),
                    ),
                })
                .await;
        }
        interrupted
    }

    fn finish(self) {
        self.state.request_shutdown();
    }

    async fn append(&self, kind: SessionEventKind) {
        self.state
            .sessions
            .append_event(self.session, kind)
            .await
            .unwrap();
    }

    async fn recover(&self) {
        recover_abandoned_session_runtime_work_best_effort(&self.state, self.session).await;
    }

    /// Cancel as Esc does: whatever the session runs or waits for.
    async fn escape(&self) -> bool {
        let client = ClientId::new();
        crate::session_operations::cancel_turn(&self.state, self.session, false, client, None)
            .await
            .unwrap()
    }

    /// Send a message whose turn runs until the returned file is removed.
    async fn run_until_released(&self, id: &str) -> (String, std::path::PathBuf) {
        self.run_in(self.session, id).await
    }

    /// As [`Self::run_until_released`], in `session`.
    async fn run_in(&self, session: SessionId, id: &str) -> (String, std::path::PathBuf) {
        let hold = self.directory.path().join(format!("hold-{id}"));
        std::fs::write(&hold, "").unwrap();
        let mut selection = SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: Some("fake-echo".into()),
            ..Default::default()
        };
        selection
            .provider_context
            .settings
            .insert("fake_turn_hold_file".into(), hold.display().to_string());
        self.state
            .session_model_selections
            .lock()
            .await
            .insert(session, selection);
        let turn = submit(&self.state, session, id).await;
        // Its model has settings only this daemon knows, so it runs from its own dispatch.
        let ownership = self
            .state
            .sessions
            .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::QueuedCommand)
            .await
            .unwrap();
        crate::enqueue_followup_command(
            &self.state,
            session,
            crate::FollowupCommand::ExecuteSubmission {
                submission_id: bcode_session_models::SubmissionId(id.into()),
                runtime_context: None,
                ownership,
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while self
                .state
                .session_current_turn(session)
                .await
                .is_none_or(|current| current.turn_id != turn)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the message runs beside the waiting request");
        (turn, hold)
    }

    /// Ask permission for `call-<index>` as `permission-<index>`.
    async fn ask(&self, index: u64) {
        self.state
            .sessions
            .append_permission_requested(
                self.session,
                SessionEventKind::PermissionRequested {
                    permission_id: format!("permission-{index}"),
                    tool_call_id: format!("call-{index}"),
                    producer_plugin_id: Some(self.call.plugin.into()),
                    tool_name: self.call.tool.into(),
                    arguments_json: self.call.arguments.into(),
                    batch: None,
                    policy_source: None,
                    policy_reason: Some("writes a file".into()),
                    owner: None,
                },
            )
            .await
            .unwrap();
    }

    async fn waiting(&self) -> Vec<PermissionSummary> {
        interaction_operations::list_permissions(&self.state).await
    }

    async fn answer(&self, index: u64, approved: bool) -> bool {
        interaction_operations::resolve_permission(
            &self.state,
            &format!("permission-{index}"),
            approved,
            false,
        )
        .await
    }

    async fn history(&self) -> Vec<SessionEvent> {
        self.state
            .sessions
            .session_history(self.session)
            .await
            .unwrap()
    }

    /// The results recorded for `call-<index>`.
    async fn results(&self, index: u64) -> Vec<String> {
        self.history()
            .await
            .into_iter()
            .filter_map(|event| match event.kind {
                SessionEventKind::ToolInvocationResultRecorded { record }
                    if record.invocation_id == format!("call-{index}") =>
                {
                    Some(record.model_output)
                }
                _ => None,
            })
            .collect()
    }

    /// How often and how `turn` ended.
    async fn outcomes(&self, turn: &str) -> Vec<ModelTurnOutcome> {
        self.history()
            .await
            .into_iter()
            .filter_map(|event| match event.kind {
                SessionEventKind::ModelTurnFinished {
                    turn_id, outcome, ..
                } if turn_id == turn => Some(outcome),
                _ => None,
            })
            .collect()
    }

    /// Wait until `turn` ended with exactly `expected`.
    async fn ends(&self, turn: &str, expected: ModelTurnOutcome) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.outcomes(turn).await.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn goes on");
        assert_eq!(self.outcomes(turn).await, [expected]);
    }

    async fn said(&self, needle: &str) -> bool {
        self.history().await.iter().any(|event| {
            matches!(&event.kind, SessionEventKind::SystemMessage { text } if text.contains(needle))
        })
    }
}

async fn select_model(state: &ServerState, session: SessionId, model: &str) {
    state.session_model_selections.lock().await.insert(
        session,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: Some(model.into()),
            ..Default::default()
        },
    );
}

/// Accept `id` as a message with a turn of its own, and return that turn.
async fn submit(state: &ServerState, session: SessionId, id: &str) -> String {
    submit_as(state, session, id, ClientId::new(), None).await
}

async fn submit_as(
    state: &ServerState,
    session: SessionId,
    id: &str,
    client_id: ClientId,
    work: Option<bcode_session_models::SubmissionWork>,
) -> String {
    let execution = bcode_session_models::TurnExecutionOptions::default();
    let mut selection =
        crate::session_model_selection_with_runtime_context(state, session, None).await;
    crate::apply_turn_model_selection(&mut selection, &execution);
    let descriptor =
        crate::submission_execution_descriptor(&selection, &state.startup_config, &execution);
    let generation = state
        .sessions
        .current_session_generation(session)
        .await
        .unwrap();
    let turn = format!("{session}-{}", generation + 1);
    let record = state
        .sessions
        .accept_submission(
            session,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId(id.into()),
                client_id,
                text: id.into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: TurnId(turn.clone()),
                },
                execution_descriptor: descriptor.map(Box::new),
                redirected_from: None,
                steering_refusal: None,
                work: work.map(Box::new),
            },
        )
        .await
        .unwrap();
    assert_eq!(record.receipt.accepted_event_sequence, generation + 1);
    turn
}

#[tokio::test]
async fn an_approved_call_is_settled_once_and_its_turn_and_the_queue_go_on() {
    let interrupted = Interrupted::new(1).await;
    interrupted.ask(0).await;
    let queued = submit(&interrupted.state, interrupted.session, "later").await;
    for _ in 0..2 {
        interrupted.recover().await;
    }
    let waiting = interrupted.waiting().await;
    assert_eq!(waiting.len(), 1);
    let reason = waiting[0].policy_reason.clone().unwrap();
    assert!(reason.contains("Approving does not run it"), "{reason}");
    assert!(reason.ends_with("writes a file"), "{reason}");

    let answers = tokio::join!(interrupted.answer(0, true), interrupted.answer(0, false));
    assert!(answers.0 ^ answers.1, "exactly one answer counts");
    assert!(!interrupted.answer(0, true).await);

    interrupted
        .ends(&interrupted.turn, ModelTurnOutcome::Completed)
        .await;
    interrupted.ends(&queued, ModelTurnOutcome::Completed).await;
    let results = interrupted.results(0).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].contains("not executed"), "{results:?}");
    let history = interrupted.history().await;
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::PermissionResolved { .. }))
            .count(),
        1
    );
    assert!(
        !history
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::ToolInvocationLifecycle { .. })),
        "the call must not start"
    );
    interrupted.finish();
}

#[tokio::test]
async fn a_turn_goes_on_only_after_every_request_is_answered() {
    let interrupted = Interrupted::new(2).await;
    interrupted.ask(0).await;
    interrupted.ask(1).await;
    interrupted.recover().await;
    assert!(interrupted.answer(0, false).await);
    let waiting = interrupted.waiting().await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].permission_id, "permission-1");
    assert_eq!(interrupted.outcomes(&interrupted.turn).await, []);
    let declined = interrupted.results(0).await;
    assert!(
        declined[0].contains("the user declined") && declined[0].contains("not executed"),
        "{declined:?}"
    );

    assert!(interrupted.answer(1, true).await);
    interrupted
        .ends(&interrupted.turn, ModelTurnOutcome::Completed)
        .await;
    assert_eq!(interrupted.results(0).await, declined);
    assert_eq!(interrupted.results(1).await.len(), 1);
    interrupted.finish();
}

#[tokio::test]
async fn a_tool_that_may_have_started_is_never_reported_as_not_executed() {
    for started in [false, true] {
        let interrupted = Interrupted::new(1).await;
        interrupted.ask(0).await;
        interrupted
            .append(SessionEventKind::PermissionResolved {
                permission_id: "permission-0".into(),
                approved: true,
            })
            .await;
        if started {
            interrupted
                .append(SessionEventKind::ToolInvocationLifecycle {
                    event: bcode_session_models::ToolInvocationLifecycleEvent {
                        invocation_id: "call-0".into(),
                        sequence: 0,
                        stage: bcode_session_models::ToolInvocationLifecycleStage::Started,
                        message: None,
                        metadata: serde_json::json!({"dispatch_boundary_version": 1}),
                    },
                })
                .await;
        }
        recover_abandoned_session_runtime_work(&interrupted.state, interrupted.session)
            .await
            .unwrap();
        assert_eq!(interrupted.waiting().await, []);
        let results = interrupted.results(0).await;
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(
            results[0].contains("could not be verified"),
            "started {started}: {results:?}"
        );
        assert!(!results[0].contains("not executed"), "{results:?}");
        interrupted
            .ends(&interrupted.turn, ModelTurnOutcome::Error)
            .await;
        interrupted.finish();
    }
}

#[tokio::test]
async fn a_turn_without_its_original_context_ends_with_a_message() {
    let interrupted = Interrupted::new(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    select_model(&interrupted.state, interrupted.session, "another-model").await;
    assert!(interrupted.answer(0, true).await);
    interrupted
        .ends(&interrupted.turn, ModelTurnOutcome::Error)
        .await;
    assert_eq!(interrupted.results(0).await.len(), 1);
    assert!(interrupted.said("Send a message to continue").await);
    assert!(
        !interrupted.said("before resuming").await,
        "the turn has ended, so nothing is left to resume"
    );
    interrupted.finish();
}

#[tokio::test]
async fn a_remembered_answer_is_stored_for_the_next_call() {
    let interrupted = Interrupted::new(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let key = crate::SkillToolDecisionKey {
        skill_ids: std::collections::BTreeSet::from([bcode_skill_models::SkillId::new(
            "restart-answers",
        )]),
        tool_name: "example.write".into(),
        scope: bcode_skill_models::SkillToolDecisionScope::Workspace {
            workspace_id: interrupted.turn.clone(),
        },
    };
    {
        let mut pending = interrupted.state.pending_permissions.lock().await;
        let mut permission = pending.get("permission-0").unwrap().clone();
        permission.skill_decision_key = Some(key.clone());
        pending.insert("permission-0".into(), permission);
    }
    assert!(
        interaction_operations::resolve_permission(&interrupted.state, "permission-0", true, true)
            .await
    );
    assert_eq!(
        interaction_operations::remembered_skill_tool_decision(&key),
        Some(crate::SkillToolDecision::Allow)
    );
    interrupted
        .ends(&interrupted.turn, ModelTurnOutcome::Completed)
        .await;
    interrupted.finish();
}

#[tokio::test]
async fn cancelling_a_turn_that_waits_for_permission_ends_it() {
    let interrupted = Interrupted::new(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    assert!(interrupted.escape().await);
    assert_eq!(interrupted.waiting().await, []);
    assert_eq!(interrupted.outcomes(&interrupted.turn).await.len(), 1);
    assert_eq!(interrupted.results(0).await.len(), 1);
    assert!(!interrupted.answer(0, true).await);
    interrupted.finish();
}

/// The shared plugins with the agents that own the permission rules and the tool of the call.
fn use_web_plugins(state: &mut ServerState) {
    let plugin = crate::tests::shared_test_plugin;
    state.plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: ["fake-provider", "default-agents", "web-search"]
                .map(|name| format!("bcode.{name}"))
                .into(),
            disabled: std::collections::BTreeSet::new(),
        },
        &[
            plugin(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
            plugin(
                include_str!("../../../plugins/web-search-plugin/bcode-plugin.toml"),
                bcode_web_search_plugin::plugin_definition,
            ),
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn a_restored_request_offers_its_remember_choices_again() {
    use bcode_session_models::PermissionRememberScope::{ExactUrls, Hosts};
    let fetch = Call {
        plugin: "bcode.web-search",
        tool: "web.fetch",
        arguments: r#"{"url":"https://example.com/page"}"#,
    };
    let interrupted = Box::pin(Interrupted::create(1, fetch, true, use_web_plugins)).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let waiting = interrupted.waiting().await;
    let scopes = waiting[0]
        .remember_options
        .iter()
        .map(|option| option.scope)
        .collect::<Vec<_>>();
    assert_eq!(scopes, [ExactUrls, Hosts]);
    assert_eq!(waiting[0].agent_id, "build");
    interrupted.finish();
}

#[tokio::test]
async fn cancelling_a_skill_turn_that_waits_for_permission_ends_it() {
    let interrupted = Interrupted::of_skill(2).await;
    interrupted.ask(0).await;
    interrupted.ask(1).await;
    interrupted.recover().await;
    assert_eq!(interrupted.waiting().await.len(), 2);
    assert!(interrupted.escape().await);
    assert_eq!(interrupted.waiting().await, []);
    assert_eq!(
        interrupted.outcomes(&interrupted.turn).await,
        [ModelTurnOutcome::Cancelled]
    );
    for call in 0..2 {
        assert_eq!(interrupted.results(call).await.len(), 1);
    }
    let later = submit(&interrupted.state, interrupted.session, "later").await;
    interrupted.recover().await;
    interrupted.ends(&later, ModelTurnOutcome::Completed).await;
    interrupted.finish();
}

/// The turn is outside the queue and no actor runs it, so its cancellation has to reach the children.
#[tokio::test]
async fn cancelling_a_skill_turn_that_waits_ends_the_children_tied_to_it() {
    Box::pin(cancel_a_skill_turn_with_children(false)).await;
}

/// The request is gone then, so a second cancellation would not find the turn.
#[tokio::test]
async fn a_turn_whose_end_is_not_stored_still_ends_the_children_tied_to_it() {
    Box::pin(cancel_a_skill_turn_with_children(true)).await;
}

async fn cancel_a_skill_turn_with_children(end_fails: bool) {
    use crate::restart_answers::storage_faults::{Step, arm, left};
    let interrupted = Interrupted::of_skill(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let mut children = Vec::new();
    for (name, ends_with) in [("tied", Some(interrupted.turn.clone())), ("free", None)] {
        let child = SessionId::new();
        let directory = interrupted.directory.path().to_owned();
        let delegation =
            crate::turn_rounds_tests::delegated(interrupted.session, child, directory, ends_with);
        interrupted
            .state
            .sessions
            .create_spawning_session(delegation)
            .await
            .unwrap();
        let (turn, _hold) = interrupted.run_in(child, name).await;
        children.push((child, turn));
    }
    if end_fails {
        arm(Step::End, interrupted.session, 1);
        let client = ClientId::new();
        let cancelled = crate::session_operations::cancel_turn(
            &interrupted.state,
            interrupted.session,
            false,
            client,
            None,
        );
        assert!(Box::pin(cancelled).await.is_err());
        assert_eq!(left(Step::End, interrupted.session), 0);
        assert_eq!(interrupted.outcomes(&interrupted.turn).await, []);
    } else {
        assert!(interrupted.escape().await);
        assert_eq!(
            interrupted.outcomes(&interrupted.turn).await,
            [ModelTurnOutcome::Cancelled]
        );
    }
    let (tied, turn) = &children[0];
    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let history = interrupted
                .state
                .sessions
                .session_history(*tied)
                .await
                .unwrap();
            let ended = history.into_iter().find_map(|event| match event.kind {
                SessionEventKind::ModelTurnFinished {
                    turn_id, outcome, ..
                } if turn_id == *turn => Some(outcome),
                _ => None,
            });
            if let Some(outcome) = ended {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tied child does not go on");
    assert_eq!(outcome, ModelTurnOutcome::Cancelled);
    let (free, turn) = &children[1];
    let running = interrupted.state.session_current_turn(*free).await;
    assert!(
        running.is_some_and(|current| current.turn_id == *turn),
        "the other child goes on"
    );
    interrupted.finish();
}

#[tokio::test]
async fn cancelling_stops_the_running_turn_and_not_a_request_that_waits() {
    let interrupted = Interrupted::of_skill(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let (running, _hold) = interrupted.run_until_released("newer").await;
    assert!(interrupted.escape().await);
    interrupted
        .ends(&running, ModelTurnOutcome::Cancelled)
        .await;
    assert_eq!(interrupted.waiting().await.len(), 1);
    assert_eq!(interrupted.outcomes(&interrupted.turn).await, []);
    interrupted.finish();
}

/// Nobody opened the child since the restart, or its request waits again: either way its parent
/// ends the turn and what waits behind it.
#[tokio::test]
async fn a_parent_interrupts_a_child_that_a_restart_left_behind() {
    for recovered in [false, true] {
        let interrupted = Interrupted::new(1).await;
        let (state, child) = (&interrupted.state, interrupted.session);
        state.share(state);
        interrupted.ask(0).await;
        if recovered {
            interrupted.recover().await;
        }
        submit(state, child, "behind").await;
        let parent = SessionId::new();
        state
            .delegated_turn_dependents
            .lock()
            .unwrap()
            .entry((parent, "delegating".into()))
            .or_default()
            .insert(child);
        crate::native_delegation::cancel_turn_dependents(state, parent, "delegating").await;
        interrupted
            .ends(&interrupted.turn, ModelTurnOutcome::Cancelled)
            .await;
        let behind = state
            .sessions
            .submission(child, bcode_session_models::SubmissionId("behind".into()))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                behind.status,
                bcode_session_models::SubmissionStatus::Cancelled { .. }
            ),
            "{behind:?}"
        );
        interrupted.finish();
    }
}

#[tokio::test]
async fn a_request_outlives_the_end_of_a_newer_turn() {
    let interrupted = Interrupted::of_skill(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let (running, hold) = interrupted.run_until_released("newer").await;
    std::fs::remove_file(hold).unwrap();
    interrupted
        .ends(&running, ModelTurnOutcome::Completed)
        .await;
    assert_eq!(interrupted.waiting().await.len(), 1);
    assert_eq!(interrupted.results(0).await, [] as [String; 0]);

    assert!(interrupted.answer(0, true).await);
    interrupted
        .ends(&interrupted.turn, ModelTurnOutcome::Error)
        .await;
    assert_eq!(interrupted.results(0).await.len(), 1);
    interrupted.finish();
}

#[tokio::test]
async fn a_turn_that_cannot_go_on_says_so_once_although_its_end_is_tried_again() {
    use crate::restart_answers::storage_faults::{Step, arm, left};
    let interrupted = Interrupted::of_skill(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    arm(Step::End, interrupted.session, 4);
    assert!(interrupted.answer(0, true).await);
    assert_eq!(left(Step::End, interrupted.session), 0);
    let history = interrupted
        .state
        .sessions
        .session_history(interrupted.session)
        .await
        .unwrap();
    let ended = history
        .iter()
        .position(|event| {
            matches!(&event.kind, SessionEventKind::ModelTurnFinished { turn_id, .. }
                if *turn_id == interrupted.turn)
        })
        .expect("the turn ended");
    let told = history
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            matches!(&event.kind, SessionEventKind::SystemMessage { text, .. }
                if text.starts_with("Your answer was saved, but"))
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(told.len(), 1, "{history:?}");
    assert!(told[0] > ended, "{history:?}");
    interrupted.finish();
}

#[tokio::test]
async fn an_answer_beside_a_running_turn_ends_only_the_turn_that_asked() {
    for busy in [false, true] {
        let interrupted = Interrupted::of_skill(1).await;
        interrupted.ask(0).await;
        interrupted.recover().await;
        let (running, hold) = interrupted.run_until_released("newer").await;
        if busy {
            // A tool of the running turn.
            interrupted
                .append(SessionEventKind::PositionedToolCallRequested {
                    turn_id: running.clone(),
                    output_position: TurnOutputPosition::new(0),
                    tool_call_id: "call-9".into(),
                    producer_plugin_id: Some("example".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    working_directory: None,
                })
                .await;
        }
        assert!(interrupted.answer(0, true).await);
        assert_eq!(
            interrupted.outcomes(&interrupted.turn).await,
            [ModelTurnOutcome::Error]
        );
        assert_eq!(interrupted.results(0).await.len(), 1);
        assert!(!interrupted.said("Your answer was saved").await);
        assert_eq!(interrupted.outcomes(&running).await, []);
        let open = interrupted
            .state
            .sessions
            .active_runtime_work(interrupted.session)
            .await
            .unwrap();
        assert!(
            open.iter()
                .all(|work| !work.work_id.to_string().contains(&interrupted.turn)),
            "{open:?}"
        );
        std::fs::remove_file(hold).unwrap();
        interrupted
            .ends(&running, ModelTurnOutcome::Completed)
            .await;
        interrupted.finish();
    }
}

#[tokio::test]
async fn an_answer_counts_although_the_session_moved_and_its_history_goes_on() {
    let interrupted = Interrupted::new(1).await;
    interrupted.ask(0).await;
    interrupted.recover().await;
    let elsewhere = tempfile::tempdir().unwrap();
    interrupted
        .state
        .sessions
        .change_session_working_directory(interrupted.session, elsewhere.path().to_owned())
        .await
        .unwrap();
    let writes = async {
        for index in 0..20 {
            interrupted
                .append(SessionEventKind::SystemMessage {
                    text: format!("note {index}"),
                })
                .await;
        }
    };
    let (answered, ()) = tokio::join!(interrupted.answer(0, true), writes);
    assert!(answered);
    assert_eq!(interrupted.results(0).await.len(), 1);
    interrupted.finish();
}

fn use_question_plugin(state: &mut ServerState) {
    let plugin = crate::tests::shared_test_plugin;
    state.plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: ["fake-provider", "question"]
                .map(|name| format!("bcode.{name}"))
                .into(),
            disabled: std::collections::BTreeSet::new(),
        },
        &[
            plugin(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            plugin(
                include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
                bcode_question_plugin::plugin_definition,
            ),
        ],
    )
    .unwrap();
}

impl Interrupted {
    /// Let `call-<index>` wait for the answer to a question, as the earlier daemon saved it.
    async fn ask_question(&self, index: u64) {
        let invocation = self
            .history()
            .await
            .into_iter()
            .find(|event| {
                matches!(&event.kind, SessionEventKind::PositionedToolCallRequested { tool_call_id, .. }
                    if *tool_call_id == format!("call-{index}"))
            })
            .unwrap()
            .sequence;
        let request = bcode_session_models::ToolExchangeRequest {
            invocation_id: format!("call-{index}"),
            exchange_id: format!("question-{index}"),
            producer_id: "bcode.question".into(),
            schema: "bcode.question.request".into(),
            schema_version: 1,
            payload: serde_json::json!({"questions": [{
                "header": null, "question": "Proceed?", "control": "radio",
                "selection_mode": "single", "custom": false, "custom_mode": "exclusive",
                "required": true,
                "options": [{"label": "Yes", "value": "yes", "description": null}],
            }]}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let exchange = self
            .state
            .sessions
            .append_event(
                self.session,
                SessionEventKind::ToolExchangeRequested { request },
            )
            .await
            .unwrap()
            .sequence;
        crate::durable_interaction::checkpoint_before_ready(
            &self.state,
            self.session,
            invocation,
            exchange,
        )
        .await
        .unwrap();
    }

    /// The questions every client can answer now.
    async fn questions(&self) -> Vec<String> {
        interaction_operations::list_pending_tool_exchanges(&self.state)
            .await
            .into_iter()
            .map(|pending| pending.request.exchange_id)
            .collect()
    }

    async fn answer_question(&self, exchange: &str) {
        let pending = self
            .state
            .pending_tool_exchanges
            .lock()
            .await
            .get(exchange)
            .cloned()
            .unwrap();
        let answer = bcode_session_models::ToolExchangeResolution::Responded {
            payload: serde_json::json!({
                "status": "answered",
                "questions": [{"question_index": 0, "selected": ["Yes"]}],
            }),
        };
        let committed = Box::pin(interaction_operations::commit_tool_exchange(
            &self.state,
            &pending,
            answer,
        ))
        .await
        .unwrap();
        assert!(committed);
    }
}

/// A turn whose `count` calls each wait for the answer to a question.
async fn waiting_for_answers(count: u64) -> Interrupted {
    let question = Call {
        plugin: "bcode.question",
        tool: "question",
        arguments: "{}",
    };
    let interrupted = Box::pin(Interrupted::create(
        count,
        question,
        true,
        use_question_plugin,
    ))
    .await;
    // A question is saved only for a turn that runs.
    let (followup_commands, _followups) = tokio::sync::mpsc::channel(1);
    let (steering_commands, _steering) = tokio::sync::mpsc::channel(1);
    let (cancel_commands, _cancels) = tokio::sync::mpsc::channel(1);
    let counter = || Arc::new(crate::activity_changes::ActivityCounter::new(0));
    let earlier = crate::SessionRuntimeHandle {
        followup_commands,
        steering_commands,
        cancel_commands,
        queued_followups: counter(),
        queued_steering: counter(),
        phase: Arc::new(crate::activity_changes::ActivityMutex::new(
            crate::SessionRuntimePhase::ProviderActive,
        )),
        current_turn: Arc::new(tokio::sync::Mutex::new(Some(crate::RuntimeCurrentTurn {
            interaction_route: None,
            kind: crate::RuntimeOperationKind::ModelTurn,
            client_id: ClientId::new(),
            turn_id: interrupted.turn.clone(),
            cancel_state: Arc::default(),
            model: None,
            agent_profile: None,
            execution: None,
            selection: None,
            admitted_account: None,
        }))),
    };
    let runtimes = &interrupted.state.session_runtimes;
    runtimes.lock().await.insert(interrupted.session, earlier);
    for index in 0..count {
        interrupted.ask_question(index).await;
    }
    runtimes.lock().await.remove(&interrupted.session);
    interrupted
}

#[tokio::test]
async fn a_second_question_is_shown_although_a_message_waited_behind_the_first() {
    let interrupted = waiting_for_answers(2).await;
    interrupted.recover().await;
    let first = interrupted.questions().await;
    assert_eq!(first.len(), 1, "one after the other");
    // A message is accepted under the admission lock, which the first question holds.
    let lock = crate::turn_admission_lock(&interrupted.state, interrupted.session).await;
    let message = async {
        let guard = lock.lock().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let turn = submit(&interrupted.state, interrupted.session, "later").await;
        drop(guard);
        turn
    };
    let answers = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        interrupted.answer_question(&first[0]).await;
        let second = interrupted.questions().await;
        assert_eq!(second.len(), 1, "the second question is shown");
        assert_ne!(second, first);
        assert_eq!(interrupted.outcomes(&interrupted.turn).await, []);
        interrupted.answer_question(&second[0]).await;
    };
    let (queued, ()) = tokio::join!(message, answers);
    for turn in [&interrupted.turn, &queued] {
        interrupted.ends(turn, ModelTurnOutcome::Completed).await;
    }
    interrupted.finish();
}

#[tokio::test]
async fn an_answered_turn_goes_on_after_a_passing_storage_error() {
    use crate::restart_answers::storage_faults;
    for question in [false, true] {
        let interrupted = if question {
            waiting_for_answers(1).await
        } else {
            let interrupted = Interrupted::new(1).await;
            interrupted.ask(0).await;
            interrupted
        };
        interrupted.recover().await;
        storage_faults::arm(storage_faults::Step::Prepare, interrupted.session, 4);
        if question {
            interrupted.answer_question("question-0").await;
        } else {
            assert!(interrupted.answer(0, true).await);
        }
        assert_eq!(
            storage_faults::left(storage_faults::Step::Prepare, interrupted.session),
            0
        );
        interrupted
            .ends(&interrupted.turn, ModelTurnOutcome::Completed)
            .await;
        assert_eq!(interrupted.results(0).await.len(), 1);
        interrupted.finish();
    }
}
