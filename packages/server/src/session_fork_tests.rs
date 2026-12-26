//! `/fork` over real IPC, from prompts that clients submitted to a running daemon.

#![allow(
    clippy::significant_drop_tightening,
    reason = "a fixture is its daemon and must live until the test ends"
)]

use crate::plugin_context::tests::serve_fixture;
use crate::submission_recovery_tests::{
    recovery_fixture_with, run_runtime_test, wait_for_terminals,
};
use crate::{Arc, Duration, ServerState, SessionEventKind, SessionId, SessionManager};
use bcode_client::BcodeClient;
use bcode_command::application::{
    CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
};
use bcode_command::{CommandEffect, InvokeCommandResponse};
use bcode_session_models::{
    ComposerDraftScope, SessionDerivationTerminalOutcome, SessionEvent, SubmissionId,
    SubmissionPlacement, SubmissionReceipt,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

const PLUGIN: &str = "bcode.session-derivation";
const FIRST: &str = "first question";
const STEER: &str = "steer left";
const NEXT: &str = "queued one";
const LAST: &str = "queued two";
const WITHDRAWN: &str = "queued and withdrawn";

struct Fixture {
    state: Arc<ServerState>,
    client: BcodeClient,
    session_id: SessionId,
    root: PathBuf,
    /// Turns whose prompt contains `hold` stay open while this file exists.
    hold: PathBuf,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let directory = crate::tests::test_socket_dir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let hold = root.join("hold-turn");
        let (config, runtime, _) = recovery_fixture_with(
            &root,
            &[
                ("fake_turn_hold_file", hold.to_str().unwrap()),
                ("fake_turn_hold_marker", "hold"),
            ],
        );
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/session-derivation-plugin/bcode-plugin.toml"),
                    bcode_session_derivation_plugin::plugin_definition,
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                    bcode_default_agents_plugin::plugin_definition,
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                    bcode_filesystem_plugin::plugin_definition,
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap();
        let mut state = crate::tests::test_server_state_with_plugins(
            SessionManager::persistent(root.join("sessions")).unwrap(),
            plugins,
        );
        // The daemon accepts only clients that select its own plugins.
        state.startup_plugin_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &config,
            &state.default_plugin_ids,
        );
        let state = Arc::new(state);
        state.share(&state);
        let (endpoint, stop, server) = serve_fixture(Arc::clone(&state), &root);
        let client = BcodeClient::new(endpoint).with_runtime_context(Some(runtime));
        let session_id = state
            .sessions
            .create_session(Some("source".into()), root.clone())
            .await
            .unwrap()
            .id;
        Self {
            state,
            client,
            session_id,
            root,
            hold,
            stop,
            server,
            _directory: directory,
        }
    }

    async fn submit(&self, session_id: SessionId, text: &str) -> SubmissionReceipt {
        self.client
            .submit_prompt(
                session_id,
                SubmissionId(uuid::Uuid::new_v4().to_string()),
                text.into(),
                SubmissionPlacement::FollowUp,
                bcode_session_models::TurnAdmissionMetadata::default(),
            )
            .await
            .unwrap()
    }

    /// Run `first question`, then hold a turn open while one prompt steers it and others queue.
    async fn submit_every_kind(&self, held: &str) {
        self.submit(self.session_id, FIRST).await;
        wait_for_terminals(&self.state, self.session_id, 1).await;
        std::fs::write(&self.hold, "").unwrap();
        self.submit(self.session_id, held).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while self
                .state
                .session_current_turn(self.session_id)
                .await
                .is_none_or(|turn| turn.model.is_none())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("held turn runs");
        self.client
            .steer_prompt(
                self.session_id,
                SubmissionId("steer".into()),
                STEER.into(),
                bcode_session_models::TurnAdmissionMetadata::default(),
            )
            .await
            .unwrap();
        self.submit(self.session_id, NEXT).await;
        let withdrawn = self.submit(self.session_id, WITHDRAWN).await;
        self.client
            .cancel_pending_submission(
                self.session_id,
                withdrawn.submission_id,
                withdrawn.accepted_event_sequence,
                "withdraw".into(),
            )
            .await
            .unwrap();
        self.submit(self.session_id, LAST).await;
    }

    /// The ID of the one request that waits for approval.
    async fn pending_permission(&self) -> String {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let mut waiting = self.client.list_permissions().await.unwrap();
                if let Some(permission) = waiting.pop() {
                    assert_eq!(waiting.len(), 0);
                    assert_eq!(permission.session_id, self.session_id);
                    return permission.permission_id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("tool asks for approval")
    }

    async fn fork_command(&self, arguments: String) -> InvokeCommandResponse {
        let result = self
            .client
            .invoke_command(CommandInvocationRequest {
                plugin_id: PLUGIN.into(),
                invocation_id: uuid::Uuid::new_v4().to_string(),
                agent_id: None,
                launch_root: Some(self.root.clone()),
                deadline_ms: 30_000,
                command: bcode_command::InvokeCommandRequest {
                    command_id: "session-derivation.fork".into(),
                    args: BTreeMap::from([("arguments".into(), arguments)]),
                    context: Some(bcode_command::CommandInvocationContext::new(
                        Some(self.session_id),
                        &self.root,
                    )),
                },
            })
            .await;
        let CommandInvocationOutcome::Completed(response) = result.outcome else {
            panic!("/fork failed: {result:?}");
        };
        assert!(response.success, "{response:?}");
        response
    }

    /// The prompts `/fork name=…` offers, newest first.
    async fn offered(&self, name: &str) -> Vec<(u64, String)> {
        let response = self.fork_command(format!("name={name}")).await;
        let options = response
            .effects
            .iter()
            .find_map(|effect| match effect {
                CommandEffect::OpenPluginSurface { options, .. } => Some(options),
                _ => None,
            })
            .expect("prompt selector");
        assert_eq!(options["name"], name);
        options["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| {
                (
                    candidate["sequence"].as_u64().unwrap(),
                    candidate["preview"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Fork before one offered prompt, check what the new session starts with, and continue it.
    async fn assert_fork(&self, sequence: u64, prompt: &str, before: &[&str]) -> SessionId {
        let name = format!("fork before {sequence}");
        let response = self
            .fork_command(format!("name={name} sequence={sequence}"))
            .await;
        let fork = response
            .effects
            .iter()
            .find_map(|effect| match effect {
                CommandEffect::OpenSession { session_id, .. } => {
                    Some(bcode_command::session_id(*session_id))
                }
                _ => None,
            })
            .expect("fork opens");
        // Opening the fork the way a client does must not run anything of the source again.
        let mut connection = self.client.connect("fork-test").await.unwrap();
        connection.attach_session(fork).await.unwrap();
        let summary = self.state.sessions.session_summary(fork).await.unwrap();
        assert_eq!(summary.name.as_deref(), Some(name.as_str()));
        assert_eq!(
            self.client
                .composer_draft(ComposerDraftScope::Session { session_id: fork })
                .await
                .unwrap()
                .as_deref(),
            Some(prompt)
        );
        let pending = self
            .client
            .pending_submissions(fork, None, 10)
            .await
            .unwrap();
        assert_eq!(pending.records.len(), 0, "{prompt}: {pending:?}");
        let history = self.client.session_history(fork).await.unwrap();
        assert_eq!(delivered(&history), before, "prompts before {prompt}");

        self.submit(fork, "go on").await;
        let history = wait_for_terminals(&self.state, fork, terminals(&history) + 1).await;
        let mut continued = before.to_vec();
        continued.push("go on");
        assert_eq!(delivered(&history), continued);
        assert_eq!(
            answers(&history).last().map(String::as_str),
            Some("fake: go on")
        );
        fork
    }

    async fn finish(self) {
        self.stop.send(()).unwrap();
        self.server.await.unwrap();
    }
}

fn terminals(history: &[SessionEvent]) -> usize {
    history
        .iter()
        .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
        .count()
}

/// Texts of the prompts a history delivers to the model, in conversation order.
fn delivered(history: &[SessionEvent]) -> Vec<&str> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::SubmissionActivated { submission_id, .. } => {
                history.iter().find_map(|event| match &event.kind {
                    SessionEventKind::SubmissionAccepted { submission }
                        if submission.id == *submission_id =>
                    {
                        Some(submission.text.as_str())
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

/// Each permission a history requests, with the answer it records.
fn permission_answers(history: &[SessionEvent]) -> Vec<(&str, Option<bool>)> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::PermissionRequested { permission_id, .. } => Some(permission_id),
            _ => None,
        })
        .map(|requested| {
            let answer = history.iter().find_map(|event| match &event.kind {
                SessionEventKind::PermissionResolved {
                    permission_id,
                    approved,
                } if permission_id == requested => Some(*approved),
                _ => None,
            });
            (requested.as_str(), answer)
        })
        .collect()
}

fn answers(history: &[SessionEvent]) -> Vec<String> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::PositionedAssistantResponseSegment { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A prompt with a pasted image, which reaches it as the path of its stored file.
fn prompt_with_image(fixture: &Fixture) -> String {
    let image = fixture.root.join("pasted.png");
    std::fs::write(&image, b"not read by the fake provider").unwrap();
    format!("{}\nhold: what is on this picture?", image.display())
}

fn assert_offers_every_prompt(offered: &[(u64, String)], held: &str) {
    assert_eq!(
        offered.iter().map(|(_, text)| text).collect::<Vec<_>>(),
        [LAST, WITHDRAWN, NEXT, STEER, held, FIRST]
    );
}

#[test]
fn every_offered_prompt_can_be_forked_while_a_turn_runs() {
    run_runtime_test(fork_while_a_turn_runs());
}

async fn fork_while_a_turn_runs() {
    let fixture = Box::pin(Fixture::new()).await;
    let held = prompt_with_image(&fixture);
    fixture.submit_every_kind(&held).await;
    let offered = fixture.offered("my new fork").await;
    assert_offers_every_prompt(&offered, &held);
    for (sequence, prompt) in &offered {
        let before: &[&str] = match prompt.as_str() {
            FIRST => &[],
            prompt if prompt == held => &[FIRST],
            // The steering and the queue still wait, so they are nobody's past yet.
            _ => &[FIRST, &held],
        };
        fixture.assert_fork(*sequence, prompt, before).await;
    }
    fixture.finish().await;
}

#[test]
fn every_offered_prompt_can_be_forked_once_delivered() {
    run_runtime_test(fork_once_delivered());
}

async fn fork_once_delivered() {
    let fixture = Box::pin(Fixture::new()).await;
    let held = prompt_with_image(&fixture);
    fixture.submit_every_kind(&held).await;
    std::fs::remove_file(&fixture.hold).unwrap();
    let history = wait_for_terminals(&fixture.state, fixture.session_id, 4).await;
    assert_eq!(delivered(&history), [FIRST, &held, STEER, NEXT, LAST]);
    let offered = fixture.offered("my new fork").await;
    assert_offers_every_prompt(&offered, &held);
    for (sequence, prompt) in &offered {
        let before: &[&str] = match prompt.as_str() {
            FIRST => &[],
            LAST => &[FIRST, &held, STEER, NEXT],
            NEXT => &[FIRST, &held, STEER],
            prompt if prompt == held => &[FIRST],
            // Withdrawn input never got a place, so it keeps the one where it was submitted.
            _ => &[FIRST, &held],
        };
        let fork = fixture.assert_fork(*sequence, prompt, before).await;
        if prompt == LAST {
            let history = fixture.client.session_history(fork).await.unwrap();
            assert!(
                answers(&history).contains(&format!("fake: {NEXT}")),
                "a queued prompt follows the answer it waited for"
            );
        }
    }
    fixture.finish().await;
}

#[test]
fn a_fork_taken_while_a_tool_waits_for_approval_leaves_the_request_to_the_source() {
    run_runtime_test(fork_while_a_tool_waits_for_approval());
}

async fn fork_while_a_tool_waits_for_approval() {
    let fixture = Box::pin(Fixture::new()).await;
    let answered = "tool-write answered.txt one";
    let waiting = "tool-write waiting.txt two";
    fixture.submit(fixture.session_id, answered).await;
    let first = fixture.pending_permission().await;
    assert!(
        fixture
            .client
            .resolve_permission(first.clone(), true)
            .await
            .unwrap()
    );
    wait_for_terminals(&fixture.state, fixture.session_id, 1).await;
    fixture.submit(fixture.session_id, waiting).await;
    let second = fixture.pending_permission().await;
    // A page asks too. Its request belongs to no tool call and to no turn.
    fixture
        .state
        .sessions
        .append_permission_requested(
            fixture.session_id,
            SessionEventKind::PermissionRequested {
                permission_id: "page-permission".into(),
                tool_call_id: String::new(),
                producer_plugin_id: None,
                tool_name: "page".into(),
                arguments_json: "{}".into(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: Some(bcode_session_models::PermissionOwner::Page {
                    page_id: "page".into(),
                    source_digest: "digest".into(),
                    message_sequence: 1,
                }),
            },
        )
        .await
        .unwrap();
    fixture.submit(fixture.session_id, NEXT).await;

    let (sequence, prompt) = fixture.offered("asking").await.remove(0);
    assert_eq!(prompt, NEXT);
    let fork = fixture
        .assert_fork(sequence, NEXT, &[answered, waiting])
        .await;
    let history = fixture.client.session_history(fork).await.unwrap();
    assert_eq!(
        permission_answers(&history),
        [
            (first.as_str(), Some(true)),
            (second.as_str(), Some(false)),
            ("page-permission", Some(false)),
        ]
    );

    // Nothing done in the fork answers the source's request.
    fixture
        .client
        .set_session_permission_mode(fork, bcode_session_models::TurnPermissionMode::Bypass)
        .await
        .unwrap();
    assert_eq!(fixture.pending_permission().await, second);
    assert!(!fixture.root.join("waiting.txt").exists());
    let source = fixture
        .client
        .session_history(fixture.session_id)
        .await
        .unwrap();
    assert_eq!(
        permission_answers(&source),
        [
            (first.as_str(), Some(true)),
            (second.as_str(), None),
            ("page-permission", None),
        ]
    );
    assert!(
        fixture
            .client
            .resolve_permission(second, true)
            .await
            .unwrap()
    );
    wait_for_terminals(&fixture.state, fixture.session_id, 3).await;
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("waiting.txt")).unwrap(),
        "two"
    );
    fixture.finish().await;
}

#[test]
fn a_fork_delivered_twice_at_once_makes_one_session() {
    run_runtime_test(fork_delivered_twice());
}

async fn fork_delivered_twice() {
    let fixture = Box::pin(Fixture::new()).await;
    fixture.submit(fixture.session_id, FIRST).await;
    wait_for_terminals(&fixture.state, fixture.session_id, 1).await;
    fixture.submit(fixture.session_id, NEXT).await;
    wait_for_terminals(&fixture.state, fixture.session_id, 2).await;
    let (sequence, _) = fixture.offered("twice").await.remove(0);
    let source = fixture
        .client
        .session_derivation_snapshot(fixture.session_id)
        .await
        .unwrap();
    let position = fixture
        .state
        .sessions
        .session_derivation_prompt_position(fixture.session_id, source.generation, sequence)
        .await
        .unwrap();
    let operation_id = bcode_session_models::SessionDerivationOperationId::new();
    let request = bcode_session_models::SessionDerivationRequest {
        version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
        operation_id,
        idempotency_key: operation_id.to_string(),
        source,
        source_policy: bcode_session_models::SessionDerivationSourcePolicy::StablePrefix,
        cutoff_sequence: position.cutoff_sequence,
        destination_working_directory: None,
        destination_name: Some("twice".into()),
        initial_draft: Some(position.text),
        lineage: bcode_session_models::SessionDerivationLineage {
            producer: PLUGIN.into(),
            operation_kind: "bcode.session-derivation/fork".into(),
            selected_source_sequence: Some(sequence),
        },
    };
    let (first, second) = tokio::join!(
        fixture.client.derive_session(request.clone()),
        fixture.client.derive_session(request)
    );
    let first = first.unwrap();
    assert_eq!(second.unwrap(), first);
    let SessionDerivationTerminalOutcome::Succeeded { session, .. } = first else {
        panic!("fork failed: {first:?}");
    };
    assert_eq!(
        fixture
            .state
            .sessions
            .list_sessions(&fixture.root)
            .await
            .len(),
        2
    );
    let history = fixture.client.session_history(session.id).await.unwrap();
    assert_eq!(delivered(&history), [FIRST]);
    fixture.finish().await;
}
