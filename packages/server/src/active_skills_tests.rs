//! Active skills stay in force across attaches and daemon restarts, and their tool rules resolve
//! against the tool catalog without letting a failure pass a call.

use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_client::BcodeClient;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

use super::*;

// `Daemon::stop` and `restart` consume each daemon, which the lint does not see.
#[allow(clippy::significant_drop_tightening)]
#[path = "skill_models_tests.rs"]
mod skill_models_tests;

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

/// While this file exists, the provider cannot say which models it has.
fn models_unavailable(root: &Path) -> PathBuf {
    root.join("models-unavailable")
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
        Self::start_with(root, bcode_config::SkillAutoActivateMode::default())
    }

    /// A daemon whose own configuration sets `auto_activate`.
    fn start_with(root: &Path, auto_activate: bcode_config::SkillAutoActivateMode) -> Self {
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
        state.startup_config.skills.auto_activate = auto_activate;
        state.selected_provider_context.settings.insert(
            "fake_models_unavailable_file".to_owned(),
            models_unavailable(root).display().to_string(),
        );
        // As in a daemon that a client started, so that clients may bring a configuration.
        state.startup_plugin_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &state.startup_config,
            &state.default_plugin_ids,
        );
        let state = Arc::new(state);
        state.share(&state);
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

/// How the call is decided, without a question to anyone.
async fn decide_unasked(
    state: &ServerState,
    session: SessionId,
    request: &ToolAuthorizationRequest,
    mode: bcode_session_models::TurnPermissionMode,
) -> ToolAuthorizationDecision {
    let cancel = TurnCancelState::default();
    let decision = ServerAuthorizationCoordinator::new(
        state,
        session,
        &cancel,
        1,
        bcode_session_models::TurnToolPolicy::Enabled,
        mode,
        "build",
    )
    .authorize_one(request, None);
    let decision = Box::pin(tokio::time::timeout(Duration::from_secs(20), decision))
        .await
        .expect("nobody is asked");
    assert!(state.pending_permissions.lock().await.is_empty());
    decision
}

#[tokio::test]
async fn a_remembered_deny_holds_in_every_mode_that_applies_permission_rules() {
    use bcode_session_models::TurnPermissionMode;

    const TEST: &str =
        "active_skills_tests::a_remembered_deny_holds_in_every_mode_that_applies_permission_rules";
    if atlas_permission_tests::run_isolated(TEST).is_some() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut state = fixture_state!(
        AnsweringTools,
        ANSWERING_MANIFEST,
        "test.answering-tools",
        root.path()
    );
    let session = session_with_rules(&mut state, root.path(), "ask").await;
    let mut needs_permission = read_only_call(session, "fixture.first");
    needs_permission.facts[0].metadata["requires_permission"] = serde_json::json!(true);

    for tool in ["fixture.first", "fixture.second"] {
        let key = skill_tool_decision_key(&state, session, tool)
            .await
            .unwrap();
        interaction_operations::remember_skill_tool_decision(key, SkillToolDecision::Deny);
    }
    let skill_asks = read_only_call(session, "fixture.second");
    for (request, mode) in [
        // The skill asks.
        (&skill_asks, TurnPermissionMode::Enforce),
        (&skill_asks, TurnPermissionMode::AlwaysAsk),
        // The skill allows the tool. The agent's policy asks, or the mode does.
        (&needs_permission, TurnPermissionMode::Enforce),
        (&needs_permission, TurnPermissionMode::AlwaysAsk),
    ] {
        let decision = decide_unasked(&state, session, request, mode).await;
        assert!(
            matches!(&decision, ToolAuthorizationDecision::Deny(reason) if reason.contains("remembered")),
            "{} in {mode:?}: {decision:?}",
            request.call.name
        );
    }
    // Bypass applies no rules of agents or skills, and so no answers to their questions.
    for request in [&skill_asks, &needs_permission] {
        assert!(matches!(
            decide_unasked(&state, session, request, TurnPermissionMode::Bypass).await,
            ToolAuthorizationDecision::Allow
        ));
    }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_block_list_of_a_repository_skill_limits_the_tools_of_its_session() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repository");
    write_skills(
        &repository.join(".bcode/skills"),
        &[
            ("listed", "allowed-tools:\n  - filesystem.write\n"),
            ("unreadable", "allowed-tools:\n  read: true\n"),
        ],
    );
    // The daemon was started in this package's directory, which has none of these.
    let daemon = Daemon::start(root.path());
    let session = daemon
        .state
        .sessions
        .create_session(None, repository)
        .await
        .unwrap()
        .id;
    let client = daemon.client();
    client
        .activate_skill(session, SkillId::new("listed"))
        .await
        .unwrap();
    assert!(matches!(
        judge(&daemon.state, session, "filesystem.write").await,
        SkillToolPolicyOutcome::Allow { .. }
    ));
    assert!(matches!(
        judge(&daemon.state, session, "filesystem.read").await,
        SkillToolPolicyOutcome::Ask { .. }
    ));

    let listed = client.list_skills(Some(session)).await.unwrap();
    assert!(
        listed
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("allowed-tools")),
        "{listed:?}"
    );
    assert!(
        client
            .activate_skill(session, SkillId::new("unreadable"))
            .await
            .is_err()
    );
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

/// What a prompt did to the skills of its session.
#[derive(Debug, Default, PartialEq, Eq)]
struct Matched {
    suggested: BTreeSet<String>,
    started: Vec<String>,
    loaded: Vec<String>,
    notes: usize,
}

/// The request a client sends a prompt with.
#[derive(Debug, Clone, Copy)]
enum Request {
    UserMessage,
    /// The TUI and commands that name a placement.
    Prompt,
    /// Commands and programs.
    Turn,
}

/// Send `text` as a person does, under `config`, and wait for the turn's end.
async fn prompt(
    daemon: &Daemon,
    session: SessionId,
    config: &bcode_config::BcodeConfig,
    text: &str,
) -> Matched {
    let admission = bcode_session_models::TurnAdmissionMetadata::default();
    prompt_with(
        daemon,
        session,
        config,
        text,
        Request::UserMessage,
        admission,
    )
    .await
}

/// Send `text` with `request` under `config` and wait for the turn's end. A user message takes no
/// `admission`.
async fn prompt_with(
    daemon: &Daemon,
    session: SessionId,
    config: &bcode_config::BcodeConfig,
    text: &str,
    request: Request,
    admission: bcode_session_models::TurnAdmissionMetadata,
) -> Matched {
    let client = daemon
        .client()
        .with_runtime_context(Some(ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(config).unwrap(),
            )),
            ..ClientRuntimeContext::default()
        }));
    let before = client.session_history(session).await.unwrap().len();
    let text = text.to_owned();
    match request {
        Request::UserMessage => {
            let placement = bcode_session_models::PromptPlacement::FollowUp;
            client
                .send_user_message(session, text, placement)
                .await
                .unwrap();
        }
        Request::Prompt => {
            let id = bcode_session_models::SubmissionId(uuid::Uuid::new_v4().to_string());
            let placement = bcode_session_models::SubmissionPlacement::FollowUp;
            client
                .submit_prompt(session, id, text, placement, admission)
                .await
                .unwrap();
        }
        Request::Turn => {
            client.submit_turn(session, text, admission).await.unwrap();
        }
    }
    matched_since(&client, session, before).await
}

/// What the turn that follows the first `before` events did, once it has ended.
async fn matched_since(client: &BcodeClient, session: SessionId, before: usize) -> Matched {
    let events = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let events = client
                .session_history(session)
                .await
                .unwrap()
                .split_off(before);
            if events
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
            {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let Ok(events) = events else {
        let events = client.session_history(session).await.unwrap();
        panic!("the turn did not end: {:?}", &events[before..]);
    };
    let mut matched = Matched::default();
    for event in events {
        match event.kind {
            SessionEventKind::SkillSuggested { skill_id, .. } => {
                matched.suggested.insert(skill_id.to_string());
            }
            SessionEventKind::SkillInvoked { skill_id, .. } => {
                matched.started.push(skill_id.to_string());
            }
            SessionEventKind::SkillContextLoaded { skill_id, .. } => {
                matched.loaded.push(skill_id.to_string());
            }
            SessionEventKind::PluginStatusNote { text, .. } if text.contains("auto_activate") => {
                matched.notes += 1;
            }
            _ => {}
        }
    }
    matched
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_starts_or_suggests_only_what_the_setting_and_the_skills_allow() {
    use bcode_config::SkillAutoActivateMode as Mode;

    let root = tempfile::tempdir().unwrap();
    let keywords = |words: &[&str], more: &str| {
        format!("activation:\n  keywords: [{}]\n{more}", words.join(", "))
    };
    write_skills(
        &root.path().join("configured-skills"),
        &[
            ("one-word", &keywords(&["deploy"], "")),
            ("two-words", &keywords(&["deploy", "staging"], "")),
            (
                "hidden",
                &keywords(
                    &["deploy", "staging", "release"],
                    "disable-model-invocation: true\n",
                ),
            ),
            (
                "other-model",
                &keywords(
                    &["deploy", "staging", "release"],
                    &format!("required_model: {REQUIRED_MODEL}\n"),
                ),
            ),
            ("disabled", &keywords(&["deploy", "staging", "release"], "")),
        ],
    );
    let daemon = Daemon::start(root.path());
    let session = daemon
        .state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    change_model(&daemon.state, session).await.unwrap();
    let mut config = skills_config(&[root.path().join("configured-skills")]);
    config.skills.disabled.ids = BTreeSet::from(["disabled".to_owned()])
        .into_iter()
        .collect();
    let names = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
    let text = "deploy the release to staging";

    // Each prompt brings the setting, so a change applies from the next one.
    config.skills.auto_activate = Mode::Off;
    assert_eq!(
        prompt(&daemon, session, &config, text).await,
        Matched::default()
    );

    config.skills.auto_activate = Mode::Suggest;
    assert_eq!(
        prompt(&daemon, session, &config, text).await,
        Matched {
            suggested: names(&["one-word", "two-words", "hidden", "other-model"]),
            ..Matched::default()
        }
    );

    config.skills.auto_activate = Mode::On;
    assert_eq!(
        prompt(&daemon, session, &config, text).await,
        Matched {
            suggested: names(&["one-word", "hidden", "other-model"]),
            started: vec!["two-words".to_owned()],
            loaded: vec!["two-words".to_owned()],
            notes: 1,
        }
    );
    assert_eq!(daemon.active(session).await, BTreeMap::new());

    // A part of a word suggests but does not start.
    assert_eq!(
        prompt(&daemon, session, &config, "redeployed").await,
        Matched {
            suggested: names(&["one-word", "two-words", "hidden", "other-model"]),
            ..Matched::default()
        }
    );
    daemon.state.request_shutdown();
    daemon.server.abort();
}

/// Rules hold only for active skills, so a skill that has some must not start without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_with_tool_rules_is_suggested_and_not_started() {
    let root = tempfile::tempdir().unwrap();
    // Each of these matches more words than `free`, so it would be started if it could be.
    let ruled = [
        ("allowed", "allowed-tools: Read\n"),
        ("tools", "tools: [filesystem.read]\n"),
        ("listed", "permissions:\n  tools: [filesystem.read]\n"),
        (
            "category",
            "permissions:\n  categories: [filesystem.read]\n",
        ),
        ("strict", "permissions:\n  mode: strict\n"),
        (
            "warn",
            "permissions:\n  mode: warn\n  tools: [filesystem.read]\n",
        ),
    ];
    let words = |words: &str, more: &str| format!("activation:\n  keywords: [{words}]\n{more}");
    let mut skills = ruled
        .map(|(id, rules)| (id, words("deploy, staging, release", rules)))
        .to_vec();
    skills.push(("free", words("deploy", "")));
    let directory = root.path().join("configured-skills");
    let write = |skills: &[(&str, String)]| {
        let skills = skills.iter().map(|(id, matter)| (*id, matter.as_str()));
        write_skills(&directory, &skills.collect::<Vec<_>>());
    };
    write(&skills);
    let daemon = Daemon::start(root.path());
    let session = daemon
        .state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    change_model(&daemon.state, session).await.unwrap();
    let mut config = skills_config(std::slice::from_ref(&directory));
    config.skills.auto_activate = bcode_config::SkillAutoActivateMode::On;
    let started = |id: &str, suggested: BTreeSet<String>| Matched {
        suggested,
        started: vec![id.to_owned()],
        loaded: vec![id.to_owned()],
        notes: 1,
    };
    let text = "deploy the release to staging";
    let mut suggested = ruled
        .map(|(id, _)| id.to_owned())
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        prompt(&daemon, session, &config, text).await,
        started("free", suggested.clone())
    );

    // Rules that are switched off keep no skill from starting.
    let off = "permissions:\n  mode: disabled\n  tools: [filesystem.read]\n";
    write(&[("off", words("deploy, staging, release", off))]);
    // Skills are read again for another configuration.
    config.skills.disabled.ids = std::iter::once("absent".to_owned()).collect();
    suggested.insert("free".to_owned());
    assert_eq!(
        prompt(&daemon, session, &config, text).await,
        started("off", suggested)
    );
    daemon.state.request_shutdown();
    daemon.server.abort();
}

/// A daemon with one skill for `deploy`, and a session of it.
async fn daemon_with_deploy_skill(
    root: &Path,
    auto_activate: bcode_config::SkillAutoActivateMode,
) -> (Daemon, SessionId, bcode_config::BcodeConfig) {
    let skills = root.join("configured-skills");
    write_skills(
        &skills,
        &[("deploy", "activation:\n  keywords: [deploy]\n")],
    );
    let daemon = Daemon::start_with(root, auto_activate);
    let session = daemon
        .state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id;
    change_model(&daemon.state, session).await.unwrap();
    (daemon, session, skills_config(&[skills]))
}

fn only_suggested() -> Matched {
    Matched {
        suggested: BTreeSet::from(["deploy".to_owned()]),
        ..Matched::default()
    }
}

fn started() -> Matched {
    Matched {
        started: vec!["deploy".to_owned()],
        loaded: vec!["deploy".to_owned()],
        notes: 1,
        ..Matched::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_follows_the_configuration_of_the_prompt_not_of_the_daemon_or_the_last_one() {
    use bcode_config::SkillAutoActivateMode as Mode;

    let root = tempfile::tempdir().unwrap();
    let (daemon, session, mut config) = daemon_with_deploy_skill(root.path(), Mode::On).await;
    for request in [Request::Prompt, Request::Turn] {
        let mut send = async |mode| {
            config.skills.auto_activate = mode;
            let admission = bcode_session_models::TurnAdmissionMetadata::default();
            prompt_with(&daemon, session, &config, "deploy it", request, admission).await
        };
        // The first of these is also the first prompt of the session.
        assert_eq!(send(Mode::Off).await, Matched::default(), "{request:?}");
        assert_eq!(send(Mode::On).await, started(), "{request:?}");
        assert_eq!(send(Mode::Suggest).await, only_suggested(), "{request:?}");
        // A skill disabled with this prompt is not even named.
        let mut disabled = config.clone();
        disabled.skills.auto_activate = Mode::On;
        disabled.skills.disabled.ids = std::iter::once("deploy".to_owned()).collect();
        let admission = bcode_session_models::TurnAdmissionMetadata::default();
        assert_eq!(
            prompt_with(&daemon, session, &disabled, "deploy it", request, admission).await,
            Matched::default(),
            "{request:?}"
        );
    }
    daemon.state.request_shutdown();
    daemon.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn words_that_no_person_wrote_do_not_start_a_skill() {
    use bcode_config::SkillAutoActivateMode as Mode;
    use bcode_session_models::{
        TurnAdmissionMetadata, TurnExecutionCorrelation, TurnExecutionOptions, TurnOrigin,
        TurnStructuredOutputRequest,
    };

    let root = tempfile::tempdir().unwrap();
    let (daemon, session, mut config) = daemon_with_deploy_skill(root.path(), Mode::On).await;
    config.skills.auto_activate = Mode::On;
    let origin = |correlation_id: Option<&str>| TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: "test".to_owned(),
            correlation_id: correlation_id.map(str::to_owned),
            display_label: None,
        }),
        ..TurnAdmissionMetadata::default()
    };
    let execution = |execution| TurnAdmissionMetadata {
        execution,
        ..TurnAdmissionMetadata::default()
    };
    let structured = execution(TurnExecutionOptions {
        structured_output: Some(TurnStructuredOutputRequest {
            name: "result".to_owned(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
            max_corrections: 0,
        }),
        ..TurnExecutionOptions::default()
    });
    let step = execution(TurnExecutionOptions {
        correlation: Some(TurnExecutionCorrelation {
            execution_id: "run".to_owned(),
            unit_id: "step".to_owned(),
            attempt: 1,
        }),
        ..TurnExecutionOptions::default()
    });
    for (admission, expected) in [
        // The command line names itself as the origin of what a person wrote.
        (origin(None), started()),
        (origin(Some("task")), only_suggested()),
        (structured, only_suggested()),
        (step, only_suggested()),
    ] {
        let case = format!("{admission:?}");
        let request = Request::Turn;
        assert_eq!(
            prompt_with(&daemon, session, &config, "deploy it", request, admission).await,
            expected,
            "{case}"
        );
    }

    let client = daemon.client();
    let history = client.session_history(session).await.unwrap();
    // The report's turn runs with the configuration of the client that prompted last, which must
    // still be connected.
    let prompted_by = history.iter().rev().find_map(|event| match event.kind {
        SessionEventKind::SubmissionActivated { client_id, .. } => Some(client_id),
        _ => None,
    });
    let context = ClientRuntimeContext {
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(&config).unwrap(),
        )),
        ..ClientRuntimeContext::default()
    };
    daemon
        .state
        .client_runtime_contexts
        .lock()
        .await
        .insert(prompted_by.unwrap(), context);
    let before = history.len();
    crate::session_notifications::deliver(
        &daemon.state,
        session,
        crate::session_notifications::SessionNotification {
            producer: "test".to_owned(),
            idempotency_key: "report".to_owned(),
            text: "The child says: deploy it".to_owned(),
            display_label: "Report".to_owned(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        matched_since(&client, session, before).await,
        only_suggested()
    );
    daemon.state.request_shutdown();
    daemon.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_without_an_origin_does_not_start_a_skill() {
    let root = tempfile::tempdir().unwrap();
    let mode = bcode_config::SkillAutoActivateMode::On;
    let (daemon, session, _) = daemon_with_deploy_skill(root.path(), mode).await;
    let client = daemon.client();
    let child = SessionId::new();
    let request = bcode_session_models::SessionSpawnRequest {
        version: 1,
        creation: bcode_session_models::SessionChildCreateRequest {
            child_id: child,
            parent_id: session,
            name: None,
            working_directory: root.path().to_path_buf(),
        },
        worktree_directory: None,
        input: "deploy it".to_owned(),
        admission: bcode_session_models::TurnAdmissionMetadata::default(),
        auth_profile: None,
        managed: None,
        delegation: None,
    };
    // Without a client's configuration the child uses the daemon's.
    let spawned = Box::pin(crate::session_spawning::spawn(
        &daemon.state,
        ClientId::new(),
        request,
    ))
    .await;
    assert_eq!(spawned.failure, None);
    assert_eq!(matched_since(&client, child, 0).await, only_suggested());
    daemon.state.request_shutdown();
    daemon.server.abort();
}

/// The skill that the turn of `message` gets when it goes on after a restart.
async fn resumed_skill(
    state: &ServerState,
    session: SessionId,
    message: &bcode_session_models::SessionEvent,
) -> Option<String> {
    crate::skill_matching::apply(state, session, message, true).await;
    let given = state
        .turn_skills
        .lock()
        .await
        .remove(&(session, message.sequence));
    given.map(|given| given.skill_id.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovered_turn_keeps_its_skill_without_naming_it_again() {
    use bcode_config::SkillAutoActivateMode as Mode;

    let root = tempfile::tempdir().unwrap();
    let (daemon, session, mut config) = daemon_with_deploy_skill(root.path(), Mode::On).await;
    config.skills.auto_activate = Mode::On;
    assert_eq!(
        prompt(&daemon, session, &config, "deploy it").await,
        started()
    );
    assert_eq!(
        prompt(&daemon, session, &config, "nothing to match").await,
        Matched::default()
    );
    // The work of a turn is recorded as finished after the turn itself.
    crate::delegation_queue_tests::wait_for("the work of both turns finished", || async {
        let history = daemon.state.sessions.session_history(session).await;
        let finished = history
            .unwrap()
            .into_iter()
            .filter(|event| matches!(event.kind, SessionEventKind::RuntimeWorkFinished { .. }));
        finished.count() == 2
    })
    .await;
    let history = daemon
        .state
        .sessions
        .session_history(session)
        .await
        .unwrap();
    let messages: Vec<_> = history
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                SessionEventKind::UserMessage { .. } | SessionEventKind::SubmissionActivated { .. }
            )
        })
        .collect();
    assert_eq!(messages.len(), 2);
    for (message, skill) in messages.into_iter().zip([Some("deploy"), None]) {
        let given = resumed_skill(&daemon.state, session, message).await;
        assert_eq!(given.as_deref(), skill);
    }
    let after = daemon
        .state
        .sessions
        .session_history(session)
        .await
        .unwrap();
    assert_eq!(after.len(), history.len());
    daemon.state.request_shutdown();
    daemon.server.abort();
}
