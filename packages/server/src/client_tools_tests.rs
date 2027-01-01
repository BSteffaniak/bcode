//! Client-provided tools driven end to end: a real IPC provider connection, a fake-provider turn
//! that calls the tool, and the shared permission policy in between.

// Each test's fixture owns the daemon state and socket for the whole test on purpose.
#![allow(clippy::significant_drop_tightening)]

use std::sync::Arc;
use std::time::Duration;

use bcode_client::client_tools::{ClientToolProvider, ClientToolRequest};
use bcode_session::SessionManager;
use bcode_session_models::{
    SessionEventKind, SessionId, SessionOrigin, ToolInvocationResultRecord, TurnAdmissionMetadata,
    TurnExecutionOptions,
};
use bcode_tool::client_tool::{ClientToolDescriptor, ClientToolOutcome, ClientToolPolicy};

use crate::{ServerState, SubmittedModelTurn};

pub struct Fixture {
    pub state: Arc<ServerState>,
    pub client: bcode_client::BcodeClient,
    pub endpoint: bcode_ipc::IpcEndpoint,
    _server: tokio::task::JoinHandle<()>,
    pub workspace: tempfile::TempDir,
    _socket_dir: tempfile::TempDir,
}

/// Build the daemon state and serve it on a private socket. The accept loop ends with the
/// test's runtime.
pub fn fixture() -> Fixture {
    fixture_with_agents(false, "")
}

/// [`fixture`], optionally with the bundled default agents deciding tool exposure and policy,
/// with the agent and tool settings of `config_toml`.
pub fn fixture_with_agents(default_agents: bool, config_toml: &str) -> Fixture {
    fixture_with_options(default_agents, config_toml, false)
}

/// [`fixture_with_agents`], with the fake provider following every `tool-call` line of the
/// prompt in turn when `scripted`.
pub fn fixture_with_options(default_agents: bool, config_toml: &str, scripted: bool) -> Fixture {
    let workspace = tempfile::tempdir().expect("workspace");
    fixture_at(workspace, default_agents, config_toml, scripted)
}

/// [`fixture_with_options`] on the sessions of an earlier fixture in `workspace`.
pub fn fixture_at(
    workspace: tempfile::TempDir,
    default_agents: bool,
    config_toml: &str,
    scripted: bool,
) -> Fixture {
    let sessions = SessionManager::persistent(workspace.path().join("sessions")).expect("sessions");
    let provider = crate::tests::shared_test_plugin(
        include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
        bcode_fake_provider_plugin::plugin_definition,
    );
    let filesystem = crate::tests::shared_test_plugin(
        include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
        bcode_filesystem_plugin::plugin_definition,
    );
    let mut state = crate::tests::test_server_state(sessions);
    let overrides: bcode_config::BcodeConfig =
        toml::from_str(config_toml).expect("daemon configuration");
    state.startup_config.agent = overrides.agent;
    state.startup_config.tools = overrides.tools;
    state.startup_config.permissions = overrides.permissions;
    state.startup_config.model.tool_output = overrides.model.tool_output;
    state.observability = overrides.observability;
    state.trace_store = crate::TraceStore::new(workspace.path().join("traces"));
    let mut enabled = std::collections::BTreeSet::from([
        "bcode.fake-provider".to_owned(),
        "bcode.filesystem".to_owned(),
    ]);
    let mut plugins = vec![provider, filesystem];
    if default_agents {
        enabled.insert("bcode.default-agents".to_owned());
        plugins.push(crate::tests::shared_test_plugin(
            include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
            bcode_default_agents_plugin::plugin_definition,
        ));
    }
    if overrides.plugins.enabled.contains("bcode.question") {
        enabled.insert("bcode.question".to_owned());
        plugins.push(crate::tests::shared_test_plugin(
            include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
            bcode_question_plugin::plugin_definition,
        ));
    }
    let additional = ["bcode.harness", "bcode.shell"]
        .into_iter()
        .filter(|id| overrides.plugins.enabled.contains(*id))
        .collect::<Vec<_>>();
    if !additional.is_empty() {
        let bundled = bcode_bundled_plugins::static_bundled_plugins();
        let ids = bcode_plugin::static_bundled_plugin_ids(&bundled).expect("bundled manifests");
        for (id, plugin) in ids.into_iter().zip(bundled) {
            if additional.contains(&id.as_str()) {
                enabled.insert(id);
                plugins.push(plugin);
            }
        }
    }
    state.plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled,
            disabled: std::collections::BTreeSet::new(),
        },
        &plugins,
    )
    .expect("load plugins");
    if scripted {
        state
            .selected_provider_context
            .settings
            .insert("fake_prompt_tool_directives".into(), "true".into());
    }
    let state = Arc::new(state);
    let socket_dir = crate::tests::test_socket_dir().expect("socket dir");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("server.sock"));
    let listener = crate::LocalIpcListener::bind(&endpoint).expect("listener");
    let server_state = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let state = Arc::clone(&server_state);
            tokio::spawn(async move {
                let _ = crate::handle_client(stream, state).await;
            });
        }
    });
    Fixture {
        state,
        client: client(&endpoint),
        endpoint,
        _server: server,
        workspace,
        _socket_dir: socket_dir,
    }
}

/// A client that supplies a runtime context, as installed Bcode clients do.
pub fn client(endpoint: &bcode_ipc::IpcEndpoint) -> bcode_client::BcodeClient {
    bcode_client::BcodeClient::new(endpoint.clone())
        .with_runtime_context(Some(bcode_ipc::ClientRuntimeContext::default()))
}

fn tool(name: &str, policy: ClientToolPolicy) -> ClientToolDescriptor {
    ClientToolDescriptor {
        name: name.to_owned(),
        description: "Look a key up in the application's live state".to_owned(),
        input_schema: serde_json::json!({"type": "object", "properties": {"key": {"type": "string"}}}),
        policy,
        max_duration_ms: 5_000,
    }
}

pub async fn provider(fixture: &Fixture, policy: ClientToolPolicy) -> ClientToolProvider {
    fixture
        .client
        .client_tool_provider("app", vec![tool("app.lookup", policy)])
        .await
        .expect("register client tools")
}

pub async fn app_session(fixture: &Fixture, provider: &mut ClientToolProvider) -> SessionId {
    provider
        .create_session(
            Some("app session".to_owned()),
            fixture.workspace.path().to_path_buf(),
            Some(SessionOrigin::new("app")),
        )
        .await
        .expect("create app session")
        .id
}

/// Start a fake-provider turn that calls `app.lookup` once and then answers in text.
async fn start_lookup_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
) -> tokio::sync::oneshot::Receiver<crate::ModelTurnCompletion> {
    start_lookup_turn_as(state, session_id, None).await
}

/// [`start_lookup_turn`] under the named agent.
async fn start_lookup_turn_as(
    state: &Arc<ServerState>,
    session_id: SessionId,
    agent: Option<&str>,
) -> tokio::sync::oneshot::Receiver<crate::ModelTurnCompletion> {
    let submitted = crate::submit_session_model_turn_with_admission(
        state,
        session_id,
        r#"tool-call app.lookup {"key":"answer"}"#.to_owned(),
        None,
        TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                provider_plugin_id: Some("bcode.fake-provider".into()),
                model_id: Some("fake-echo".into()),
                agent_profile: agent.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )
    .await
    .expect("admit turn");
    let SubmittedModelTurn::Started { completion, .. } = submitted else {
        panic!("expected a newly started turn");
    };
    completion
}

pub async fn finish(completion: tokio::sync::oneshot::Receiver<crate::ModelTurnCompletion>) {
    tokio::time::timeout(Duration::from_secs(20), completion)
        .await
        .expect("turn finishes")
        .expect("completion channel");
}

pub async fn tool_results(
    state: &ServerState,
    session_id: SessionId,
) -> Vec<ToolInvocationResultRecord> {
    state
        .sessions
        .session_events_range(session_id, 0, u64::MAX, 4096)
        .await
        .expect("history")
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::ToolInvocationResultRecorded { record } => Some(record),
            _ => None,
        })
        .collect()
}

pub async fn pending_permission_ids(state: &ServerState, expected: usize) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pending = state.pending_permissions.lock().await;
            if pending.len() == expected {
                break pending.keys().cloned().collect();
            }
            drop(pending);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permission prompt appears")
}

/// Answer the next invocation with the looked-up key and return the invocation.
pub async fn answer_next(
    provider: &mut ClientToolProvider,
) -> bcode_tool::client_tool::ClientToolInvocation {
    let request = tokio::time::timeout(Duration::from_secs(10), provider.next_request())
        .await
        .expect("invocation arrives")
        .expect("provider connection");
    let ClientToolRequest::Invoke(invocation) = request else {
        panic!("expected an invocation, got {request:?}");
    };
    provider
        .respond(
            invocation.invocation_id.clone(),
            ClientToolOutcome::Completed {
                content: "live value: 42".to_owned(),
            },
        )
        .await
        .expect("answer accepted");
    invocation
}

#[tokio::test]
async fn read_only_client_tool_runs_in_the_app_and_its_result_is_recorded() {
    let fixture = fixture();
    let mut provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = app_session(&fixture, &mut provider).await;
    let completion = start_lookup_turn(&fixture.state, session_id).await;

    let invocation = answer_next(&mut provider).await;
    assert_eq!(invocation.tool_name, "app.lookup");
    assert_eq!(invocation.session_id, session_id.to_string());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&invocation.arguments_json).unwrap(),
        serde_json::json!({"key": "answer"})
    );
    finish(completion).await;

    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(!results[0].is_error);
    assert_eq!(results[0].model_output, "live value: 42");
}

#[tokio::test]
async fn mutating_client_tool_asks_first_and_runs_only_when_approved() {
    for approved in [true, false] {
        let fixture = fixture();
        let mut provider = provider(&fixture, ClientToolPolicy::Mutating).await;
        let session_id = app_session(&fixture, &mut provider).await;
        let completion = start_lookup_turn(&fixture.state, session_id).await;

        let permissions = pending_permission_ids(&fixture.state, 1).await;
        let observer = client(&fixture.endpoint);
        let listed = observer
            .list_permissions()
            .await
            .expect("any client lists it");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].tool_name, "app.lookup");
        assert!(
            observer
                .resolve_permission(permissions[0].clone(), approved)
                .await
                .expect("any client answers it")
        );
        if approved {
            answer_next(&mut provider).await;
        }
        finish(completion).await;

        let results = tool_results(&fixture.state, session_id).await;
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].is_error, !approved, "{results:?}");
        if !approved {
            let nothing =
                tokio::time::timeout(Duration::from_millis(200), provider.next_request()).await;
            assert!(
                nothing.is_err(),
                "a denied call never reaches the app: {nothing:?}"
            );
        }
    }
}

#[tokio::test]
async fn unclaimed_sessions_never_offer_client_tools() {
    let fixture = fixture();
    let mut provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = fixture
        .client
        .create_session_in_working_directory(None, fixture.workspace.path().to_path_buf())
        .await
        .expect("ordinary session")
        .id;
    assert_eq!(fixture.state.client_tools.offered_tools(session_id), []);
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    finish(completion).await;
    let nothing = tokio::time::timeout(Duration::from_millis(200), provider.next_request()).await;
    assert!(nothing.is_err(), "the app is never called: {nothing:?}");
    let results = tool_results(&fixture.state, session_id).await;
    assert!(results.iter().all(|result| result.is_error), "{results:?}");

    provider
        .claim_session(session_id)
        .await
        .expect("explicit claim");
    assert_eq!(
        fixture.state.client_tools.offered_tools(session_id).len(),
        1
    );
    provider.release_session(session_id).await.expect("release");
    assert_eq!(fixture.state.client_tools.offered_tools(session_id), []);
}

#[tokio::test]
async fn app_disconnect_during_a_call_fails_it_without_replay() {
    let fixture = fixture();
    let mut provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = app_session(&fixture, &mut provider).await;
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    let request = tokio::time::timeout(Duration::from_secs(10), provider.next_request())
        .await
        .expect("invocation arrives")
        .expect("connection");
    assert!(matches!(request, ClientToolRequest::Invoke(_)));
    drop(provider);
    finish(completion).await;

    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_error);
    assert!(
        results[0]
            .model_output
            .starts_with(bcode_tool::client_tool::CLIENT_TOOL_DISCONNECTED),
        "{results:?}"
    );
    assert_eq!(fixture.state.client_tools.offered_tools(session_id), []);
}

#[tokio::test]
async fn an_app_attaches_to_a_bcode_session_and_observes_its_own_tool_live() {
    let fixture = fixture();
    let session_id = fixture
        .client
        .create_session_in_working_directory(None, fixture.workspace.path().to_path_buf())
        .await
        .expect("session created by an ordinary client")
        .id;
    let mut provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    provider.claim_session(session_id).await.expect("claim");
    let mut watcher = fixture
        .client
        .watch_session(session_id, 16)
        .await
        .expect("the app attaches to the session");
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    answer_next(&mut provider).await;
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let bcode_client::SessionWatchEvent::Durable(event) =
                watcher.next_event().await.expect("watch")
                && let SessionEventKind::ToolInvocationResultRecorded { record } = event.kind
            {
                break record;
            }
        }
    })
    .await
    .expect("the result is observed live");
    assert_eq!(observed.model_output, "live value: 42");
    finish(completion).await;
}

#[tokio::test]
async fn newest_claim_routes_and_the_previous_claimant_is_told() {
    let fixture = fixture();
    let mut first = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let mut second = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = app_session(&fixture, &mut first).await;
    second
        .claim_session(session_id)
        .await
        .expect("second claim");
    let lost = tokio::time::timeout(Duration::from_secs(5), first.next_request())
        .await
        .expect("claim loss notice")
        .expect("connection");
    assert_eq!(lost, ClientToolRequest::ClaimLost { session_id });

    let completion = start_lookup_turn(&fixture.state, session_id).await;
    answer_next(&mut second).await;
    finish(completion).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results[0].model_output, "live value: 42");
}

#[tokio::test]
async fn registrations_outside_the_namespace_or_bounds_are_rejected_whole() {
    let fixture = fixture();
    let error = fixture
        .client
        .client_tool_provider(
            "app",
            vec![
                tool("app.lookup", ClientToolPolicy::ReadOnly),
                tool("other.lookup", ClientToolPolicy::ReadOnly),
            ],
        )
        .await
        .expect_err("namespace violation");
    assert!(
        matches!(&error, bcode_client::ClientError::Server { code, .. } if code == "client_tools_rejected"),
        "{error:?}"
    );
    let collision = fixture
        .client
        .client_tool_provider(
            "filesystem",
            vec![tool("filesystem.read", ClientToolPolicy::ReadOnly)],
        )
        .await
        .expect_err("plugin tool names are never shadowed");
    assert!(
        matches!(&collision, bcode_client::ClientError::Server { message, .. } if message.contains("filesystem.read")),
        "{collision:?}"
    );
}

#[tokio::test]
async fn a_split_provider_claims_and_answers_while_other_requests_are_in_flight() {
    let fixture = fixture();
    let provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let (handle, mut requests) = provider.into_concurrent();
    let session_id = handle
        .create_session(
            None,
            fixture.workspace.path().to_path_buf(),
            Some(SessionOrigin::new("app")),
        )
        .await
        .expect("create claimed session")
        .id;
    let other = fixture
        .client
        .create_session_in_working_directory(None, fixture.workspace.path().to_path_buf())
        .await
        .expect("ordinary session")
        .id;
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    let request = tokio::time::timeout(Duration::from_secs(10), requests.recv())
        .await
        .expect("invocation arrives")
        .expect("connection open");
    let ClientToolRequest::Invoke(invocation) = request else {
        panic!("expected an invocation, got {request:?}");
    };
    // The invocation is still unanswered while the same connection claims another session.
    handle
        .claim_session(other)
        .await
        .expect("claim while a call runs");
    assert_eq!(fixture.state.client_tools.offered_tools(other).len(), 1);
    handle
        .respond(
            invocation.invocation_id,
            ClientToolOutcome::Completed {
                content: "live value: 42".to_owned(),
            },
        )
        .await
        .expect("answer");
    finish(completion).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results[0].model_output, "live value: 42");

    drop(handle);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .expect("the stream ends")
            .is_none()
    );
}

/// Assert the provider receives nothing for a moment.
async fn assert_never_called(provider: &mut ClientToolProvider) {
    let nothing = tokio::time::timeout(Duration::from_millis(300), provider.next_request()).await;
    assert!(nothing.is_err(), "the app is never called: {nothing:?}");
}

#[tokio::test]
async fn default_agents_offer_claimed_tools_and_configuration_still_decides() {
    // A claim exposes the tool to the default build agent; a read-only call runs.
    let fixture = fixture_with_agents(true, "");
    let mut app = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = app_session(&fixture, &mut app).await;
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    answer_next(&mut app).await;
    finish(completion).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].model_output, "live value: 42");

    // An exact tool rule denying it, or disabling it, keeps every call from the application.
    for config in [
        "[agent.build.permission.tools]\n\"app.lookup\" = \"deny\"\n",
        "[tools]\ndisabled = [\"app.lookup\"]\n",
    ] {
        let fixture = fixture_with_agents(true, config);
        let mut app = provider(&fixture, ClientToolPolicy::ReadOnly).await;
        let session_id = app_session(&fixture, &mut app).await;
        let completion = start_lookup_turn(&fixture.state, session_id).await;
        finish(completion).await;
        assert_never_called(&mut app).await;
        let results = tool_results(&fixture.state, session_id).await;
        assert!(
            results.iter().all(|result| result.is_error),
            "{config}: {results:?}"
        );
    }
}

#[tokio::test]
async fn default_agents_ask_before_claimed_mutating_tools_and_plan_never_runs_them() {
    let fixture = fixture_with_agents(true, "");
    let mut provider = provider(&fixture, ClientToolPolicy::Mutating).await;
    let session_id = app_session(&fixture, &mut provider).await;
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    let permissions = pending_permission_ids(&fixture.state, 1).await;
    assert!(
        fixture
            .client
            .resolve_permission(permissions[0].clone(), true)
            .await
            .expect("answer")
    );
    answer_next(&mut provider).await;
    finish(completion).await;
    assert_eq!(
        tool_results(&fixture.state, session_id).await[0].model_output,
        "live value: 42"
    );

    let planned = app_session(&fixture, &mut provider).await;
    let completion = start_lookup_turn_as(&fixture.state, planned, Some("plan")).await;
    finish(completion).await;
    assert_never_called(&mut provider).await;
    assert!(fixture.state.pending_permissions.lock().await.is_empty());
    let results = tool_results(&fixture.state, planned).await;
    assert!(results.iter().all(|result| result.is_error), "{results:?}");
}

#[tokio::test]
async fn a_call_past_its_deadline_is_cancelled_and_its_effects_reported_unknown() {
    let fixture = fixture();
    let mut slow = tool("app.lookup", ClientToolPolicy::ReadOnly);
    slow.max_duration_ms = 200;
    let mut provider = fixture
        .client
        .client_tool_provider("app", vec![slow])
        .await
        .expect("register");
    let session_id = app_session(&fixture, &mut provider).await;
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    let ClientToolRequest::Invoke(invocation) =
        tokio::time::timeout(Duration::from_secs(10), provider.next_request())
            .await
            .expect("invocation arrives")
            .expect("connection")
    else {
        panic!("expected an invocation");
    };
    let cancel = tokio::time::timeout(Duration::from_secs(10), provider.next_request())
        .await
        .expect("cancel arrives")
        .expect("connection");
    assert_eq!(
        cancel,
        ClientToolRequest::Cancel {
            invocation_id: invocation.invocation_id.clone()
        }
    );
    // A late answer is accepted and dropped.
    provider
        .respond(
            invocation.invocation_id,
            ClientToolOutcome::Completed {
                content: "too late".to_owned(),
            },
        )
        .await
        .expect("late answer accepted");
    finish(completion).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_error);
    assert!(
        results[0]
            .model_output
            .starts_with(bcode_tool::client_tool::CLIENT_TOOL_TIMEOUT),
        "{results:?}"
    );
    assert!(results[0].model_output.contains("unknown"), "{results:?}");
}

#[tokio::test]
async fn providers_claim_a_session_independently() {
    let fixture = fixture();
    let mut app = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let mut other = fixture
        .client
        .client_tool_provider(
            "other",
            vec![tool("other.lookup", ClientToolPolicy::ReadOnly)],
        )
        .await
        .expect("register other provider");
    let session_id = app_session(&fixture, &mut app).await;
    other.claim_session(session_id).await.expect("other claims");
    let offered = fixture
        .state
        .client_tools
        .offered_tools(session_id)
        .into_iter()
        .map(|tool| tool.definition.name)
        .collect::<Vec<_>>();
    assert_eq!(offered, ["app.lookup", "other.lookup"]);
    assert_never_called(&mut app).await;

    // The first provider still answers its own tool.
    let completion = start_lookup_turn(&fixture.state, session_id).await;
    answer_next(&mut app).await;
    finish(completion).await;
    assert_eq!(
        tool_results(&fixture.state, session_id).await[0].model_output,
        "live value: 42"
    );

    other
        .release_session(session_id)
        .await
        .expect("other releases");
    assert_eq!(
        fixture
            .state
            .client_tools
            .offered_tools(session_id)
            .into_iter()
            .map(|tool| tool.definition.name)
            .collect::<Vec<_>>(),
        ["app.lookup"]
    );
}
