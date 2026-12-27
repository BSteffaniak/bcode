//! Active skills stay in force across attaches and daemon restarts, and their tool rules resolve
//! against the tool catalog without letting a failure pass a call.

use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_client::BcodeClient;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

use super::*;

const REQUIRED_MODEL: &str = "fake-tool-artifact-references";
/// Items an attaching client asks for.
const WINDOW: usize = 4;
/// Events between the first activation and the end of history, far more than the window holds.
const LATER_EVENTS: usize = 100;

fn write_skills(root: &Path, skills: &[(&str, &str)]) {
    for (id, front_matter) in skills {
        let directory = root.join(id);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nid: {id}\nname: {id}\n{front_matter}---\nInstructions of {id}."),
        )
        .unwrap();
    }
}

/// A configuration with repository skills and those in `paths`, but none of the user's own.
fn skills_config(paths: &[PathBuf]) -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.skills.include_user_skills = false;
    config.skills.sources.paths = paths.to_vec();
    config
}

/// Front matter of a skill that requires a model and allows only `filesystem.write`.
fn guarded() -> String {
    format!(
        "required_model: {REQUIRED_MODEL}\npermissions:\n  mode: strict\n  tools:\n    - filesystem.write\n"
    )
}

/// One daemon over the sessions stored in a state root, serving clients over IPC.
struct Daemon {
    state: Arc<ServerState>,
    endpoint: bcode_ipc::IpcEndpoint,
    server: tokio::task::JoinHandle<()>,
    _socket: tempfile::TempDir,
}

impl Daemon {
    fn start(root: &Path) -> Self {
        let mut state = crate::tests::test_server_state(SessionManager::persistent(root).unwrap());
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from([
                    "bcode.fake-provider".to_owned(),
                    "bcode.filesystem".to_owned(),
                ]),
                disabled: BTreeSet::new(),
            },
            &[
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                    bcode_filesystem_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap();
        state.startup_config.skills = skills_config(&[root.join("configured-skills")]).skills;
        // As in a daemon that a client started, so that clients may bring a configuration.
        state.startup_plugin_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &state.startup_config,
            &state.default_plugin_ids,
        );
        let state = Arc::new(state);
        let socket = crate::tests::test_socket_dir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.path().join("skills.sock"));
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let serving = Arc::clone(&state);
        let server = tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let state = Arc::clone(&serving);
                tokio::spawn(async move {
                    let _ = handle_client(stream, state).await;
                });
            }
        });
        Self {
            state,
            endpoint,
            server,
            _socket: socket,
        }
    }

    fn client(&self) -> BcodeClient {
        // Without a context of its own, the client uses the daemon's configuration.
        BcodeClient::new(self.endpoint.clone()).with_runtime_context(None)
    }

    /// Attach a client the way the TUI does, and return the skill activations its history carries.
    async fn attach(&self, session: SessionId) -> (bcode_client::ClientConnection, Vec<SkillId>) {
        let mut connection = self.client().connect("active-skills").await.unwrap();
        let history = connection
            .attach_session_recent(session, WINDOW)
            .await
            .unwrap();
        let activated = history
            .into_iter()
            .filter_map(|event| match event.kind {
                SessionEventKind::SkillActivated { skill_id, .. } => Some(skill_id),
                _ => None,
            })
            .collect();
        (connection, activated)
    }

    async fn active(&self, session: SessionId) -> BTreeMap<String, String> {
        self.client()
            .active_skills(session)
            .await
            .unwrap()
            .into_iter()
            .map(|skill| (skill.skill_id.to_string(), skill.context))
            .collect()
    }

    /// Stop serving and release the session, so the next daemon can own it.
    async fn stop(self, session: SessionId) {
        self.server.abort();
        self.state.request_shutdown();
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.state.sessions.session_is_owned(session).await {
                let _ = self
                    .state
                    .sessions
                    .release_idle_session_resources(session)
                    .await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the session is released once its clients are gone");
        self.state.sessions.shutdown_catalog_updates().await;
    }
}

async fn judge(state: &ServerState, session: SessionId, tool: &str) -> SkillToolPolicyOutcome {
    evaluate_active_skill_tool_policy_with_metadata(state, session, tool, &read_only_metadata())
        .await
}

const fn read_only_metadata() -> ToolPolicyAuthorizationMetadata {
    ToolPolicyAuthorizationMetadata {
        requires_permission: false,
        aliases: Vec::new(),
        compatibility_aliases: Vec::new(),
        capabilities: Vec::new(),
        permission_category: None,
        operation: bcode_agent_profile::ToolPolicyOperation::ReadOnly,
        summary: None,
    }
}

async fn change_model(
    state: &ServerState,
    session: SessionId,
) -> Result<(), session_operations::SetModelError> {
    session_operations::set_model(
        state,
        session,
        Some("bcode.fake-provider".to_owned()),
        "fake-echo".to_owned(),
        None,
    )
    .await
}

async fn deny_reason(state: &ServerState, session: SessionId, tool: &str) -> String {
    match judge(state, session, tool).await {
        SkillToolPolicyOutcome::Deny { reason } => reason,
        outcome => panic!("{tool} is denied, not {outcome:?}"),
    }
}

/// Instructions, required model and tool rules of `guarded`, activated before any window.
async fn assert_guarded_in_force(daemon: &Daemon, session: SessionId) {
    let active = daemon.active(session).await;
    assert_eq!(
        active.keys().map(String::as_str).collect::<Vec<_>>(),
        ["guarded", "recent"]
    );
    assert!(active["guarded"].contains("Instructions of guarded."));

    let (_, model) = daemon
        .state
        .sessions
        .current_model_selection(session)
        .await
        .unwrap();
    assert_eq!(model.as_deref(), Some(REQUIRED_MODEL));
    let refused = change_model(&daemon.state, session).await;
    assert!(
        matches!(
            &refused,
            Err(session_operations::SetModelError::SkillRequiredModelActive { skill, .. })
                if skill == "guarded"
        ),
        "the required model may not be replaced: {refused:?}"
    );

    assert!(matches!(
        judge(&daemon.state, session, "filesystem.read").await,
        SkillToolPolicyOutcome::Deny { .. }
    ));
    assert!(matches!(
        judge(&daemon.state, session, "filesystem.write").await,
        SkillToolPolicyOutcome::Allow { .. }
    ));
}

// `Daemon::stop` consumes each daemon, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_stay_in_force_when_a_client_attaches_and_the_daemon_restarts() {
    let root = tempfile::tempdir().unwrap();
    write_skills(
        &root.path().join("configured-skills"),
        &[("guarded", &guarded()), ("recent", "")],
    );
    let daemon = Daemon::start(root.path());
    let session = daemon
        .state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let (first, _) = daemon.attach(session).await;
    daemon
        .client()
        .activate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    for _ in 0..LATER_EVENTS {
        daemon
            .state
            .sessions
            .append_event(
                session,
                SessionEventKind::SystemMessage {
                    text: "later".to_owned(),
                },
            )
            .await
            .unwrap();
    }
    daemon
        .client()
        .activate_skill(session, SkillId::new("recent"))
        .await
        .unwrap();
    assert_guarded_in_force(&daemon, session).await;

    let (second, in_history) = daemon.attach(session).await;
    assert!(!in_history.contains(&SkillId::new("guarded")));
    assert_guarded_in_force(&daemon, session).await;
    let mut third = daemon.client().connect("active-skills").await.unwrap();
    let window = third
        .attach_session_projection_window_with_input_history(
            session,
            bcode_session_models::ProjectionWindowRequest {
                projection: bcode_session_models::SessionProjectionKind::Transcript,
                anchor: bcode_session_models::ProjectionWindowAnchor::Latest,
                direction: bcode_session_models::ProjectionWindowDirection::Backward,
                target: bcode_session_models::ProjectionWindowTarget {
                    min_items: Some(WINDOW),
                    ..Default::default()
                },
                limits: bcode_session_models::ProjectionWindowLimits {
                    max_items: WINDOW,
                    max_events_scanned: 64,
                    max_bytes: 65_536,
                },
            },
        )
        .await
        .unwrap();
    assert!(window.history.len() < LATER_EVENTS);
    assert_guarded_in_force(&daemon, session).await;
    drop((first, second, third));
    daemon.stop(session).await;

    let daemon = Daemon::start(root.path());
    let (client, in_history) = daemon.attach(session).await;
    assert!(!in_history.contains(&SkillId::new("guarded")));
    assert_guarded_in_force(&daemon, session).await;

    // Deactivation ends the rules for every client and stays ended.
    daemon
        .client()
        .deactivate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    let (other, _) = daemon.attach(session).await;
    assert_only_recent_in_force(&daemon, session).await;
    drop((client, other));
    daemon.stop(session).await;
    let daemon = Daemon::start(root.path());
    assert_only_recent_in_force(&daemon, session).await;
    daemon.stop(session).await;
}

async fn assert_only_recent_in_force(daemon: &Daemon, session: SessionId) {
    let active = daemon.active(session).await;
    assert_eq!(active.keys().collect::<Vec<_>>(), ["recent"]);
    assert_eq!(
        judge(&daemon.state, session, "filesystem.read").await,
        SkillToolPolicyOutcome::NoOpinion
    );
}

/// Lets the hung preparations end, so their plugin can shut down.
static RELEASE_HUNG: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

const TOOLS: [&str; 2] = ["fixture.first", "fixture.second"];

/// `$plugin` lists [`TOOLS`] through `$list` and counts the preparations it answers or not.
macro_rules! fixture_tools {
    ($plugin:ident, $manifest:ident, $id:literal, $prepared:ident, $list:expr, $answers:expr) => {
        const $manifest: &str = concat!(
            "id='",
            $id,
            "'\nname='Tools'\nversion='0.0.1'\n[[services]]\ninterface_id='tool/v2'\n\
             name='Tools'\n[concurrency]\ntype='concurrent'\n[runtime]\ntype='native'\n\
             abi_version=5\nlibrary='unused.dylib'\n"
        );
        static $prepared: AtomicUsize = AtomicUsize::new(0);

        #[derive(Default)]
        struct $plugin;
        impl Plugin for $plugin {
            fn declare(d: &mut Declarations<Self>) {
                d.provide::<dyn bcode_tool::contract::v2::Tool>();
            }
        }
        impl bcode_tool::contract::v2::Tool for $plugin {
            fn list_tools(
                &self,
                _cx: &Call,
            ) -> impl Future<Output = author::Result<bcode_tool::ToolList>> + Send {
                std::future::ready($list)
            }

            async fn prepare_tool(
                &self,
                _cx: &Call,
                preparation: bcode_tool::ToolPreparationRequest,
            ) -> author::Result<bcode_tool::ToolPreparationResponse> {
                $prepared.fetch_add(1, Ordering::SeqCst);
                if !$answers {
                    let _ = RELEASE_HUNG.acquire().await;
                }
                bcode_plugin_sdk::prepare_tool(&preparation, definitions(), |_, _| {
                    Ok(bcode_plugin_sdk::ToolPolicyPreparation::read_only())
                })
                .map_err(author::Error::from)
            }

            fn invoke_tool(
                &self,
                _cx: &Call,
                _invocation: bcode_tool::ToolInvocationRequest,
                _events: TypedServiceEventSink<bcode_tool::ToolEvent>,
                _cancellation: bmux_plugin_sdk::ServiceCancellation,
            ) -> impl Future<Output = author::Result<bcode_tool::ToolInvocationResponse>> + Send
            {
                std::future::ready(Err(author::Error::service("unused", "never invoked")))
            }
        }
    };
}

fn definitions() -> Vec<bcode_tool::ToolDefinition> {
    TOOLS
        .into_iter()
        .map(|name| bcode_tool::ToolDefinition {
            name: name.to_owned(),
            description: "fixture".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
        })
        .collect()
}

fn listed() -> bcode_tool::ToolList {
    bcode_tool::ToolList::with_runtime_stable_discovery(definitions(), |_| {
        bcode_tool::ToolDiscoveryPolicy::new(true)
    })
}

fixture_tools!(
    AnsweringTools,
    ANSWERING_MANIFEST,
    "test.answering-tools",
    ANSWERED,
    Ok(listed()),
    true
);
fixture_tools!(
    HungTools,
    HUNG_MANIFEST,
    "test.hung-tools",
    HUNG,
    Ok(listed()),
    false
);
fixture_tools!(
    UnlistedTools,
    UNLISTED_MANIFEST,
    "test.unlisted-tools",
    UNLISTED,
    Err(author::Error::service("unavailable", "no catalog")),
    true
);

macro_rules! fixture_state {
    ($plugin:ty, $manifest:ident, $id:literal, $root:expr) => {{
        let mut state = crate::tests::test_server_state(SessionManager::persistent($root).unwrap());
        state.startup_config.tools.execution.preparation_timeout_ms = 100;
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from([$id.to_owned()]),
                disabled: BTreeSet::new(),
            },
            &[bcode_plugin::StaticBundledPlugin::from_definition(
                $manifest,
                || {
                    fixture_definition!(
                        $plugin,
                        $manifest,
                        [(
                            bcode_tool::contract::SERVICE_DESCRIPTOR,
                            bcode_tool::bpdl::SERVICE_PACKAGES
                        )]
                    )
                },
            )],
        )
        .unwrap();
        state
    }};
}

/// A session with one active skill that declares only `fixture.first`.
async fn session_with_rules(state: &mut ServerState, root: &Path, mode: &str) -> SessionId {
    write_skills(
        &root.join("skills"),
        &[(
            "rules",
            &format!("permissions:\n  mode: {mode}\n  tools:\n    - fixture.first\n"),
        )],
    );
    state.startup_config.skills = skills_config(&[]).skills;
    let session = state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id;
    session_operations::activate_skill(state, session, SkillId::new("rules"))
        .await
        .unwrap();
    session
}

#[tokio::test]
async fn tool_identities_are_prepared_once_per_catalog_revision() {
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(
        AnsweringTools,
        ANSWERING_MANIFEST,
        "test.answering-tools",
        root.path()
    );
    let session = session_with_rules(&mut state, root.path(), "strict").await;
    for _ in 0..3 {
        assert!(matches!(
            judge(&state, session, "fixture.first").await,
            SkillToolPolicyOutcome::Allow { .. }
        ));
        assert!(matches!(
            judge(&state, session, "fixture.second").await,
            SkillToolPolicyOutcome::Deny { .. }
        ));
    }
    assert_eq!(ANSWERED.load(Ordering::SeqCst), TOOLS.len());
    drop(state);
}

#[tokio::test]
async fn a_plugin_that_does_not_identify_its_tools_asks_and_delays_only_one_call() {
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(HungTools, HUNG_MANIFEST, "test.hung-tools", root.path());
    let session = session_with_rules(&mut state, root.path(), "warn").await;
    for _ in 0..3 {
        assert!(matches!(
            judge(&state, session, "fixture.first").await,
            SkillToolPolicyOutcome::Ask { .. }
        ));
    }
    assert_eq!(HUNG.load(Ordering::SeqCst), 1);
    let judgement =
        judge_active_skill_tool_call(&state, session, "fixture.second", &read_only_metadata())
            .await;
    assert!(
        matches!(&judgement.outcome, SkillToolPolicyOutcome::Ask { reason } if reason.contains("test.hung-tools")),
        "{judgement:?}"
    );
    assert!(!judgement.rememberable, "the answer holds for this call");
    RELEASE_HUNG.close();
    drop(state);
}

#[tokio::test]
async fn a_plugin_that_cannot_list_its_tools_asks_and_is_named() {
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(
        UnlistedTools,
        UNLISTED_MANIFEST,
        "test.unlisted-tools",
        root.path()
    );
    let session = session_with_rules(&mut state, root.path(), "warn").await;
    for tool in ["fixture.first", "unrelated.tool"] {
        let judgement =
            judge_active_skill_tool_call(&state, session, tool, &read_only_metadata()).await;
        assert!(
            matches!(&judgement.outcome, SkillToolPolicyOutcome::Ask { reason } if reason.contains("test.unlisted-tools")),
            "{judgement:?}"
        );
        assert!(!judgement.rememberable);
    }
    session_operations::deactivate_skill(&state, session, SkillId::new("rules"))
        .await
        .unwrap();
    assert_eq!(
        judge(&state, session, "fixture.first").await,
        SkillToolPolicyOutcome::NoOpinion
    );
    assert_eq!(UNLISTED.load(Ordering::SeqCst), 0);
    drop(state);
}

/// A call of `tool` that its owner says needs no permission.
fn read_only_call(session: SessionId, tool: &str) -> ToolAuthorizationRequest {
    ToolAuthorizationRequest {
        index: 0,
        call: bcode_model::ToolCall {
            id: format!("{tool}-call"),
            name: tool.to_owned(),
            arguments: serde_json::json!({}),
        },
        tool: RegisteredTool::plugin(definitions().remove(0), "test.unlisted-tools"),
        facts: vec![bcode_tool::ToolAuthorizationFact {
            namespace: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_NAMESPACE.to_owned(),
            schema_version: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION,
            action: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE.to_owned(),
            resource: Some(tool.to_owned()),
            metadata: serde_json::to_value(
                bcode_agent_profile::contract::ToolPolicyAuthorizationMetadata::from(
                    read_only_metadata(),
                ),
            )
            .unwrap(),
        }],
        context: bcode_agent_runtime::RuntimePermissionContext {
            session_id: session,
            agent_id: "build".to_owned(),
        },
    }
}

const fn build_coordinator<'a>(
    state: &'a ServerState,
    session: SessionId,
    cancel: &'a TurnCancelState,
) -> ServerAuthorizationCoordinator<'a> {
    ServerAuthorizationCoordinator::new(
        state,
        session,
        cancel,
        1,
        bcode_session_models::TurnToolPolicy::Enabled,
        bcode_session_models::TurnPermissionMode::Enforce,
        "build",
    )
}

/// Whether the permission prompt for a call of `tool` offers to remember the answer. The call is
/// then declined.
async fn prompt_offers_to_remember(state: &ServerState, session: SessionId, tool: &str) -> bool {
    let request = read_only_call(session, tool);
    let cancel = TurnCancelState::default();
    let coordinator = build_coordinator(state, session, &cancel);
    let answer = async {
        loop {
            let pending = state
                .pending_permissions
                .lock()
                .await
                .iter()
                .next()
                .map(|(id, pending)| (id.clone(), pending.skill_decision_key.is_some()));
            if let Some((id, offers)) = pending {
                assert!(interaction_operations::cancel_pending_permission(state, &id).await);
                return offers;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (decision, offers) = Box::pin(tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(coordinator.authorize_one(&request, None), answer)
    }))
    .await
    .expect("the call asks");
    assert!(matches!(decision, ToolAuthorizationDecision::Deny(_)));
    offers
}

#[tokio::test]
async fn an_answer_is_remembered_only_when_every_plugin_identified_its_tools() {
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(
        UnlistedTools,
        UNLISTED_MANIFEST,
        "test.unlisted-tools",
        root.path()
    );
    // Rules that name no tool do not depend on what the plugins identify.
    write_skills(
        &root.path().join("skills"),
        &[("asking", "permissions:\n  mode: ask\n")],
    );
    let session = session_with_rules(&mut state, root.path(), "ask").await;
    assert!(!prompt_offers_to_remember(&state, session, "fixture.first").await);
    session_operations::deactivate_skill(&state, session, SkillId::new("rules"))
        .await
        .unwrap();
    session_operations::activate_skill(&state, session, SkillId::new("asking"))
        .await
        .unwrap();
    assert!(prompt_offers_to_remember(&state, session, "fixture.first").await);
    drop(state);
}

/// Why a call of `tool` is refused, without a question to anyone.
async fn unattended_refusal(state: &ServerState, session: SessionId, tool: &str) -> String {
    let request = read_only_call(session, tool);
    let cancel = TurnCancelState::default();
    let decision = Box::pin(tokio::time::timeout(
        Duration::from_secs(20),
        build_coordinator(state, session, &cancel).authorize_one(&request, None),
    ))
    .await
    .expect("nobody is asked");
    assert!(state.pending_permissions.lock().await.is_empty());
    match decision {
        ToolAuthorizationDecision::Deny(reason) => reason,
        other => panic!("a call that would ask is refused: {other:?}"),
    }
}

#[tokio::test]
async fn an_agent_that_nobody_attends_is_refused_with_the_reason_of_the_skill() {
    const UNANSWERED: &str = "nobody is there to answer";
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(
        UnlistedTools,
        UNLISTED_MANIFEST,
        "test.unlisted-tools",
        root.path()
    );
    write_skills(
        &root.path().join("skills"),
        &[("asking", "permissions:\n  mode: ask\n")],
    );
    let session = session_with_rules(&mut state, root.path(), "ask").await;
    let mut config = state.session_config(session).await;
    config
        .agent
        .entry("build".to_owned())
        .or_default()
        .permission
        .refuse_instead_of_asking = Some(true);
    state.session_configs.lock().await.insert(session, config);

    let unidentified = unattended_refusal(&state, session, "fixture.first").await;
    assert!(
        unidentified.contains(UNANSWERED) && unidentified.contains("test.unlisted-tools"),
        "{unidentified}"
    );

    session_operations::deactivate_skill(&state, session, SkillId::new("rules"))
        .await
        .unwrap();
    session_operations::activate_skill(&state, session, SkillId::new("asking"))
        .await
        .unwrap();
    let asked = unattended_refusal(&state, session, "fixture.first").await;
    assert!(
        asked.contains(UNANSWERED) && !asked.contains("test.unlisted-tools"),
        "{asked}"
    );

    std::fs::remove_dir_all(root.path().join("skills")).unwrap();
    state.session_skills.lock().await.clear();
    let missing = unattended_refusal(&state, session, "fixture.first").await;
    assert!(
        missing.contains("could not be loaded") && missing.contains("asking"),
        "{missing}"
    );
    drop(state);
}

/// A daemon whose session has `guarded` active, a skill of the session's own repository.
async fn daemon_with_repository_skill(root: &Path) -> (Daemon, SessionId, PathBuf) {
    let repository = root.join("repository");
    write_skills(
        &repository.join(".bcode/skills"),
        &[("guarded", &guarded())],
    );
    let daemon = Daemon::start(root);
    let session = daemon
        .state
        .sessions
        .create_session(None, repository.clone())
        .await
        .unwrap()
        .id;
    daemon
        .client()
        .activate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    (
        daemon,
        session,
        repository.join(".bcode/skills/guarded/SKILL.md"),
    )
}

async fn assert_repository_skill_in_force(daemon: &Daemon, session: SessionId) {
    let refused = change_model(&daemon.state, session).await;
    assert!(
        matches!(
            refused,
            Err(
                session_operations::SetModelError::SkillRequiredModelActive {
                    disabled: false,
                    ..
                }
            )
        ),
        "{refused:?}"
    );
    deny_reason(&daemon.state, session, "filesystem.read").await;
    assert!(matches!(
        judge(&daemon.state, session, "filesystem.write").await,
        SkillToolPolicyOutcome::Allow { .. }
    ));
    assert!(daemon.active(session).await["guarded"].contains("Instructions of guarded."));
}

// `Daemon::stop` consumes each daemon, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_skill_follows_its_session_not_the_daemon_or_the_prompting_client() {
    // The tests run in this package's directory, which has no such skill.
    let root = tempfile::tempdir().unwrap();
    let (daemon, session, _) = daemon_with_repository_skill(root.path()).await;
    assert_repository_skill_in_force(&daemon, session).await;
    daemon.stop(session).await;

    // Nothing has prompted the restarted daemon when the model change arrives.
    let daemon = Daemon::start(root.path());
    let (client, _) = daemon.attach(session).await;
    assert_repository_skill_in_force(&daemon, session).await;

    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let context = ClientRuntimeContext {
        working_directory: Some(elsewhere),
        ..ClientRuntimeContext::default()
    };
    BcodeClient::new(daemon.endpoint.clone())
        .with_runtime_context(Some(context))
        .send_user_message(
            session,
            "hello".to_owned(),
            bcode_session_models::PromptPlacement::FollowUp,
        )
        .await
        .unwrap();
    assert!(
        daemon
            .state
            .session_external_configs
            .lock()
            .await
            .contains(&session),
        "the prompt set the session's configuration"
    );
    assert_repository_skill_in_force(&daemon, session).await;
    drop(client);
    daemon.state.request_shutdown();
    daemon.server.abort();
}

/// The IDs and descriptions of the skills that a client is offered.
async fn offered(client: &BcodeClient, session: Option<SessionId>) -> BTreeMap<String, String> {
    client
        .list_skills(session)
        .await
        .unwrap()
        .skills
        .into_iter()
        .map(|skill| (skill.id.to_string(), skill.description.unwrap_or_default()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_of_one_daemon_offer_the_skills_of_their_own_repositories() {
    let root = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(root.path());
    let client = daemon.client();
    let mut sessions = Vec::new();
    for name in ["first", "second"] {
        let repository = root.path().join(name);
        for source in [".bcode/skills", "skills", ".claude/skills", "team/skills"] {
            let own = format!("{name}-{}", source.replace(['.', '/'], ""));
            let description = format!("description: {name}\n");
            write_skills(
                &repository.join(source),
                &[(&own, &description), ("shared", &description)],
            );
        }
        let session = daemon
            .state
            .sessions
            .create_session(None, repository.clone())
            .await
            .unwrap()
            .id;
        daemon
            .state
            .session_configs
            .lock()
            .await
            .insert(session, skills_config(&[PathBuf::from("team/skills")]));
        sessions.push((name, repository, session));
    }
    for (name, repository, session) in sessions {
        let mut expected = ["bcodeskills", "skills", "claudeskills", "teamskills"]
            .map(|source| (format!("{name}-{source}"), name.to_owned()))
            .into_iter()
            .chain([("shared".to_owned(), name.to_owned())])
            .collect::<BTreeMap<_, _>>();
        assert_eq!(offered(&client, Some(session)).await, expected);
        let described = client
            .describe_skill(Some(session), SkillId::new("shared"))
            .await
            .unwrap();
        assert_eq!(described.summary.description.as_deref(), Some(name));

        // Before there is a session, the client's directory counts. The daemon's configuration
        // has no `team/skills`.
        let elsewhere = BcodeClient::new(daemon.endpoint.clone()).with_runtime_context(Some(
            ClientRuntimeContext {
                working_directory: Some(repository),
                ..ClientRuntimeContext::default()
            },
        ));
        expected.remove(&format!("{name}-teamskills"));
        assert_eq!(offered(&elsewhere, None).await, expected);
    }
    daemon.server.abort();
}

// `Daemon::stop` consumes each daemon, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_offers_the_skills_of_the_clients_configuration_before_a_prompt() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    write_skills(
        &repository.join("team/skills"),
        &[("team-skill", "description: team\n")],
    );
    let daemon = Daemon::start(root.path());
    let session = daemon
        .state
        .sessions
        .create_session(None, repository.clone())
        .await
        .unwrap()
        .id;
    daemon.stop(session).await;

    let daemon = Daemon::start(root.path());
    let (attached, _) = daemon.attach(session).await;
    // A client that brings no configuration does not decide it for the others.
    assert_eq!(
        offered(&daemon.client(), Some(session)).await,
        BTreeMap::new()
    );
    let config = skills_config(&[PathBuf::from("team/skills")]);
    let client = BcodeClient::new(daemon.endpoint.clone()).with_runtime_context(Some(
        ClientRuntimeContext {
            working_directory: Some(repository),
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).unwrap(),
            )),
            ..ClientRuntimeContext::default()
        },
    ));
    let expected = BTreeMap::from([("team-skill".to_owned(), "team".to_owned())]);
    assert_eq!(offered(&client, Some(session)).await, expected);
    client
        .describe_skill(Some(session), SkillId::new("team-skill"))
        .await
        .unwrap();
    client
        .activate_skill(session, SkillId::new("team-skill"))
        .await
        .unwrap();
    // The configuration belongs to the session now.
    assert_eq!(offered(&daemon.client(), Some(session)).await, expected);
    drop(attached);
    daemon.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_cannot_be_read_offers_no_skills_of_the_daemon() {
    let root = tempfile::tempdir().unwrap();
    write_skills(&root.path().join("configured-skills"), &[("daemons", "")]);
    let daemon = Daemon::start(root.path());
    let client = daemon.client();
    let unknown = Some(SessionId::new());
    let listed = client.list_skills(unknown).await.map(|_| ());
    let described = client
        .describe_skill(unknown, SkillId::new("daemons"))
        .await
        .map(|_| ());
    for result in [listed, described] {
        assert!(
            matches!(
                &result,
                Err(bcode_client::ClientError::Server { code, .. }) if code == "session_not_found"
            ),
            "{result:?}"
        );
    }
    daemon.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_active_skill_that_cannot_be_loaded_denies_until_restored_or_deactivated() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session, file) = daemon_with_repository_skill(root.path()).await;
    let definition = std::fs::read_to_string(&file).unwrap();
    let state = &daemon.state;
    for damage in ["malformed", "deleted"] {
        if damage == "malformed" {
            std::fs::write(&file, "---\nid: [\n---\nbroken").unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        // The skill is unknown to a session that discovers its skills only now.
        for rediscover in [false, true] {
            if rediscover {
                state.session_skills.lock().await.remove(&session);
            }
            for tool in ["filesystem.read", "filesystem.write"] {
                let reason = deny_reason(state, session, tool).await;
                assert!(reason.contains("`guarded`"), "{damage}: {reason}");
            }
            assert!(matches!(
                change_model(state, session).await,
                Err(session_operations::SetModelError::ActiveSkillUnavailable(skill))
                    if skill == "guarded"
            ));
            let listed = daemon.client().active_skills(session).await.unwrap();
            assert_eq!(listed.len(), 1);
            assert!(listed[0].unavailable.is_some(), "{listed:?}");
        }
        // Restoring the file is enough, although the session discovered its skills without it.
        std::fs::write(&file, &definition).unwrap();
        forget_when_active_skills_were_missing(state, session).await;
        assert_repository_skill_in_force(&daemon, session).await;
    }
    std::fs::remove_file(&file).unwrap();
    daemon
        .client()
        .deactivate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    assert_eq!(
        judge(state, session, "filesystem.read").await,
        SkillToolPolicyOutcome::NoOpinion
    );
    daemon.server.abort();
}

/// Let the time pass after which a missing active skill is looked for again.
async fn forget_when_active_skills_were_missing(state: &ServerState, session: SessionId) {
    if let Some(later) = state
        .session_skills
        .lock()
        .await
        .get_mut(&session)
        .and_then(|skills| skills.for_active.as_mut())
    {
        later.discovered_at = std::time::Instant::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_follow_a_changed_working_directory_without_a_prompt() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session, _) = daemon_with_repository_skill(root.path()).await;
    daemon
        .client()
        .deactivate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    let other = root.path().join("other");
    write_skills(&other.join(".bcode/skills"), &[("there", "")]);
    session_operations::change_working_directory(&daemon.state, session, other)
        .await
        .unwrap();
    assert!(matches!(
        session_operations::activate_skill(&daemon.state, session, SkillId::new("guarded")).await,
        Err(session_operations::ActivateSkillError::Unknown(_))
    ));
    session_operations::activate_skill(&daemon.state, session, SkillId::new("there"))
        .await
        .unwrap();
    assert!(daemon.active(session).await["there"].contains("Instructions of there."));
    daemon.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_disabled_while_active_stays_in_force_until_it_is_deactivated() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session, _) = daemon_with_repository_skill(root.path()).await;
    let state = &daemon.state;
    let mut disabled = skills_config(&[]);
    disabled.skills.disabled.ids = BTreeSet::from(["guarded".to_owned()]).into_iter().collect();
    let mut off = skills_config(&[]);
    off.skills.enabled = false;
    for config in [disabled, off] {
        let context = ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).unwrap(),
            )),
            ..ClientRuntimeContext::default()
        };
        state
            .set_session_config_from_runtime_context(session, Some(&context))
            .await;
        let reason = deny_reason(state, session, "filesystem.read").await;
        assert!(
            reason.contains("disables skill `guarded`") && reason.contains("deactivated"),
            "{reason}"
        );
        assert!(matches!(
            judge(state, session, "filesystem.write").await,
            SkillToolPolicyOutcome::Allow { .. }
        ));
        assert!(matches!(
            change_model(state, session).await,
            Err(session_operations::SetModelError::SkillRequiredModelActive { disabled: true, .. })
        ));
        let listed = daemon.client().active_skills(session).await.unwrap();
        assert!(listed[0].unavailable.is_some() && listed[0].model_policy.is_some());
    }
    // With skills turned off, checks share one discovery.
    let discovered_at = async || {
        state.session_skills.lock().await[&session]
            .for_active
            .as_ref()
            .unwrap()
            .discovered_at
    };
    forget_when_active_skills_were_missing(state, session).await;
    let before = discovered_at().await;
    deny_reason(state, session, "filesystem.read").await;
    assert_eq!(discovered_at().await, before);
    daemon
        .client()
        .deactivate_skill(session, SkillId::new("guarded"))
        .await
        .unwrap();
    assert_eq!(
        judge(state, session, "filesystem.read").await,
        SkillToolPolicyOutcome::NoOpinion
    );
    daemon.server.abort();
}

#[tokio::test]
async fn unreadable_active_skills_deny_calls_and_are_not_reported_as_none() {
    let root = tempfile::tempdir().unwrap();
    let state = crate::tests::test_server_state(SessionManager::persistent(root.path()).unwrap());
    let unknown = SessionId::new();
    assert!(matches!(
        judge(&state, unknown, "fixture.first").await,
        SkillToolPolicyOutcome::Deny { .. }
    ));
    assert!(
        session_operations::active_skills(&state, unknown)
            .await
            .is_err()
    );
    drop(state);
}
