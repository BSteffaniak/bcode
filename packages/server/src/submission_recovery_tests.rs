//! Behavioral coverage for queued-input application recovery.

use crate::submission_recovery::{cancel, prepare, resume, status};
use crate::{
    Arc, ClientId, ClientRuntimeContext, Duration, Path, ServerState, SessionEventKind, SessionId,
    SessionManager, SessionModelSelection, TurnExecutionOptions, live_submission_runtime,
    next_pending_submission_command, submission_execution_descriptor_with_recipe,
    verified_submission_runtime_context,
};
use bcode_session_models::{
    SubmissionQueueBlocker, SubmissionRecord, SubmissionStatus, SubmissionTarget,
};

async fn pending(
    state: &ServerState,
    session_id: SessionId,
    id: &str,
    workflow: bool,
) -> SubmissionRecord {
    let mut admission = bcode_session_models::TurnAdmissionMetadata::default();
    if workflow {
        admission.origin = Some(bcode_session_models::TurnOrigin {
            producer: "bcode.workflow".into(),
            correlation_id: None,
            display_label: None,
        });
    }
    state
        .sessions
        .accept_submission(
            session_id,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId(id.into()),
                client_id: ClientId::new(),
                text: format!("original {id}"),
                admission,
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId(format!("turn-{id}")),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn oldest_unresolved_acceptance_is_reported_without_skipping_or_mutation() {
    let sessions = SessionManager::default();
    let session = sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let state = crate::tests::test_server_state_with_fake_provider(sessions);
    let first = pending(&state, session.id, "blocked", false).await;
    let second = pending(&state, session.id, "later", false).await;
    let observed = status(&state, session.id).await.unwrap();
    assert_eq!(observed.oldest, Some(first.clone()));
    assert_eq!(
        observed.blocker,
        Some(SubmissionQueueBlocker::MissingContext)
    );
    assert_eq!(
        state
            .sessions
            .submission(session.id, first.receipt.submission_id.clone())
            .await
            .unwrap(),
        Some(first)
    );
    let preserved = state
        .sessions
        .submission(session.id, second.receipt.submission_id.clone())
        .await
        .unwrap();
    drop(state);
    assert_eq!(preserved, Some(second));
}

#[tokio::test]
async fn exact_cancel_advances_blocked_fifo_without_activating_other_input() {
    let sessions = SessionManager::default();
    let session = sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let first = pending(&state, session.id, "cancel", false).await;
    let second = pending(&state, session.id, "preserved", false).await;
    let result = cancel(
        &state,
        session.id,
        first.receipt.submission_id.clone(),
        first.receipt.accepted_event_sequence,
        "cancel-operation".into(),
    )
    .await
    .unwrap();
    assert!(matches!(
        result.record.status,
        SubmissionStatus::Cancelled { .. }
    ));
    assert_eq!(result.record.submission, first.submission);
    let retry = cancel(
        &state,
        session.id,
        first.receipt.submission_id,
        first.receipt.accepted_event_sequence,
        "cancel-operation".into(),
    )
    .await
    .unwrap();
    assert!(retry.duplicate);
    let observed = status(&state, session.id).await.unwrap().oldest.unwrap();
    assert_eq!(observed.submission, second.submission);
    assert_eq!(observed.status, SubmissionStatus::Pending);
    state.request_shutdown();
}

#[tokio::test]
async fn cancelling_an_exact_turn_takes_it_out_of_the_queue_and_leaves_the_rest() {
    let sessions = SessionManager::default();
    let session = sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    // Another turn is running, so both inputs wait.
    let running = pending(&state, session.id, "running", false).await;
    state
        .sessions
        .activate_submission(session.id, running.receipt.submission_id.clone())
        .await
        .unwrap();
    let runtime = live_submission_runtime(&state, session.id).await;
    *runtime.phase.lock().await = crate::SessionRuntimePhase::PreparingModelRequest;
    let step = pending(&state, session.id, "step", true).await;
    let other = pending(&state, session.id, "other", false).await;
    let cancel = |turn: &str| {
        crate::session_operations::cancel_turn(
            &state,
            session.id,
            false,
            ClientId::new(),
            Some(turn.to_owned()),
        )
    };
    assert!(cancel(&step.submission.target.turn_id().0).await.unwrap());
    let status_of = |record: &SubmissionRecord| {
        let id = record.receipt.submission_id.clone();
        let state = Arc::clone(&state);
        async move {
            state
                .sessions
                .submission(session.id, id)
                .await
                .unwrap()
                .unwrap()
                .status
        }
    };
    assert!(matches!(
        status_of(&step).await,
        SubmissionStatus::Cancelled { .. }
    ));
    assert_eq!(status_of(&other).await, SubmissionStatus::Pending);
    assert!(matches!(
        status_of(&running).await,
        SubmissionStatus::Activated { .. }
    ));
    assert!(
        !crate::submission_recovery::cancel_queued_turn(
            &state,
            session.id,
            &step.submission.target.turn_id().0
        )
        .await
        .unwrap(),
        "nothing of the turn waits any more"
    );
    state.request_shutdown();
}

#[test]
fn verified_recipe_reconstructs_original_config_not_daemon_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    let path = directory.path().join("original.toml");
    std::fs::write(
        &path,
        bcode_config::encode_effective_config(&config).unwrap(),
    )
    .unwrap();
    let launch = bcode_config::ConfigLaunchContext {
        recovery_sources: Some(bcode_config::recovery::ConfigRecoverySources {
            cwd: directory.path().to_owned(),
            exclusive_config_path: Some(path.clone()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let selection = SessionModelSelection {
        provider_plugin_id: Some("bcode.fake-provider".into()),
        model_id: Some("fake-echo".into()),
        provider_context: bcode_provider_auth::recovery::resolve(&config, None, None, None)
            .unwrap(),
        ..Default::default()
    };
    let descriptor = submission_execution_descriptor_with_recipe(
        &selection,
        &config,
        &TurnExecutionOptions::default(),
        Some(&launch),
    )
    .unwrap();
    assert_eq!(descriptor.version, 2);
    let restored = verified_submission_runtime_context(
        &descriptor,
        directory.path(),
        &bcode_config::ConfigRecoveryConfig::default(),
    )
    .unwrap();
    assert_eq!(restored.selected_model_id.as_deref(), Some("fake-echo"));
    assert_eq!(
        bcode_config::decode_effective_config(restored.effective_config_toml.as_deref().unwrap())
            .unwrap(),
        config
    );
    assert_eq!(file_for_commands(&restored).as_ref(), Some(&path));
    std::fs::write(
        path,
        "[model]\nprovider_plugin_id='different'\nmodel_id='changed'\n",
    )
    .unwrap();
    assert!(
        verified_submission_runtime_context(
            &descriptor,
            directory.path(),
            &bcode_config::ConfigRecoveryConfig::default()
        )
        .is_err()
    );
    let mut future = descriptor;
    future.version += 1;
    assert!(
        verified_submission_runtime_context(
            &future,
            directory.path(),
            &bcode_config::ConfigRecoveryConfig::default()
        )
        .is_err()
    );
}

#[test]
fn a_remembered_choice_is_recovered_without_reading_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bcode.toml");
    std::fs::write(&path, "[worktree]\nbranch_prefix = 'me/'\n").unwrap();
    let mut environment = bcode_config::ConfigEnvironmentSnapshot::isolated(directory.path());
    environment.set_var("BCODE_CONFIG", &path);
    let choice = bcode_config::startup::StartupSelection {
        settings: [("region".to_owned(), "eu-west-1".to_owned())].into(),
        ..bcode_config::startup::StartupSelection::new("bcode.fake-provider", "fake-echo")
    };
    let state = bcode_config::startup::path_with_environment(&environment);
    bcode_config::startup::save_to(&state, &choice).unwrap();
    let overrides = bcode_config::ConfigLoadOverrides {
        env_config_path: Some(path.clone()),
        ..Default::default()
    };
    let (mut config, launch) =
        bcode_config::recovery::load_config_with_recovery_context(&environment, &overrides)
            .unwrap();
    assert!(config.startup_selection_applied);
    // The daemon's copy of a client's configuration has no provenance of its own.
    config.startup_selection_applied = false;
    let selection = SessionModelSelection {
        provider_plugin_id: Some("bcode.fake-provider".into()),
        model_id: Some("fake-echo".into()),
        provider_context: bcode_provider_auth::recovery::resolve(&config, None, None, None)
            .unwrap(),
        ..Default::default()
    };
    let descriptor = crate::execution_descriptor_with_recipe(&selection, &config, Some(&launch))
        .unwrap_or_else(|error| panic!("{}", error.reason()));
    std::fs::remove_file(&state).unwrap();
    // As a session or a workflow stores it.
    let stored = serde_json::to_string(&descriptor).unwrap();
    let descriptor: bcode_session_models::SubmissionExecutionDescriptor =
        serde_json::from_str(&stored).unwrap();
    let recover = |descriptor: &bcode_session_models::SubmissionExecutionDescriptor| {
        verified_submission_runtime_context(
            descriptor,
            directory.path(),
            &bcode_config::ConfigRecoveryConfig::default(),
        )
    };
    let recovered = recover(&descriptor).unwrap();
    assert_eq!(recovered.selected_model_id.as_deref(), Some("fake-echo"));
    assert_eq!(recovered.provider_context.settings["region"], "eu-west-1");
    assert_eq!(file_for_commands(&recovered), Some(path));
    // A build that does not know the field drops it, and refuses instead of guessing.
    let older = bcode_session_models::SubmissionExecutionDescriptor {
        startup_selection: None,
        ..descriptor
    };
    assert!(matches!(
        recover(&older),
        Err(bcode_session_models::SubmissionContextIssue::Incompatible)
    ));
}

/// The configuration file that commands get in a session with this context.
fn file_for_commands(context: &ClientRuntimeContext) -> Option<std::path::PathBuf> {
    let entry = crate::bcode_cli::host_context_entry(
        None,
        Path::new("/state"),
        None,
        context.config_launch.as_deref(),
        bcode_session_models::SessionId::new(),
    );
    serde_json::from_value::<bcode_tool::ToolBcodeRuntimeContext>(entry.payload)
        .unwrap()
        .config_file
}

fn recovery_fixture(
    directory: &Path,
) -> (
    bcode_config::BcodeConfig,
    ClientRuntimeContext,
    bcode_session_models::SubmissionExecutionDescriptor,
) {
    recovery_fixture_with(directory, &[])
}

pub fn recovery_fixture_with(
    directory: &Path,
    settings: &[(&str, &str)],
) -> (
    bcode_config::BcodeConfig,
    ClientRuntimeContext,
    bcode_session_models::SubmissionExecutionDescriptor,
) {
    let mut config = bcode_config::BcodeConfig::default();
    for (key, value) in settings {
        config
            .model
            .settings
            .insert((*key).to_owned(), (*value).to_owned());
    }
    recovery_fixture_from(directory, config)
}

/// A client that was launched with `config`, and what its submissions record.
pub fn recovery_fixture_from(
    directory: &Path,
    mut config: bcode_config::BcodeConfig,
) -> (
    bcode_config::BcodeConfig,
    ClientRuntimeContext,
    bcode_session_models::SubmissionExecutionDescriptor,
) {
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    // fake-echo has no cache protocol; this fixture exercises queue recovery.
    config.model.prompt_cache.mode = bcode_model::PromptCacheMode::Off;
    config
        .model
        .settings
        .insert("fake_turn_delay_ms".into(), "10".into());
    let path = directory.join("original.toml");
    std::fs::write(
        &path,
        bcode_config::encode_effective_config(&config).unwrap(),
    )
    .unwrap();
    let launch = bcode_config::ConfigLaunchContext {
        recovery_sources: Some(bcode_config::recovery::ConfigRecoverySources {
            cwd: directory.to_owned(),
            exclusive_config_path: Some(path),
            ..Default::default()
        }),
        ..Default::default()
    };
    let context = bcode_provider_auth::recovery::resolve(&config, None, None, None).unwrap();
    let selection = SessionModelSelection {
        provider_plugin_id: Some("bcode.fake-provider".into()),
        model_id: Some("fake-echo".into()),
        provider_context: context.clone(),
        ..Default::default()
    };
    let descriptor = submission_execution_descriptor_with_recipe(
        &selection,
        &config,
        &TurnExecutionOptions::default(),
        Some(&launch),
    )
    .unwrap();
    let runtime = ClientRuntimeContext {
        config_launch: Some(Box::new(launch)),
        working_directory: Some(directory.to_owned()),
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(&config).unwrap(),
        )),
        selected_provider_plugin_id: selection.provider_plugin_id,
        selected_model_id: selection.model_id,
        provider_context: context,
        ..Default::default()
    };
    (config, runtime, descriptor)
}

pub async fn wait_for_terminals(
    state: &ServerState,
    session_id: SessionId,
    count: usize,
) -> Vec<bcode_session_models::SessionEvent> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let history = state.sessions.session_history(session_id).await.unwrap();
            if history
                .iter()
                .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
                .count()
                >= count
            {
                return history;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued provider turns terminalize")
}

#[test]
fn persistent_restart_dispatches_two_original_recipes_once_in_fifo_order() {
    run_runtime_test(persistent_restart_dispatches_two_original_recipes_once_in_fifo_order_inner());
}

async fn restarted_fifo_fixture() -> (
    tempfile::TempDir,
    Arc<ServerState>,
    SessionId,
    SubmissionRecord,
    SubmissionRecord,
) {
    let directory = tempfile::tempdir().unwrap();
    let (_config, _runtime, mut descriptor) = recovery_fixture(directory.path());
    descriptor.reasoning = Some(bcode_session_models::TurnReasoningOptions {
        effort: Some("high".into()),
        summary: Some("auto".into()),
    });
    let root = directory.path().join("sessions");
    let original = SessionManager::persistent(&root).unwrap();
    let session = original
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let initial = crate::tests::test_server_state_with_fake_provider(original);
    let mut first = pending(&initial, session.id, "one", false).await;
    // Create the second through the durable contract with its captured original descriptor.
    let second = initial
        .sessions
        .accept_submission(
            session.id,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId("two".into()),
                client_id: ClientId::new(),
                text: "original two".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId("turn-two".into()),
                },
                execution_descriptor: Some(Box::new(descriptor.clone())),
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    initial
        .sessions
        .authorize_submission_recovery(
            session.id,
            first.receipt.submission_id.clone(),
            first.receipt.accepted_event_sequence,
            "original-context".into(),
            descriptor,
        )
        .await
        .unwrap();
    first = initial
        .sessions
        .submission(session.id, first.receipt.submission_id.clone())
        .await
        .unwrap()
        .unwrap();
    // A later explicit choice survives restart but cannot retarget accepted input.
    initial
        .sessions
        .append_model_changed(
            session.id,
            "unavailable.sticky-provider".into(),
            "sticky-model-b".into(),
            bcode_session_models::ModelSelectionSource::UserExplicit,
        )
        .await
        .unwrap();
    initial
        .sessions
        .release_idle_session_resources(session.id)
        .await
        .unwrap();
    drop(initial);
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(
        SessionManager::persistent(&root).unwrap(),
    ));
    assert_eq!(
        state
            .sessions
            .current_runtime_selection(session.id)
            .await
            .unwrap()
            .model_id
            .as_deref(),
        Some("sticky-model-b")
    );
    (directory, state, session.id, first, second)
}

async fn assert_restarted_selection(
    state: &Arc<ServerState>,
    session_id: SessionId,
    first: &SubmissionRecord,
) {
    let mut trigger = state
        .sessions
        .session_events_range(
            session_id,
            first.receipt.accepted_event_sequence,
            first.receipt.accepted_event_sequence,
            1,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
    trigger.kind = SessionEventKind::SubmissionActivated {
        submission_id: first.receipt.submission_id.clone(),
        turn_id: first.submission.target.turn_id().clone(),
        client_id: first.submission.client_id,
        text: first.submission.text.clone(),
        admission: first.submission.admission.clone(),
    };
    let original = crate::submission_bound_model_selection(state, session_id, &trigger, None)
        .await
        .unwrap();
    assert_eq!(
        original.provider_plugin_id.as_deref(),
        Some("bcode.fake-provider")
    );
    assert_eq!(original.model_id.as_deref(), Some("fake-echo"));
    assert_eq!(original.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(original.reasoning_summary.as_deref(), Some("auto"));
    let verified = crate::resolve_submission_context(
        state,
        session_id,
        first.effective_execution_descriptor().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(original.provider_context, verified.provider_context);
    let mut conflicting_submission = first.submission.clone();
    conflicting_submission.id = bcode_session_models::SubmissionId("conflicting-admission".into());
    conflicting_submission.target = SubmissionTarget::OwnTurn {
        turn_id: bcode_session_models::TurnId("conflicting-turn".into()),
    };
    conflicting_submission.admission.execution.model_id = Some("immutable-other-model".into());
    conflicting_submission.execution_descriptor = first
        .effective_execution_descriptor()
        .cloned()
        .map(Box::new);
    let conflict_id = conflicting_submission.id.clone();
    state
        .sessions
        .accept_submission(session_id, conflicting_submission.clone())
        .await
        .unwrap();
    let mut conflicting = trigger.clone();
    conflicting.kind = SessionEventKind::SubmissionActivated {
        submission_id: conflict_id.clone(),
        turn_id: conflicting_submission.target.turn_id().clone(),
        client_id: conflicting_submission.client_id,
        text: conflicting_submission.text,
        admission: conflicting_submission.admission,
    };
    assert!(
        crate::submission_bound_model_selection(state, session_id, &conflicting, None)
            .await
            .is_err()
    );
    state
        .sessions
        .cancel_submission(session_id, conflict_id)
        .await
        .unwrap();
}

async fn persistent_restart_dispatches_two_original_recipes_once_in_fifo_order_inner() {
    let (_directory, state, session_id, first, second) = Box::pin(restarted_fifo_fixture()).await;
    Box::pin(assert_restarted_selection(&state, session_id, &first)).await;
    let _handle = live_submission_runtime(&state, session_id).await;
    let history = wait_for_terminals(&state, session_id, 2).await;
    let activations = history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SubmissionActivated { submission_id, .. } => {
                Some(submission_id.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        activations,
        vec![first.receipt.submission_id, second.receipt.submission_id]
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
            .count(),
        2
    );
    assert!(
        history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::ModelTurnFinished { outcome, .. } => Some(outcome),
                _ => None,
            })
            .all(|outcome| outcome == &crate::ModelTurnOutcome::Completed),
        "terminal evidence: {:?}",
        history
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
            .collect::<Vec<_>>()
    );
    assert!(status(&state, session_id).await.unwrap().oldest.is_none());
    state.request_shutdown();
}

pub fn run_runtime_test(future: impl std::future::Future<Output = ()> + Send + 'static) {
    std::thread::Builder::new()
        .name("queued-recovery-lifecycle".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(future);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn persistent_blocked_head_requires_exact_confirmation_and_duplicate_does_not_reactivate() {
    run_runtime_test(
        persistent_blocked_head_requires_exact_confirmation_and_duplicate_does_not_reactivate_inner(
        ),
    );
}

async fn blocked_head_fixture() -> (
    tempfile::TempDir,
    Arc<ServerState>,
    SessionId,
    ClientId,
    SubmissionRecord,
) {
    let directory = tempfile::tempdir().unwrap();
    let (_config, runtime, descriptor) = recovery_fixture(directory.path());
    let root = directory.path().join("sessions");
    let original = SessionManager::persistent(&root).unwrap();
    let session = original
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let initial = crate::tests::test_server_state_with_fake_provider(original);
    let first = pending(&initial, session.id, "blocked-head", false).await;
    initial
        .sessions
        .accept_submission(
            session.id,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId("after-head".into()),
                client_id: ClientId::new(),
                text: "after head".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId("after-head-turn".into()),
                },
                execution_descriptor: Some(Box::new(descriptor)),
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    initial
        .sessions
        .release_idle_session_resources(session.id)
        .await
        .unwrap();
    drop(initial);
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(
        SessionManager::persistent(&root).unwrap(),
    ));
    let client = ClientId::new();
    state
        .set_client_runtime_context(client, Some(runtime))
        .await;
    (directory, state, session.id, client, first)
}

async fn persistent_blocked_head_requires_exact_confirmation_and_duplicate_does_not_reactivate_inner()
 {
    let (_directory, state, session_id, client, first) = Box::pin(blocked_head_fixture()).await;
    let _handle = live_submission_runtime(&state, session_id).await;
    // The user's own input without a context is never guessed; the input behind it runs.
    let history = wait_for_terminals(&state, session_id, 1).await;
    assert_eq!(activated(&history), ["after-head"]);
    let observed = status(&state, session_id).await.unwrap();
    assert_eq!(
        observed.blocker,
        Some(SubmissionQueueBlocker::MissingContext)
    );
    assert_eq!(
        observed.oldest.unwrap().receipt.submission_id,
        first.receipt.submission_id
    );
    let confirmation = prepare(
        &state,
        session_id,
        client,
        first.receipt.submission_id.clone(),
        first.receipt.accepted_event_sequence,
    )
    .await
    .unwrap();
    let mut outdated = confirmation.clone();
    outdated.expected_accepted_sequence += 1;
    assert!(
        resume(
            &state,
            session_id,
            client,
            outdated,
            "stale-operation".into()
        )
        .await
        .is_err()
    );
    let result = resume(
        &state,
        session_id,
        client,
        confirmation.clone(),
        "resume-operation".into(),
    )
    .await
    .unwrap();
    assert!(!result.duplicate);
    let history = wait_for_terminals(&state, session_id, 2).await;
    let retry = resume(
        &state,
        session_id,
        client,
        confirmation,
        "resume-operation".into(),
    )
    .await
    .unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.record, result.record);
    let current = state.sessions.session_history(session_id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e.kind, SessionEventKind::SubmissionActivated { .. }))
            .count(),
        2
    );
    assert_eq!(
        current
            .iter()
            .filter(|e| matches!(e.kind, SessionEventKind::SubmissionActivated { .. }))
            .count(),
        2
    );
    state.request_shutdown();
}

async fn orphaned_permission_fixture(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    directory: &Path,
) {
    let model = bcode_session_models::WorkId::new(format!("model_{turn_id}"));
    state
        .sessions
        .append_event(
            session_id,
            SessionEventKind::RuntimeWorkStarted {
                work_id: model.clone(),
                kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
                label: format!("model turn {turn_id}"),
                parent_work_id: None,
                started_at_ms: Some(1),
                cancellable: true,
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .append_event(
            session_id,
            SessionEventKind::PositionedToolCallRequested {
                turn_id: turn_id.to_owned(),
                output_position: bcode_session_models::TurnOutputPosition::new(0),
                tool_call_id: "interrupted-call".into(),
                producer_plugin_id: Some("example".into()),
                tool_name: "example.write".into(),
                arguments_json: "{}".into(),
                working_directory: Some(directory.to_owned()),
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .append_event(
            session_id,
            SessionEventKind::RuntimeWorkStarted {
                work_id: bcode_session_models::WorkId::new("tool_interrupted-call"),
                kind: bcode_session_models::RuntimeWorkKind::Tool,
                label: "example.write".into(),
                parent_work_id: Some(model),
                started_at_ms: Some(2),
                cancellable: true,
                tool_call_id: Some("interrupted-call".into()),
                plugin_id: None,
                service_interface: None,
                operation: None,
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .append_permission_requested(
            session_id,
            SessionEventKind::PermissionRequested {
                permission_id: "orphaned-permission".into(),
                tool_call_id: "interrupted-call".into(),
                producer_plugin_id: Some("example".into()),
                tool_name: "example.write".into(),
                arguments_json: "{}".into(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: None,
            },
        )
        .await
        .unwrap();
}

async fn assert_no_recovery_mutation(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
) {
    let generation = state
        .sessions
        .current_session_generation(session_id)
        .await
        .unwrap();
    assert!(
        !crate::submission_recovery::end_interrupted_turn(state, session_id, turn_id)
            .await
            .unwrap()
    );
    assert_eq!(
        state
            .sessions
            .current_session_generation(session_id)
            .await
            .unwrap(),
        generation
    );
}

#[tokio::test]
async fn interrupted_turn_can_be_explicitly_ended_without_replaying_tools_or_losing_fifo() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("sessions");
    let sessions = SessionManager::persistent(root.clone()).unwrap();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let first = pending(&state, session.id, "orphaned", false).await;
    state
        .sessions
        .activate_submission(session.id, first.receipt.submission_id.clone())
        .await
        .unwrap();
    let turn_id = first.submission.target.turn_id().0.clone();
    orphaned_permission_fixture(&state, session.id, &turn_id, directory.path()).await;
    let later = pending(&state, session.id, "preserved-followup", false).await;
    assert_no_recovery_mutation(&state, session.id, "wrong-turn").await;
    assert!(
        crate::session_operations::cancel_turn(
            &state,
            session.id,
            false,
            ClientId::new(),
            Some(turn_id.clone())
        )
        .await
        .unwrap()
    );
    assert_eq!(
        status(&state, session.id).await.unwrap().oldest,
        Some(later.clone())
    );
    assert_eq!(
        state.sessions.active_tool_runs(session.id).await.unwrap(),
        [] as [bcode_session::db::ToolRun; 0]
    );
    assert_eq!(
        state
            .sessions
            .active_runtime_work(session.id)
            .await
            .unwrap(),
        [] as [bcode_session::db::RuntimeWorkProjection; 0]
    );
    let history = state.sessions.session_history(session.id).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::SubmissionActivated { .. }))
            .count(),
        1
    );
    assert_eq!(history.iter().filter(|event| matches!(&event.kind, SessionEventKind::ToolInvocationResultRecorded { record } if record.invocation_id == "interrupted-call" && record.is_error)).count(), 1);
    assert!(history.iter().any(|event| matches!(&event.kind, SessionEventKind::PermissionResolved { permission_id, approved: false } if permission_id == "orphaned-permission")));
    assert_eq!(history.iter().filter(|event| matches!(&event.kind, SessionEventKind::ModelTurnFinished { turn_id: id, outcome: bcode_session_models::ModelTurnOutcome::Cancelled, .. } if id == &turn_id)).count(), 1);
    assert_no_recovery_mutation(&state, session.id, &turn_id).await;
    state.request_shutdown();
    drop(state);
    let sessions = SessionManager::persistent(root).unwrap();
    let recovered = sessions
        .submission_queue_status(session.id)
        .await
        .unwrap()
        .oldest
        .unwrap();
    assert_eq!(recovered.receipt, later.receipt);
    assert_eq!(recovered.submission, later.submission);
    assert_eq!(recovered.status, SubmissionStatus::Pending);
}

#[tokio::test]
async fn interrupted_recovery_refuses_live_execution_and_incomplete_invocation_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let first = pending(&state, session.id, "not-safe", false).await;
    state
        .sessions
        .activate_submission(session.id, first.receipt.submission_id)
        .await
        .unwrap();
    let turn_id = first.submission.target.turn_id().0.clone();
    let runtime = live_submission_runtime(&state, session.id).await;
    *runtime.phase.lock().await = crate::SessionRuntimePhase::PreparingModelRequest;
    let generation = state
        .sessions
        .current_session_generation(session.id)
        .await
        .unwrap();
    assert!(
        crate::submission_recovery::end_interrupted_turn(&state, session.id, &turn_id)
            .await
            .is_err()
    );
    assert_eq!(
        state
            .sessions
            .current_session_generation(session.id)
            .await
            .unwrap(),
        generation
    );
    *runtime.phase.lock().await = crate::SessionRuntimePhase::Idle;
    state
        .sessions
        .append_event(
            session.id,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "unattributed".into(),
                tool_name: "example.write".into(),
                arguments_json: "{}".into(),
                producer_plugin_id: None,
                working_directory: None,
            },
        )
        .await
        .unwrap();
    let generation = state
        .sessions
        .current_session_generation(session.id)
        .await
        .unwrap();
    assert!(
        crate::submission_recovery::end_interrupted_turn(&state, session.id, &turn_id)
            .await
            .is_err()
    );
    assert_eq!(
        state
            .sessions
            .current_session_generation(session.id)
            .await
            .unwrap(),
        generation
    );
    // Recovery appends cannot silently rebase across unrelated canonical changes.
    assert!(
        state
            .sessions
            .append_event_at_generation(
                session.id,
                SessionEventKind::SystemMessage {
                    text: "must not append".into()
                },
                generation - 1
            )
            .await
            .is_err()
    );
    assert_eq!(
        state
            .sessions
            .current_session_generation(session.id)
            .await
            .unwrap(),
        generation
    );
    state.request_shutdown();
}

#[tokio::test]
async fn interrupted_recovery_work_is_bounded_and_overflow_does_not_mutate() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let first = pending(&state, session.id, "overflow", false).await;
    state
        .sessions
        .activate_submission(session.id, first.receipt.submission_id)
        .await
        .unwrap();
    let turn_id = first.submission.target.turn_id().0.clone();
    for index in 0..140 {
        state
            .sessions
            .append_event(
                session.id,
                SessionEventKind::PositionedToolCallRequested {
                    turn_id: turn_id.clone(),
                    output_position: bcode_session_models::TurnOutputPosition::new(index),
                    tool_call_id: format!("call-{index}"),
                    producer_plugin_id: Some("example".into()),
                    tool_name: "example.write".into(),
                    arguments_json: "{}".into(),
                    working_directory: Some(directory.path().to_owned()),
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(
        state
            .sessions
            .interrupted_recovery_work(session.id)
            .await
            .unwrap()
            .tools
            .len(),
        129
    );
    let generation = state
        .sessions
        .current_session_generation(session.id)
        .await
        .unwrap();
    assert!(
        crate::submission_recovery::end_interrupted_turn(&state, session.id, &turn_id)
            .await
            .is_err()
    );
    let observed_generation = state
        .sessions
        .current_session_generation(session.id)
        .await
        .unwrap();
    drop(state);
    assert_eq!(observed_generation, generation);
}

#[tokio::test]
async fn activated_crash_is_a_blocker_not_permission_to_replay_or_run_later_input() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let first = pending(&state, session.id, "activated-before-provider", false).await;
    state
        .sessions
        .activate_submission(session.id, first.receipt.submission_id.clone())
        .await
        .unwrap();
    let later = pending(&state, session.id, "must-not-pass", false).await;
    assert_eq!(
        status(&state, session.id).await.unwrap().blocker,
        Some(SubmissionQueueBlocker::InterruptedTurn)
    );
    assert!(
        next_pending_submission_command(&state, session.id, &mut None, &mut Vec::new())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        cancel(
            &state,
            session.id,
            first.receipt.submission_id.clone(),
            first.receipt.accepted_event_sequence,
            "cannot-cancel-activated".into()
        )
        .await
        .is_err()
    );
    assert_eq!(
        state
            .sessions
            .submission(session.id, later.receipt.submission_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        SubmissionStatus::Pending
    );
    assert!(
        !state
            .sessions
            .session_history(session.id)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
    );
    drop(state);
}

#[test]
fn a_recipe_gives_a_caller_without_runtime_context_the_launching_clients_model() {
    run_runtime_test(
        a_recipe_gives_a_caller_without_runtime_context_the_launching_clients_model_inner(),
    );
}

async fn a_recipe_gives_a_caller_without_runtime_context_the_launching_clients_model_inner() {
    use crate::session_operations::{SubmitTurnError, submit_turn};
    let directory = tempfile::tempdir().unwrap();
    // Only the recipe's configuration makes the fake provider expect a credential it never
    // gets, so a turn failing that way ran with the recipe and not the daemon's defaults.
    let (_config, _runtime, recipe) = recovery_fixture_with(
        directory.path(),
        &[("fake_expected_access_token", "only-in-the-recipe")],
    );
    let sessions = SessionManager::default();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    // The daemon has no model configured: only the recipe can make the turn run.
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let submit = |recipe: Option<bcode_session_models::SubmissionExecutionDescriptor>,
                  key: &str| {
        let state = Arc::clone(&state);
        let admission = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "bcode.workflow".into(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some(key.to_owned()),
            execution_recipe: recipe.map(Box::new),
            ..Default::default()
        };
        async move {
            let mut ownership = None;
            let admitted = submit_turn(
                &state,
                session.id,
                ClientId::new(),
                "hello".into(),
                admission,
                &mut ownership,
            )
            .await;
            drop(ownership);
            admitted
        }
    };
    assert!(submit(Some(recipe.clone()), "with-recipe").await.is_ok());
    let history = wait_for_terminals(&state, session.id, 1).await;
    let outcomes = history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::ModelTurnFinished {
                outcome, message, ..
            } => Some((*outcome, message.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(
            outcomes.as_slice(),
            [(outcome, Some(message))]
                if outcome != &crate::ModelTurnOutcome::Completed
                    && message.contains("unexpected credentials")
        ),
        "the recipe's configuration ran the turn: {outcomes:?}"
    );
    let persisted = serde_json::to_string(&history).unwrap();
    assert!(
        !persisted.contains("execution_recipe"),
        "the recipe is request-only and never persisted"
    );

    assert_daemon_configuration_runs_turns_without_a_recipe(&state, directory.path()).await;

    let mut changed = recipe;
    changed.version += 1;
    let refused = submit(Some(changed), "unsupported").await;
    assert!(
        matches!(
            refused,
            Err(SubmitTurnError::Admission(
                bcode_session::SessionError::TurnAdmission(
                    bcode_session_models::TurnAdmissionMetadataError::ExecutionRecipeIncompatible
                )
            ))
        ),
        "a recipe this build cannot use refuses the turn"
    );
    state.request_shutdown();
}

#[test]
fn commands_get_their_callers_selection_or_why_it_cannot_be_recorded() {
    run_runtime_test(commands_get_their_callers_selection_or_why_it_cannot_be_recorded_inner());
}

async fn commands_get_their_callers_selection_or_why_it_cannot_be_recorded_inner() {
    let directory = tempfile::tempdir().unwrap();
    let (_config, runtime, recipe) = recovery_fixture(directory.path());
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(
        SessionManager::default(),
    ));
    let recorded = ClientId::new();
    state
        .set_client_runtime_context(recorded, Some(runtime.clone()))
        .await;
    assert_eq!(
        crate::caller_execution(&state, recorded, None).await,
        Some(bcode_command::CallerExecution::Recipe {
            recipe: Box::new(recipe)
        })
    );
    let account = ClientId::new();
    let mut with_account = runtime;
    with_account.provider_context.account_reference = Some("openai-2".into());
    state
        .set_client_runtime_context(account, Some(with_account))
        .await;
    assert!(
        matches!(
            crate::caller_execution(&state, account, None).await,
            Some(bcode_command::CallerExecution::Unavailable { reason })
                if reason.contains("account")
        ),
        "an account selection is reported, never replaced by the daemon's configuration"
    );
    assert_eq!(
        crate::caller_execution(&state, ClientId::new(), None).await,
        None,
        "a client without its own configuration has no selection to record"
    );
    state.request_shutdown();
}

/// Without a recipe, a caller without runtime context gets the daemon's configuration.
async fn assert_daemon_configuration_runs_turns_without_a_recipe(
    state: &Arc<ServerState>,
    directory: &Path,
) {
    use crate::session_operations::submit_turn;
    let baseline = state
        .sessions
        .create_session(None, directory.to_owned())
        .await
        .unwrap();
    let mut ownership = None;
    let admitted = submit_turn(
        state,
        baseline.id,
        ClientId::new(),
        "hello".into(),
        bcode_session_models::TurnAdmissionMetadata::default(),
        &mut ownership,
    )
    .await;
    drop(ownership);
    assert!(admitted.is_ok());
    let history = wait_for_terminals(state, baseline.id, 1).await;
    assert!(
        history.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::ModelTurnFinished {
                outcome: crate::ModelTurnOutcome::Completed,
                ..
            }
        )),
        "without the recipe the daemon's own configuration runs the turn"
    );
}

/// Submissions activated in `history`, in activation order.
fn activated(history: &[bcode_session_models::SessionEvent]) -> Vec<&str> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SubmissionActivated { submission_id, .. } => {
                Some(submission_id.0.as_str())
            }
            _ => None,
        })
        .collect()
}

/// Accept `id` in `session_id`; `origin` attributes it to a producer, `steers` targets a turn.
pub async fn accept(
    state: &ServerState,
    session_id: SessionId,
    id: &str,
    origin: bool,
    steers: Option<&str>,
    descriptor: Option<&bcode_session_models::SubmissionExecutionDescriptor>,
) -> SubmissionRecord {
    let turn_id = bcode_session_models::TurnId(
        steers.map_or_else(|| format!("turn-{id}"), ToOwned::to_owned),
    );
    state
        .sessions
        .accept_submission(
            session_id,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId(id.into()),
                client_id: ClientId::new(),
                text: format!("input {id}"),
                admission: bcode_session_models::TurnAdmissionMetadata {
                    origin: origin.then(|| bcode_session_models::TurnOrigin {
                        producer: "bcode.harness".into(),
                        correlation_id: Some(id.into()),
                        display_label: None,
                    }),
                    ..Default::default()
                },
                requested_placement: if steers.is_some() {
                    bcode_session_models::SubmissionPlacement::Steer
                } else {
                    bcode_session_models::SubmissionPlacement::FollowUp
                },
                target: if steers.is_some() {
                    SubmissionTarget::Steering { turn_id }
                } else {
                    SubmissionTarget::OwnTurn { turn_id }
                },
                execution_descriptor: descriptor.cloned().map(Box::new),
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap()
}

/// A stored session whose submission `user` ran with a recipe and was steered by a
/// notification before it finished. No client is connected.
async fn steered_turn_fixture() -> (
    tempfile::TempDir,
    Arc<ServerState>,
    SessionId,
    bcode_session_models::SubmissionExecutionDescriptor,
) {
    let directory = tempfile::tempdir().unwrap();
    let (_config, _runtime, descriptor) = recovery_fixture(directory.path());
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let session = sessions
        .create_session(None, directory.path().to_owned())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    state.share(&state);
    let user = accept(&state, session.id, "user", false, None, Some(&descriptor)).await;
    state
        .sessions
        .activate_submission(session.id, user.receipt.submission_id)
        .await
        .unwrap();
    crate::append_model_runtime_work_started_event(
        &state,
        session.id,
        bcode_session_models::WorkId::new("model_turn-user"),
        "turn-user".into(),
        Arc::new(crate::TurnCancelState::default()),
    )
    .await;
    let steer = accept(
        &state,
        session.id,
        "notification:steer",
        true,
        Some("turn-user"),
        None,
    )
    .await;
    state
        .sessions
        .activate_submission(session.id, steer.receipt.submission_id)
        .await
        .unwrap();
    state
        .sessions
        .append_model_turn_finished(
            session.id,
            "turn-user".into(),
            crate::ModelTurnOutcome::Completed,
            None,
        )
        .await
        .unwrap();
    state
        .runtime_work
        .finish(
            session.id,
            &bcode_session_models::WorkId::new("model_turn-user"),
        )
        .await;
    (directory, state, session.id, descriptor)
}

#[test]
fn a_notification_after_a_steered_turn_runs_with_that_turns_recipe() {
    run_runtime_test(async {
        let (_directory, state, session_id, descriptor) = Box::pin(steered_turn_fixture()).await;
        let delivery = crate::session_notifications::deliver(
            &state,
            session_id,
            crate::session_notifications::SessionNotification {
                producer: "bcode.harness".into(),
                idempotency_key: "settled".into(),
                text: "child settled".into(),
                display_label: "Update".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(delivery, crate::session_notifications::Delivery::FollowUp);
        let id = crate::session_notifications::submission_id("bcode.harness", "settled");
        let record = state
            .sessions
            .submission(session_id, id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.submission.execution_descriptor.as_deref(),
            Some(&descriptor),
            "the originating submission's recipe, not the steer's missing one"
        );
        let history = wait_for_terminals(&state, session_id, 2).await;
        assert_eq!(activated(&history).last(), Some(&id.0.as_str()));
        state.request_shutdown();
    });
}

#[test]
fn a_notification_after_a_long_turn_still_finds_its_recipe() {
    run_runtime_test(async {
        let (_directory, state, session_id, descriptor) = Box::pin(steered_turn_fixture()).await;
        // More history than the bounded tail read holds, so the turn's start is out of reach.
        for index in 0..300 {
            state
                .sessions
                .append_event(
                    session_id,
                    bcode_session_models::SessionEventKind::SkillDeactivated {
                        skill_id: bcode_skill_models::SkillId::new("long-turn"),
                        deactivated_at_ms: index,
                    },
                )
                .await
                .unwrap();
        }
        let delivery = crate::session_notifications::deliver(
            &state,
            session_id,
            crate::session_notifications::SessionNotification {
                producer: "bcode.harness".into(),
                idempotency_key: "late".into(),
                text: "child settled".into(),
                display_label: "Update".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(delivery, crate::session_notifications::Delivery::FollowUp);
        let record = state
            .sessions
            .submission(
                session_id,
                crate::session_notifications::submission_id("bcode.harness", "late"),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.submission.execution_descriptor.as_deref(),
            Some(&descriptor)
        );
        state.request_shutdown();
    });
}

#[test]
fn stored_follow_ups_without_a_recipe_run_in_order_with_the_sessions_latest_one() {
    run_runtime_test(async {
        let (_directory, state, session_id, descriptor) = Box::pin(steered_turn_fixture()).await;
        let stuck = accept(&state, session_id, "notification:stuck", true, None, None).await;
        accept(&state, session_id, "follow-up:stuck", true, None, None).await;
        accept(&state, session_id, "behind", false, None, Some(&descriptor)).await;
        // An earlier build already gave up on the first one.
        state
            .sessions
            .observe_submission_context(
                session_id,
                stuck.receipt.submission_id.clone(),
                bcode_session_models::SubmissionContextIssue::Unavailable,
            )
            .await
            .unwrap();
        let _runtime = live_submission_runtime(&state, session_id).await;
        let history = wait_for_terminals(&state, session_id, 4).await;
        assert_eq!(
            activated(&history)[2..],
            ["notification:stuck", "follow-up:stuck", "behind"]
        );
        let record = state
            .sessions
            .submission(session_id, stuck.receipt.submission_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.submission, stuck.submission,
            "accepted input is kept"
        );
        assert_eq!(record.effective_execution_descriptor(), Some(&descriptor));
        assert!(status(&state, session_id).await.unwrap().oldest.is_none());
        state.request_shutdown();
    });
}

#[test]
fn a_follow_up_never_borrows_a_recipe_older_than_the_users_latest_settings() {
    run_runtime_test(async {
        let (_directory, state, session_id, descriptor) = Box::pin(steered_turn_fixture()).await;
        // The user's latest turn ran with settings that have no recipe.
        let latest = accept(&state, session_id, "unrecorded", false, None, None).await;
        state
            .sessions
            .activate_submission(session_id, latest.receipt.submission_id)
            .await
            .unwrap();
        state
            .sessions
            .append_model_turn_finished(
                session_id,
                "turn-unrecorded".into(),
                crate::ModelTurnOutcome::Completed,
                None,
            )
            .await
            .unwrap();
        let stuck = accept(&state, session_id, "notification:stuck", true, None, None).await;
        accept(&state, session_id, "behind", false, None, Some(&descriptor)).await;
        let _runtime = live_submission_runtime(&state, session_id).await;
        let history = wait_for_terminals(&state, session_id, 3).await;
        assert_eq!(activated(&history).last(), Some(&"behind"));
        let record = state
            .sessions
            .submission(session_id, stuck.receipt.submission_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, SubmissionStatus::Pending);
        assert!(record.recovery_authorization.is_none());
        state.request_shutdown();
    });
}

#[tokio::test]
async fn an_unresolved_activation_outranks_older_input_that_was_passed_over() {
    let directory = tempfile::tempdir().unwrap();
    for sessions in [
        SessionManager::default(),
        SessionManager::persistent(directory.path()).unwrap(),
    ] {
        let session = sessions
            .create_session(None, std::env::current_dir().unwrap())
            .await
            .unwrap();
        let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
        accept(&state, session.id, "passed-over", false, None, None).await;
        let ran = accept(&state, session.id, "ran", false, None, None).await;
        accept(&state, session.id, "later", false, None, None).await;
        state
            .sessions
            .activate_submission(session.id, ran.receipt.submission_id.clone())
            .await
            .unwrap();
        let observed = status(&state, session.id).await.unwrap();
        assert_eq!(
            observed.blocker,
            Some(SubmissionQueueBlocker::InterruptedTurn)
        );
        assert_eq!(
            observed.oldest.unwrap().receipt.submission_id,
            ran.receipt.submission_id
        );
        assert!(
            next_pending_submission_command(&state, session.id, &mut None, &mut Vec::new())
                .await
                .unwrap()
                .is_none(),
            "nothing runs around an activation without a terminal"
        );
        drop(state);
    }
}

/// A turn whose model had answered was only waiting for work to report. The next daemon ends
/// it, so its session's queue does not wait for someone to cancel it.
#[tokio::test]
async fn a_turn_interrupted_while_only_waiting_is_ended_but_unfinished_ones_are_not() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    for (answered, status_text) in [
        (true, Some("waiting for 1 background job")),
        (true, Some("")),
        (true, None),
        (false, None),
    ] {
        let waited = answered && status_text.is_some_and(|text| !text.is_empty());
        let session = state
            .sessions
            .create_session(None, directory.path().to_owned())
            .await
            .unwrap()
            .id;
        let first = pending(&state, session, "start the build", false).await;
        state
            .sessions
            .activate_submission(session, first.receipt.submission_id)
            .await
            .unwrap();
        let turn_id = first.submission.target.turn_id().0.clone();
        let mut events = vec![SessionEventKind::ModelTurnStarted {
            turn_id: turn_id.clone(),
        }];
        if answered {
            events.push(SessionEventKind::AssistantMessage {
                text: "The build is running.".into(),
            });
        }
        if let Some(message) = status_text {
            events.push(SessionEventKind::RuntimeWorkProgress {
                work_id: bcode_session_models::WorkId::new(format!("model_{turn_id}")),
                message: message.into(),
                progress_at_ms: None,
                completed_units: None,
                total_units: None,
            });
        }
        for event in events {
            state.sessions.append_event(session, event).await.unwrap();
        }
        assert_eq!(
            crate::submission_recovery::end_waiting_turn(&state, session, &turn_id)
                .await
                .unwrap(),
            waited
        );
        let expected = (!waited).then_some(SubmissionQueueBlocker::InterruptedTurn);
        assert_eq!(status(&state, session).await.unwrap().blocker, expected);
    }
    state.request_shutdown();
}

/// Opening a session after a daemon stopped reports a turn that only waited as completed.
#[tokio::test]
async fn a_turn_that_only_waited_is_not_reported_as_failed_after_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    for (status_text, expected) in [
        (
            "waiting for 1 background job",
            crate::ModelTurnOutcome::Completed,
        ),
        ("", crate::ModelTurnOutcome::Error),
    ] {
        let session = state
            .sessions
            .create_session(None, directory.path().to_owned())
            .await
            .unwrap()
            .id;
        let first = pending(&state, session, "start the build", false).await;
        state
            .sessions
            .activate_submission(session, first.receipt.submission_id)
            .await
            .unwrap();
        let turn_id = first.submission.target.turn_id().0.clone();
        let work_id = bcode_session_models::WorkId::new(format!("model_{turn_id}"));
        for event in [
            SessionEventKind::RuntimeWorkStarted {
                work_id: work_id.clone(),
                kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
                label: format!("model turn {turn_id}"),
                parent_work_id: None,
                started_at_ms: Some(1),
                cancellable: true,
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
            },
            SessionEventKind::ModelTurnStarted {
                turn_id: turn_id.clone(),
            },
            SessionEventKind::AssistantMessage {
                text: "The build is running.".into(),
            },
            SessionEventKind::RuntimeWorkProgress {
                work_id,
                message: status_text.into(),
                progress_at_ms: None,
                completed_units: None,
                total_units: None,
            },
        ] {
            state.sessions.append_event(session, event).await.unwrap();
        }
        crate::recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        let history = state.sessions.session_history(session).await.unwrap();
        let outcomes = history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::ModelTurnFinished { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, [expected]);
    }
    state.request_shutdown();
}

/// Activated input whose daemon stopped before it recorded any work, with later input behind it,
/// `before` recorded ahead of the activation and `events` since. Returns the session and the turn the input was to start.
async fn activated_without_work(
    state: &Arc<ServerState>,
    directory: &std::path::Path,
    before: Vec<SessionEventKind>,
    events: Vec<SessionEventKind>,
) -> (SessionId, String) {
    let session = state
        .sessions
        .create_session(None, directory.to_owned())
        .await
        .unwrap()
        .id;
    let first = pending(state, session, "lost", false).await;
    for event in before {
        state.sessions.append_event(session, event).await.unwrap();
    }
    state
        .sessions
        .activate_submission(session, first.receipt.submission_id)
        .await
        .unwrap();
    pending(state, session, "later", false).await;
    for event in events {
        state.sessions.append_event(session, event).await.unwrap();
    }
    (session, first.submission.target.turn_id().0.clone())
}

async fn finished_turns(
    state: &ServerState,
    session: SessionId,
) -> Vec<(String, crate::ModelTurnOutcome, Option<String>)> {
    state
        .sessions
        .session_history(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome,
                message,
            } => Some((turn_id, outcome, message)),
            _ => None,
        })
        .collect()
}

/// A daemon that stopped between activating input and starting its turn leaves no work behind.
/// The next one ends the turn as interrupted, once, and later input is no longer held back.
#[tokio::test]
async fn input_activated_right_before_a_crash_ends_as_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let renamed = SessionEventKind::SessionRenamed {
        name: Some("renamed meanwhile".into()),
    };
    let suggested = SessionEventKind::SkillSuggested {
        skill_id: bcode_skill_models::SkillId::new("review"),
        reason: Some("matched keyword 'review'".into()),
        suggested_at_ms: 1,
    };
    let since = vec![renamed, suggested];
    let (session, turn) = activated_without_work(&state, directory.path(), Vec::new(), since).await;
    for _ in 0..2 {
        crate::recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        let finished = finished_turns(&state, session).await;
        let [(turn_id, outcome, Some(message))] = finished.as_slice() else {
            panic!("one end with a message: {finished:?}");
        };
        assert_eq!(turn_id, &turn);
        assert_eq!(*outcome, crate::ModelTurnOutcome::Error);
        assert!(bcode_session_models::is_interrupted_turn_message(message));
    }
    let oldest = status(&state, session).await.unwrap().oldest.unwrap();
    assert_eq!(oldest.submission.text, "original later");
    assert_eq!(oldest.status, SubmissionStatus::Pending);
    state.request_shutdown();
}

/// Ending the other work a stopped daemon left records events after the activation. They do not
/// keep the turn that never started from ending in the same recovery.
#[tokio::test]
async fn a_turn_that_never_started_ends_beside_other_lost_work() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
    let earlier = bcode_session_models::WorkId::new("workflow_earlier");
    let started = SessionEventKind::RuntimeWorkStarted {
        work_id: earlier.clone(),
        kind: bcode_session_models::RuntimeWorkKind::Workflow,
        label: "an earlier workflow".into(),
        parent_work_id: None,
        started_at_ms: Some(1),
        cancellable: true,
        tool_call_id: None,
        plugin_id: None,
        service_interface: None,
        operation: None,
    };
    let (session, turn) =
        activated_without_work(&state, directory.path(), vec![started], Vec::new()).await;
    crate::recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    let history = state.sessions.session_history(session).await.unwrap();
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::RuntimeWorkFinished { work_id, .. } if *work_id == earlier
    )));
    let finished = finished_turns(&state, session).await;
    let [(turn_id, outcome, _)] = finished.as_slice() else {
        panic!("one end: {finished:?}");
    };
    assert_eq!(turn_id, &turn);
    assert_eq!(*outcome, crate::ModelTurnOutcome::Error);
    assert_eq!(
        status(&state, session)
            .await
            .unwrap()
            .oldest
            .unwrap()
            .status,
        SubmissionStatus::Pending
    );
    state.request_shutdown();
}

/// Input whose turn did start, or is just starting in this daemon, is not taken for lost.
#[tokio::test]
async fn activated_input_that_may_have_started_is_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(directory.path().join("sessions")).unwrap();
    let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));

    let started = SessionEventKind::ModelTurnStarted {
        turn_id: "turn-lost".into(),
    };
    let (session, _) =
        activated_without_work(&state, directory.path(), Vec::new(), vec![started]).await;
    crate::recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    assert_eq!(finished_turns(&state, session).await, []);

    let (session, _) =
        activated_without_work(&state, directory.path(), Vec::new(), Vec::new()).await;
    let runtime = crate::session_runtime_handle(&state, session).await;
    crate::set_runtime_phase(
        &runtime.phase,
        crate::SessionRuntimePhase::PreparingModelRequest,
    )
    .await;
    crate::recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    assert_eq!(finished_turns(&state, session).await, []);
    assert_eq!(
        status(&state, session).await.unwrap().blocker,
        Some(SubmissionQueueBlocker::InterruptedTurn)
    );
    state.request_shutdown();
}

/// Accept a notification in `session_id` that names a model which its latest turn does not have, so
/// that it cannot run.
async fn accept_stuck(state: &ServerState, session_id: SessionId, id: &str) -> SubmissionRecord {
    let mut record = accept(state, session_id, "unused", true, Some("turn-user"), None).await;
    let mut submission = record.submission.clone();
    submission.id = bcode_session_models::SubmissionId(id.into());
    submission.target = SubmissionTarget::OwnTurn {
        turn_id: bcode_session_models::TurnId(format!("turn-{id}")),
    };
    submission.requested_placement = bcode_session_models::SubmissionPlacement::FollowUp;
    submission.admission.execution.model_id = Some("a-model-of-before".into());
    let sessions = &state.sessions;
    sessions
        .cancel_submission(session_id, record.receipt.submission_id)
        .await
        .unwrap();
    record = sessions
        .accept_submission(session_id, submission)
        .await
        .unwrap();
    record
}

async fn wait_until_activated(state: &ServerState, session_id: SessionId, id: &str) {
    for _ in 0..500 {
        let history = state.sessions.session_history(session_id).await.unwrap();
        if activated(&history).contains(&id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id} never ran");
}

#[test]
fn a_notification_that_cannot_run_holds_up_no_later_one() {
    run_runtime_test(async {
        let (_directory, state, session_id, _) = Box::pin(steered_turn_fixture()).await;
        let stuck = accept_stuck(&state, session_id, "notification:stuck").await;
        state
            .sessions
            .observe_submission_context(
                session_id,
                stuck.receipt.submission_id,
                bcode_session_models::SubmissionContextIssue::Unavailable,
            )
            .await
            .unwrap();
        crate::session_notifications::deliver(
            &state,
            session_id,
            crate::session_notifications::SessionNotification {
                producer: "bcode.shell".into(),
                idempotency_key: "job".into(),
                text: "a background job finished".into(),
                display_label: "Update".into(),
            },
        )
        .await
        .unwrap();
        let id = crate::session_notifications::submission_id("bcode.shell", "job");
        wait_until_activated(&state, session_id, &id.0).await;
        state.request_shutdown();
    });
}

/// The session went on with another model, so both run with the settings that it has now.
#[test]
fn what_joined_a_notification_that_turns_out_not_to_run_is_told_with_it() {
    run_runtime_test(async {
        let (_directory, state, session_id, _) = Box::pin(steered_turn_fixture()).await;
        accept_stuck(&state, session_id, "notification:stuck").await;
        let notification = crate::session_notifications::SessionNotification {
            producer: "bcode.shell".into(),
            idempotency_key: "job".into(),
            text: "a background job finished".into(),
            display_label: "Update".into(),
        };
        let delivery = crate::session_notifications::deliver(&state, session_id, notification);
        let joined = Box::pin(delivery).await.unwrap();
        assert_eq!(joined, crate::session_notifications::Delivery::Steered);
        let _runtime = live_submission_runtime(&state, session_id).await;
        let job = crate::session_notifications::submission_id("bcode.shell", "job");
        let stuck = bcode_session_models::SubmissionId("notification:stuck".into());
        for id in [job, stuck] {
            let id = crate::steering_redirect::redirect_id(&id);
            wait_until_activated(&state, session_id, &id.0).await;
        }
        let history = wait_for_terminals(&state, session_id, 3).await;
        let completed = history.iter().filter_map(|event| match &event.kind {
            SessionEventKind::ModelTurnFinished { outcome, .. } => Some(*outcome),
            _ => None,
        });
        for outcome in completed {
            assert_eq!(outcome, crate::ModelTurnOutcome::Completed);
        }
        state.request_shutdown();
    });
}
