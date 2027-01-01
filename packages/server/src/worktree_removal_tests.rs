//! Removing a worktree from the main checkout while sessions are in it, through every way in:
//! the client that the command line and the TUI use, and the worktree tool.

// The fixture owns the server state and its directories until the test ends.
#![allow(clippy::significant_drop_tightening)]

use super::*;
use crate::delegation_queue_tests::{HeldFakeTurns, wait_for};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_session_models::delegation::NativeChildStatus;
use bcode_session_models::native_delegation_bpdl::native_delegation::client::{
    DelegateEndpoint, DelegateRequest,
};
use bcode_worktree_models::{
    WORKTREE_IDLE_SESSIONS_CODE, WorktreeRemoveRequest, WorktreeRemoveResponse,
};

fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=Bcode Test"])
        .args(["-c", "user.email=bcode@example.test"])
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {output:?}");
}

/// One way to remove a worktree. `Err` is the message the user or the model reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// `bcode worktree remove --yes`, with or without `--force`.
    CommandLine { force: bool },
    /// The TUI's surface before the user has confirmed anything.
    Tui,
    /// The `worktree.remove` tool, called by a session in the main checkout.
    Tool { force: bool },
}

const WAYS: [Way; 5] = [
    Way::CommandLine { force: false },
    Way::CommandLine { force: true },
    Way::Tui,
    Way::Tool { force: false },
    Way::Tool { force: true },
];

struct Fixture {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    client: bcode_client::BcodeClient,
    /// A session in the main checkout.
    main: SessionId,
    _socket_dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["commit", "-q", "--allow-empty", "-m", "one"]);

        let sessions = SessionManager::persistent(root.path().join("state")).unwrap();
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from([
                    "bcode.fake-provider".to_owned(),
                    "bcode.worktree".to_owned(),
                ]),
                disabled: BTreeSet::new(),
            },
            &[
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/worktree-plugin/bcode-plugin.toml"),
                    bcode_worktree_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap();
        let mut state = crate::tests::test_server_state(sessions);
        // Keep worktree creation independent of the test machine's free disk space.
        state.disk_space.set_fixed(Some(16 * 1024 * 1024 * 1024));
        state.plugins = plugins;
        let state = Arc::new(state);
        let socket_dir = crate::tests::test_socket_dir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("remove.sock"));
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let serving = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let state = Arc::clone(&serving);
                tokio::spawn(async move {
                    let _ = handle_client(stream, state).await;
                });
            }
        });
        let mut fixture = Self {
            root,
            state,
            client: bcode_client::BcodeClient::new(endpoint),
            main: SessionId::new(),
            _socket_dir: socket_dir,
        };
        fixture.main = fixture.session("main", &fixture.repository()).await;
        fixture
    }

    fn repository(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap().join("repo")
    }

    /// Add the linked worktree `name` beside the main checkout.
    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.repository().with_file_name(name);
        git(
            &self.repository(),
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
        path
    }

    async fn session(&self, name: &str, directory: &Path) -> SessionId {
        self.state
            .sessions
            .create_session(Some(name.to_owned()), directory.to_path_buf())
            .await
            .unwrap()
            .id
    }

    /// Delegate a child of the main session into a worktree of its own.
    async fn delegate(&self, name: &str) -> (SessionId, PathBuf) {
        let child = SessionId::new();
        let request = serde_json::json!({
            "child_id": child,
            "title": name,
            "prompt": "echo-all delegated work",
            "create_worktree": { "name": name },
            "permissions": "always_ask",
        });
        let request = serde_json::from_value(request).unwrap();
        let call = NestedCall::new::<DelegateEndpoint>(&DelegateRequest { request }).unwrap();
        let outcome = native_delegation::invocation(
            &self.state,
            native_delegation::Caller {
                session_id: self.main,
                plugin_id: "bcode.harness",
                invocation_id: name,
                cancel_state: &TurnCancelState::default(),
            },
            &call,
        )
        .await;
        let ServiceOutcome::Responded { response } = outcome else {
            panic!("delegation failed: {outcome:?}");
        };
        let admitted =
            bcode_plugin_sdk::decode_endpoint_response_payload::<DelegateEndpoint>(&response)
                .unwrap();
        (child, admitted.worktree.unwrap().path.into())
    }

    async fn status(&self, session: SessionId) -> NativeChildStatus {
        let summary = self
            .state
            .sessions
            .session_summary_non_owning(session)
            .await
            .unwrap();
        native_delegation::summarize(&self.state, &summary)
            .await
            .status
    }

    /// Ask from the main checkout to remove `path`. Returns the text that reports the result.
    async fn remove(&self, way: Way, path: &Path) -> Result<String, String> {
        match way {
            Way::CommandLine { force } => self.request(path, force, false).await,
            Way::Tui => self.request(path, false, true).await,
            Way::Tool { force } => self.call_tool(path, force).await,
        }
    }

    async fn request(
        &self,
        path: &Path,
        force: bool,
        refuse_idle_sessions: bool,
    ) -> Result<String, String> {
        self.client
            .remove_worktree(WorktreeRemoveRequest {
                cwd: Some(self.repository()),
                path: path.to_path_buf(),
                force,
                refuse_idle_sessions,
            })
            .await
            .map(|response: WorktreeRemoveResponse| serde_json::to_string(&response).unwrap())
            .map_err(|error| error.to_string())
    }

    /// Run a real call of the tool in the main session, after its permission was given.
    async fn call_tool(&self, path: &Path, force: bool) -> Result<String, String> {
        let call = bcode_model::ToolCall {
            id: format!("remove-{}", SessionId::new()),
            name: "worktree.remove".to_owned(),
            arguments: serde_json::json!({ "path": path, "force": force }),
        };
        let (tool, preparation) = prepare_server_tool(&self.state, self.main, &call)
            .await
            .unwrap();
        let finished = Box::pin(execute_model_tool(
            &self.state,
            self.main,
            call,
            tool,
            preparation,
            Arc::new(TurnCancelState::default()),
        ))
        .await
        .expect("tool result");
        if finished.is_error {
            Err(finished.result)
        } else {
            Ok(finished.result)
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_session_blocks_every_removal_and_a_finished_one_none() {
    let fixture = Fixture::new().await;
    let held = HeldFakeTurns::hold(&fixture.state, fixture.main).await;
    let mut children = Vec::new();
    for (index, way) in WAYS.into_iter().enumerate() {
        let (child, path) = fixture.delegate(&format!("lane-{index}")).await;
        children.push((way, child, path));
    }
    for (way, child, path) in &children {
        wait_for("the child works", || async {
            fixture.status(*child).await == NativeChildStatus::Running
        })
        .await;
        let message = fixture.remove(*way, path).await.expect_err("in use");
        assert!(message.contains(&child.to_string()), "{way:?}: {message}");
        assert!(message.contains("is working"), "{way:?}: {message}");
        assert!(message.contains("bcode cancel"), "{way:?}: {message}");
        assert!(path.join(".git").is_file(), "{way:?}");
    }

    held.release();
    for (way, child, path) in &children {
        wait_for("the child is finished", || async {
            fixture.status(*child).await == NativeChildStatus::Settled
        })
        .await;
        let mut result = fixture.remove(*way, path).await;
        if *way == Way::Tui {
            // The user confirms after reading which session it is.
            let question = result.expect_err("a confirmation");
            assert!(question.contains(WORKTREE_IDLE_SESSIONS_CODE), "{question}");
            assert!(question.contains(&child.to_string()), "{question}");
            assert!(path.exists());
            result = fixture.request(path, false, false).await;
        }
        let report = result.unwrap_or_else(|error| panic!("{way:?}: {error}"));
        assert!(report.contains(&child.to_string()), "{way:?}: {report}");
        assert!(!path.exists(), "{way:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_waiting_for_redirection_protects_a_failed_turns_worktree() {
    use bcode_session_models::{INTERRUPTED_TURN_MESSAGE, ModelTurnOutcome, SessionActivityState};
    let fixture = Fixture::new().await;
    let path = fixture.worktree("interrupted");
    let session = fixture.session("job exit", &path).await;
    let sessions = &fixture.state.sessions;
    sessions
        .append_model_turn_started(session, "turn".into())
        .await
        .unwrap();
    crate::submission_recovery_tests::accept(
        &fixture.state,
        session,
        "notice",
        true,
        Some("turn"),
        None,
    )
    .await;
    sessions
        .append_model_turn_finished(
            session,
            "turn".into(),
            ModelTurnOutcome::Error,
            Some(INTERRUPTED_TURN_MESSAGE.into()),
        )
        .await
        .unwrap();
    assert_eq!(
        sessions.recorded_activity(&[session]).await.get(&session),
        Some(&SessionActivityState::Failed)
    );
    let message = fixture
        .remove(Way::CommandLine { force: true }, &path)
        .await
        .expect_err("steering still needs the directory");
    assert!(message.contains("is working"), "{message}");
    assert!(path.join(".git").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_session_below_the_worktree_is_named_and_loses_its_directory() {
    let fixture = Fixture::new().await;
    for (index, way) in WAYS.into_iter().enumerate() {
        let path = fixture.worktree(&format!("idle-{index}"));
        let below = path.join("packages/deep");
        std::fs::create_dir_all(&below).unwrap();
        std::fs::write(below.join("file"), "committed\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "below"]);
        let session = fixture.session("deep work", &below).await;
        // A similar name is another directory.
        let sibling = fixture.worktree(&format!("idle-{index}-other"));
        let other = fixture.session("elsewhere", &sibling).await;

        let mut result = fixture.remove(way, &path).await;
        if way == Way::Tui {
            let question = result.expect_err("a confirmation");
            assert!(question.contains("deep work"), "{question}");
            assert!(!question.contains(&other.to_string()), "{question}");
            result = fixture.request(&path, false, false).await;
        }
        let report = result.unwrap_or_else(|error| panic!("{way:?}: {error}"));
        assert!(report.contains(&session.to_string()), "{way:?}: {report}");
        assert!(!report.contains(&other.to_string()), "{way:?}: {report}");
        assert!(!path.exists() && sibling.exists(), "{way:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_session_blocks_until_its_client_leaves() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("shown");
    let session = fixture.session("shown", &path).await;
    let client = ClientId::new();
    fixture
        .state
        .sessions
        .attach_session(session, client)
        .await
        .unwrap();
    fixture.state.attach_client_session(client, session).await;
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("open");
        assert!(
            message.contains("is open in a client"),
            "{way:?}: {message}"
        );
        assert!(path.exists());
    }
    fixture.state.detach_client_session(client).await.unwrap();
    fixture
        .remove(Way::Tool { force: false }, &path)
        .await
        .unwrap();
    assert!(!path.exists());
}

fn pending_permission(session_id: SessionId) -> PendingPermission {
    PendingPermission {
        summary: PermissionSummary {
            permission_id: "pending".into(),
            interaction_route: None,
            session_id,
            tool_call_id: "call".into(),
            tool_name: "web.fetch".into(),
            arguments_json: "{}".into(),
            batch: None,
            agent_id: "build".into(),
            policy_source: None,
            policy_reason: None,
            can_remember_policy: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            native_request: None,
        },
        decision: Arc::new(Mutex::new(None)),
        notify: Arc::new(Notify::new()),
        skill_decision_key: None,
        coordinator: crate::delegated_prompts::CoordinatorView::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_waits_for_an_answer_blocks() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("asking");
    let session = fixture.session("asking", &path).await;
    let pending = pending_permission(session);
    fixture
        .state
        .pending_permissions
        .lock()
        .await
        .insert(pending.summary.permission_id.clone(), pending);
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("waits");
        assert!(
            message.contains("waits for an answer"),
            "{way:?}: {message}"
        );
    }
    assert!(path.exists());
}

/// The turn of an earlier daemon that waits to go on is not known to this daemon before the session is
/// opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_with_an_open_tool_round_blocks() {
    use bcode_session_models::{
        OPEN_TURN_ROUND_VERSION, OpenTurnRound, TurnRoundCall, TurnRoundResume, TurnRoundState,
    };
    let fixture = Fixture::new().await;
    let path = fixture.worktree("interrupted");
    let session = fixture.session("interrupted", &path).await;
    let round = OpenTurnRound {
        version: OPEN_TURN_ROUND_VERSION,
        activation_sequence: 0,
        attempts: 0,
        calls: vec![TurnRoundCall {
            tool_call_id: "call".into(),
            request_sequence: 1,
            checked: None,
            provider: None,
            superseded_request: None,
        }],
        resume: TurnRoundResume {
            schema: "host".into(),
            version: 1,
            json: "{}".into(),
        },
    };
    let changed = |round| SessionEventKind::TurnRoundChanged {
        turn_id: "turn".into(),
        round,
    };
    let sessions = &fixture.state.sessions;
    let open = changed(TurnRoundState::Open {
        round: Box::new(round),
    });
    sessions.append_event(session, open).await.unwrap();
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("waits");
        assert!(
            message.contains("waits for an answer"),
            "{way:?}: {message}"
        );
    }
    let closed = changed(TurnRoundState::Closed);
    sessions.append_event(session, closed).await.unwrap();
    let way = Way::CommandLine { force: true };
    fixture.remove(way, &path).await.expect("nothing waits");
    assert!(!path.exists());
}

/// The checks of the work itself apply to every way in and say what is at risk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncommitted_work_needs_force_and_comes_before_the_question_about_sessions() {
    let fixture = Fixture::new().await;
    for (index, way) in WAYS.into_iter().enumerate() {
        let path = fixture.worktree(&format!("dirty-{index}"));
        fixture.session("idle", &path).await;
        std::fs::write(path.join("notes"), "only here\n").unwrap();
        let result = fixture.remove(way, &path).await;
        if matches!(
            way,
            Way::CommandLine { force: true } | Way::Tool { force: true }
        ) {
            result.unwrap();
            assert!(!path.exists());
        } else {
            let message = result.expect_err("work at risk");
            assert!(message.contains("uncommitted"), "{way:?}: {message}");
            assert!(path.join("notes").is_file());
        }
    }
}

/// A daemon that has just started knows no session until its catalog is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_daemon_reads_its_catalog_first_and_refuses_when_it_cannot() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "-q", "-b", "main"]);
    git(&repository, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let path = repository.with_file_name("feature");
    let add = ["worktree", "add", "-q", "-b", "feature", "../feature"];
    git(&repository, &add);

    let store = root.path().join("state");
    let before = SessionManager::persistent(&store).unwrap();
    let session = before
        .create_session(Some("earlier".to_owned()), path.clone())
        .await
        .unwrap()
        .id;
    before.shutdown_catalog_updates().await;
    drop(before);

    let request = || WorktreeRemoveRequest {
        cwd: Some(repository.clone()),
        path: path.clone(),
        force: true,
        refuse_idle_sessions: true,
    };
    let state = crate::tests::test_server_state(SessionManager::persistent_lazy(&store));
    assert!(!state.sessions.catalog_loaded());
    let error = worktree_removal::remove(&state, request())
        .await
        .expect_err("the session is found");
    assert_eq!(error.public().code, WORKTREE_IDLE_SESSIONS_CODE);
    assert!(error.to_string().contains(&session.to_string()), "{error}");

    // A file where the store should be cannot be listed.
    let broken = root.path().join("broken");
    let sessions = SessionManager::persistent_lazy(&broken);
    let _ = std::fs::remove_dir_all(&broken);
    std::fs::write(&broken, "no directory\n").unwrap();
    let state = crate::tests::test_server_state(sessions);
    let error = worktree_removal::remove(&state, request())
        .await
        .expect_err("sessions unknown");
    assert_eq!(error.public().code, "worktree_sessions_unknown");
    assert!(path.join(".git").is_file());
}

/// Daemons of other versions share the state location.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_another_daemon_runs_blocks() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("theirs");
    fixture.state.sessions.wait_catalog_loaded().await.unwrap();
    let store = fixture.root.path().join("state");
    let owner = bcode_session::lease::SessionLeaseOwnerContext {
        daemon_instance_id: Some("another daemon".to_owned()),
        ..bcode_session::lease::SessionLeaseOwnerContext::default()
    };
    let other = SessionManager::persistent_with_metrics_and_lease_owner(
        &store,
        bcode_metrics::MetricsRegistry::default(),
        owner,
    )
    .unwrap();
    let session = other
        .create_session(Some("theirs".to_owned()), path.clone())
        .await
        .unwrap()
        .id;
    let guard = other
        .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("in use");
        assert!(
            message.contains("another Bcode process"),
            "{way:?}: {message}"
        );
    }
    drop(guard);
    assert!(path.exists());
}

/// Another daemon may have written what this one cannot read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_cannot_be_read_blocks_only_while_it_is_in_use() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("newer");
    fixture.state.sessions.wait_catalog_loaded().await.unwrap();
    let store = fixture.root.path().join("state");
    let owner = bcode_session::lease::SessionLeaseOwnerContext {
        daemon_instance_id: Some("newer daemon".to_owned()),
        ..bcode_session::lease::SessionLeaseOwnerContext::default()
    };
    let other = SessionManager::persistent_with_metrics_and_lease_owner(
        &store,
        bcode_metrics::MetricsRegistry::default(),
        owner,
    )
    .unwrap();
    let theirs = other
        .create_session(Some("theirs".to_owned()), path.clone())
        .await
        .unwrap()
        .id;
    let guard = other
        .acquire_session_ownership(theirs, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    // This one is known to be elsewhere, and nobody uses it.
    let elsewhere = fixture.session("elsewhere", &fixture.repository()).await;
    for session in [theirs, elsewhere] {
        let manifest = store.join(session.to_string()).join("manifest.json");
        assert!(manifest.is_file());
        std::fs::write(manifest, r#"{"schema_version": 999}"#).unwrap();
    }
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("in use");
        assert!(message.contains(&theirs.to_string()), "{way:?}: {message}");
        assert!(message.contains("cannot be read"), "{way:?}: {message}");
        assert!(path.exists());
    }

    drop(guard);
    other.release_session_ownership(theirs).await.unwrap();
    let report = fixture
        .remove(Way::Tool { force: false }, &path)
        .await
        .unwrap();
    assert!(report.contains("unreadable_sessions"), "{report}");
    assert!(report.contains(&theirs.to_string()), "{report}");
    assert!(!report.contains(&elsewhere.to_string()), "{report}");
    assert!(!path.exists());
}

/// Another daemon follows the command, or none does at the moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_command_that_this_daemon_does_not_follow_blocks() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("serving");
    let session = fixture.session("serving", &path).await;
    let registrations = fixture.root.path().join("state/background-jobs");
    std::fs::create_dir_all(&registrations).unwrap();
    let registration = registrations.join("server.json");
    std::fs::write(
        &registration,
        serde_json::json!({ "version": 999, "session_id": session }).to_string(),
    )
    .unwrap();
    // Nobody can tell whose this is, so it cannot block every removal for ever.
    std::fs::write(registrations.join("damaged.json"), "{").unwrap();
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("in use");
        assert!(message.contains("background command"), "{way:?}: {message}");
        assert!(path.exists());
    }
    std::fs::remove_file(registration).unwrap();
    fixture
        .remove(Way::Tool { force: false }, &path)
        .await
        .unwrap();
    assert!(!path.exists());
}

/// A session that nobody can read any more, with a command that nobody follows any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leftover_command_of_an_unreadable_session_blocks_only_while_it_is_followed() {
    let fixture = Fixture::new().await;
    fixture.state.sessions.wait_catalog_loaded().await.unwrap();
    let store = fixture.root.path().join("state");
    let broken = SessionId::new();
    let directory = store.join(broken.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("manifest.json"), "{").unwrap();
    std::fs::write(directory.join("session.db"), "no database").unwrap();
    let registrations = store.join("background-jobs");
    std::fs::create_dir_all(&registrations).unwrap();
    let registration = registrations.join("leftover.json");
    std::fs::write(
        &registration,
        serde_json::json!({ "version": 1, "session_id": broken }).to_string(),
    )
    .unwrap();

    let path = fixture.worktree("followed");
    let follower = std::fs::File::open(&registration).unwrap();
    follower.try_lock().unwrap();
    for way in WAYS {
        let message = fixture.remove(way, &path).await.expect_err("in use");
        assert!(message.contains(&broken.to_string()), "{way:?}: {message}");
        assert!(message.contains("cannot be read"), "{way:?}: {message}");
        assert!(path.exists());
    }
    drop(follower);

    for (way, name) in [
        (Way::CommandLine { force: false }, "followed"),
        (Way::CommandLine { force: true }, "forced"),
        (Way::Tool { force: false }, "tool"),
    ] {
        let path = fixture.repository().with_file_name(name);
        if !path.exists() {
            fixture.worktree(name);
        }
        let report = fixture.remove(way, &path).await.unwrap();
        assert!(report.contains("unreadable_sessions"), "{way:?}: {report}");
        assert!(report.contains(&broken.to_string()), "{way:?}: {report}");
        assert!(!path.exists());
    }
}

/// Git asks a file monitor before it deletes. This one makes it wait there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_deletion_lets_others_create_and_remove_worktrees() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new().await;
    let slow = fixture.worktree("slow");
    let quick = fixture.worktree("quick");
    let scratch = tempfile::tempdir().unwrap();
    let (hold, deleting) = (scratch.path().join("hold"), scratch.path().join("deleting"));
    std::fs::write(&hold, "").unwrap();
    let monitor = scratch.path().join("monitor");
    std::fs::write(
        &monitor,
        format!(
            "#!/bin/sh\n\
             process=$PPID\n\
             for level in 1 2 3 4; do\n\
             case \"$PWD $(ps -o args= -p \"$process\")\" in\n\
             */slow\\ *worktree\\ remove*)\n\
             : > '{}'; while [ -e '{}' ]; do sleep 0.05; done; break ;;\n\
             esac\n\
             process=$(ps -o ppid= -p \"$process\" | tr -d ' ')\n\
             done\n\
             printf 'token\\0/\\0'\n",
            deleting.display(),
            hold.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&monitor, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &fixture.repository(),
        &["config", "core.fsmonitor", monitor.to_str().unwrap()],
    );

    let way = Way::CommandLine { force: false };
    let removal = fixture.remove(way, &slow);
    let meanwhile = async {
        wait_for("the deletion runs", || async { deleting.exists() }).await;
        // The creation does not wait for the deletion either.
        let (_, created) =
            tokio::time::timeout(Duration::from_secs(20), fixture.delegate("meanwhile"))
                .await
                .expect("a creation during the deletion");
        assert!(created.join(".git").is_file());
        fixture.remove(way, &quick).await.unwrap();
        assert!(!quick.exists() && slow.exists());
        std::fs::remove_file(&hold).unwrap();
    };
    let (removed, ()) = tokio::join!(removal, meanwhile);
    removed.unwrap();
    assert!(!slow.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_waits_only_for_creations_in_its_repository_and_not_for_ever() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("feature");
    let locks = &fixture.state.worktree_locks;
    let way = Way::CommandLine { force: true };
    // A worktree and its main checkout are one repository.
    let creation = locks.repository(path.clone()).await;
    let message = fixture.remove(way, &path).await.expect_err("a creation");
    assert!(message.contains("still being created"), "{message}");
    assert!(path.exists());
    drop(creation);

    let _elsewhere = locks.repository(fixture.root.path().join("state")).await;
    let _gate = fixture
        .state
        .worktree_creation_gate
        .clone()
        .acquire_owned()
        .await
        .unwrap();
    fixture.remove(way, &path).await.unwrap();
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_that_comes_in_while_a_removal_waits_is_kept() {
    let fixture = Fixture::new().await;
    let path = fixture.worktree("feature");
    let locks = &fixture.state.worktree_locks;
    let creation = locks.repository(fixture.repository()).await;
    let removal = fixture.remove(Way::CommandLine { force: false }, &path);
    let meanwhile = async {
        // The first check has passed then.
        wait_for("the removal waits", || async {
            locks.repository_is_awaited()
        })
        .await;
        // Git itself would delete a commit that is on no branch.
        git(&path, &["checkout", "-q", "--detach"]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "late"]);
        drop(creation);
    };
    let (removed, ()) = tokio::join!(removal, meanwhile);
    let message = removed.expect_err("the commit would be lost");
    assert!(message.contains("HEAD"), "{message}");
    assert!(path.join(".git").is_file());
}

/// The child's worktree is new, clean and without a session until the child has started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_cannot_be_removed_before_its_delegated_child_moves_in() {
    let fixture = Fixture::new().await;
    let _held = HeldFakeTurns::hold(&fixture.state, fixture.main).await;
    let expected = fixture.repository().join(".bcode/worktrees/child");
    let removal = || {
        worktree_removal::remove(
            &fixture.state,
            WorktreeRemoveRequest {
                cwd: Some(fixture.repository()),
                path: expected.clone(),
                force: true,
                refuse_idle_sessions: false,
            },
        )
    };
    // The start of a session needs this, so the child cannot move in yet.
    let moving_in = fixture.state.active_session_namespaces.lock().await;
    let early = async {
        wait_for("the worktree exists", || async {
            expected.join(".git").exists()
        })
        .await;
        let error = removal().await.expect_err("the child is about to move in");
        assert_eq!(error.public().code, "worktree_creation_runs");
        drop(moving_in);
    };
    let ((child, path), ()) = tokio::join!(fixture.delegate("child"), early);
    assert_eq!(path, expected);
    wait_for("the child works", || async {
        fixture.status(child).await == NativeChildStatus::Running
    })
    .await;
    let error = removal().await.expect_err("the child is in it");
    assert_eq!(error.public().code, "worktree_has_session");
    assert!(path.join(".git").is_file());
}
