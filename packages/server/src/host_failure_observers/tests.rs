use super::{
    Admission, HostFailure, HostFailureKind, MAX_FACTS_PER_SESSION, MAX_REMEMBERED_FACTS,
    MAX_TRACKED_SESSIONS, fact,
};
use crate::{
    RuntimeCommandContext, SessionEventKind, SessionId, SessionManager, TurnCancelState,
    activity_changes::ActivityCounter, tool_host_retry::ToolBatchOutcome,
};
use bcode_plugin_sdk::host_failure;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

const OBSERVER_MANIFEST: &str = "id='test.failure-observer'\nname='Failure observer'\nversion='0.0.1'\n[[services]]\ninterface_id='host-failure-observer/v1'\nname='Observer'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
const TOOLS_MANIFEST: &str = "id='test.fixture-tools'\nname='Fixture tools'\nversion='0.0.1'\n[[services]]\ninterface_id='tool/v2'\nname='Tools'\n[concurrency]\ntype='concurrent'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
const PANIC_MANIFEST: &str = "id='test.panicking-tools'\nname='Panicking tools'\nversion='0.0.1'\n[[services]]\ninterface_id='tool/v2'\nname='Tools'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
const BROKEN_MANIFEST: &str = "id='test.broken-tools'\nname='Broken tools'\nversion='0.0.1'\n[[services]]\ninterface_id='tool/v2'\nname='Tools'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

static OBSERVED: Mutex<Vec<HostFailure>> = Mutex::new(Vec::new());

#[derive(Default)]
struct Observer;
impl Plugin for Observer {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn host_failure::contract::v1::HostFailureObserver>();
    }
}
impl host_failure::contract::v1::HostFailureObserver for Observer {
    fn observe(
        &self,
        _cx: &Call,
        failure: HostFailure,
    ) -> impl Future<Output = author::Result<()>> + Send {
        OBSERVED.lock().unwrap().push(failure);
        std::future::ready(Ok(()))
    }
}

fn definition(name: &str, input_schema: serde_json::Value) -> bcode_tool::ToolDefinition {
    bcode_tool::ToolDefinition {
        name: name.into(),
        description: "fixture".into(),
        input_schema,
    }
}

fn fixture_definitions() -> Vec<bcode_tool::ToolDefinition> {
    vec![
        definition("fixture.echo", serde_json::json!({"type": "object"})),
        definition(
            "fixture.strict",
            serde_json::json!({
                "type": "object",
                "required": ["path"],
                "properties": {"path": {"type": "string"}},
            }),
        ),
    ]
}

/// Lists `definitions`.
fn listed(definitions: Vec<bcode_tool::ToolDefinition>) -> bcode_tool::ToolList {
    bcode_tool::ToolList {
        tools: definitions,
        discovery: BTreeMap::new(),
        cache_policy: None,
    }
}

/// Echoes the session runtime host context, and rejects missing arguments.
fn prepared(
    preparation: &bcode_tool::ToolPreparationRequest,
    definitions: Vec<bcode_tool::ToolDefinition>,
) -> author::Result<bcode_tool::ToolPreparationResponse> {
    bcode_plugin_sdk::prepare_tool(preparation, definitions, |request, definition| {
        if definition.name == "fixture.strict" && request.invocation.arguments.get("path").is_none()
        {
            return Err("path is required".into());
        }
        let runtime =
            bcode_tool::ToolSessionRuntimeContext::from_host_context(&request.host_context);
        Ok(bcode_plugin_sdk::ToolPolicyPreparation::read_only()
            .with_descriptor(serde_json::to_value(runtime).unwrap()))
    })
    .map_err(author::Error::from)
}

/// `$plugin` serves `tool/v2`, listing `$listed`; `fixture.panic` panics.
macro_rules! fixture_tools {
    ($plugin:ident, $listed:expr) => {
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
                std::future::ready($listed.map(listed))
            }

            fn prepare_tool(
                &self,
                _cx: &Call,
                preparation: bcode_tool::ToolPreparationRequest,
            ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send
            {
                std::future::ready(
                    $listed.and_then(|definitions| prepared(&preparation, definitions)),
                )
            }

            fn invoke_tool(
                &self,
                _cx: &Call,
                invocation: bcode_tool::ToolInvocationRequest,
                _events: TypedServiceEventSink<bcode_tool::ToolEvent>,
                _cancellation: bmux_plugin_sdk::ServiceCancellation,
            ) -> impl Future<Output = author::Result<bcode_tool::ToolInvocationResponse>> + Send
            {
                assert_ne!(invocation.name, "fixture.panic", "fixture panic");
                std::future::ready($listed.map(|_| bcode_tool::ToolInvocationResponse {
                    output: invocation.preparation_descriptor.to_string(),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                }))
            }
        }
    };
}
fixture_tools!(FixtureTools, author::Result::Ok(fixture_definitions()));
fixture_tools!(
    PanickingTools,
    author::Result::Ok(vec![definition("fixture.panic", serde_json::json!({}))])
);
fixture_tools!(
    BrokenTools,
    author::Result::<Vec<bcode_tool::ToolDefinition>>::Err(author::Error::service(
        "unavailable",
        "fixture discovery unavailable",
    ))
);

macro_rules! fixture {
    ($manifest:expr, $plugin:ty, $service:tt) => {
        bcode_plugin::StaticBundledPlugin::from_definition($manifest, || {
            fixture_definition!($plugin, $manifest, [$service])
        })
    };
}

/// Fixture tools, optionally with the observer and a plugin whose discovery fails.
fn fixture_state(sessions: SessionManager, observe: bool, broken: bool) -> crate::ServerState {
    let mut state = crate::tests::test_server_state(sessions);
    let mut enabled = BTreeSet::from([
        "test.fixture-tools".to_owned(),
        "test.panicking-tools".to_owned(),
    ]);
    if observe {
        enabled.insert("test.failure-observer".to_owned());
    }
    if broken {
        enabled.insert("test.broken-tools".to_owned());
    }
    state.plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled,
            disabled: BTreeSet::new(),
        },
        &[
            fixture!(
                OBSERVER_MANIFEST,
                Observer,
                (
                    host_failure::contract::SERVICE_DESCRIPTOR,
                    host_failure::bpdl::SERVICE_PACKAGES
                )
            ),
            fixture!(
                TOOLS_MANIFEST,
                FixtureTools,
                (
                    bcode_tool::contract::SERVICE_DESCRIPTOR,
                    bcode_tool::bpdl::SERVICE_PACKAGES
                )
            ),
            fixture!(
                PANIC_MANIFEST,
                PanickingTools,
                (
                    bcode_tool::contract::SERVICE_DESCRIPTOR,
                    bcode_tool::bpdl::SERVICE_PACKAGES
                )
            ),
            fixture!(
                BROKEN_MANIFEST,
                BrokenTools,
                (
                    bcode_tool::contract::SERVICE_DESCRIPTOR,
                    bcode_tool::bpdl::SERVICE_PACKAGES
                )
            ),
        ],
    )
    .unwrap();
    state
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> bcode_model::ToolCall {
    bcode_model::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

async fn run_batch(
    state: &Arc<crate::ServerState>,
    session_id: SessionId,
    calls: Vec<bcode_model::ToolCall>,
    execution: &bcode_session_models::TurnExecutionOptions,
) -> ToolBatchOutcome {
    let (_followups, followup_rx) = tokio::sync::mpsc::channel(1);
    let mut followup_rx = crate::FollowupQueue::new(followup_rx);
    let (_steering, mut steering_rx) = tokio::sync::mpsc::channel(1);
    let (_cancel, mut cancel_rx) = tokio::sync::mpsc::channel(1);
    let queued = ActivityCounter::new(0);
    let mut context = RuntimeCommandContext::new(
        &mut followup_rx,
        &mut steering_rx,
        &mut cancel_rx,
        &queued,
        Arc::new(tokio::sync::Mutex::new(None)),
    );
    tokio::time::timeout(
        Duration::from_secs(30),
        crate::execute_model_tool_batch(
            state,
            session_id,
            calls,
            &BTreeMap::new(),
            Arc::new(TurnCancelState::default()),
            &mut context,
            execution,
            bcode_tool::ToolExecutionOptions::default(),
            None,
        ),
    )
    .await
    .expect("tool batch settles")
}

fn bypass() -> bcode_session_models::TurnExecutionOptions {
    bcode_session_models::TurnExecutionOptions {
        permission_mode: bcode_session_models::TurnPermissionMode::Bypass,
        ..bcode_session_models::TurnExecutionOptions::default()
    }
}

async fn observed_matching(
    count: usize,
    filter: impl Fn(&HostFailure) -> bool,
) -> Vec<HostFailure> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let matching = OBSERVED
            .lock()
            .unwrap()
            .iter()
            .filter(|failure| filter(failure))
            .cloned()
            .collect::<Vec<_>>();
        if matching.len() >= count || tokio::time::Instant::now() >= deadline {
            return matching;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn recorded_outputs(
    state: &crate::ServerState,
    session_id: SessionId,
) -> BTreeMap<String, (bool, String)> {
    state
        .sessions
        .session_history(session_id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::ToolInvocationResultRecorded { record } => {
                Some((record.invocation_id, (record.is_error, record.model_output)))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn model_tool_batch_reports_each_failure_kind_once_to_observers() {
    let workspace = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(workspace.path().join("sessions")).unwrap();
    let session_id = sessions
        .create_session(None, workspace.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let state = Arc::new(fixture_state(sessions, true, false));
    run_batch(
        &state,
        session_id,
        vec![
            call("ok", "fixture.echo", serde_json::json!({})),
            call("missing", "fixture.missing", serde_json::json!({})),
            call("strict", "fixture.strict", serde_json::json!({"other": 1})),
            call("panic", "fixture.panic", serde_json::json!({})),
        ],
        &bypass(),
    )
    .await;
    let session = session_id.to_string();
    let for_session = |failure: &HostFailure| failure.session_id.as_deref() == Some(&session);
    let observed = observed_matching(3, for_session).await;
    let by_kind = observed
        .iter()
        .map(|failure| (failure.kind.as_str(), failure))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(by_kind.len(), 3, "{observed:#?}");
    let unknown = by_kind[HostFailureKind::UnknownTool.as_str()];
    assert_eq!(unknown.tool_name.as_deref(), Some("fixture.missing"));
    let rejected = by_kind[HostFailureKind::ArgumentsRejected.as_str()];
    assert_eq!(rejected.tool_name.as_deref(), Some("fixture.strict"));
    assert_eq!(rejected.plugin_id.as_deref(), Some("test.fixture-tools"));
    assert_eq!(rejected.failure_class.as_deref(), Some("schema_violation"));
    let panicked = by_kind[HostFailureKind::InvocationFailed.as_str()];
    assert_eq!(panicked.tool_name.as_deref(), Some("fixture.panic"));
    assert_eq!(panicked.plugin_id.as_deref(), Some("test.panicking-tools"));
    assert_eq!(panicked.failure_class.as_deref(), Some("panic"));
    for failure in &observed {
        assert!(
            failure.summary.as_ref().is_some_and(|summary| {
                summary.len() <= 200 && !summary.contains("fixture panic")
            })
        );
    }
    let outputs = recorded_outputs(&state, session_id).await;
    assert!(!outputs["ok"].0, "a healthy sibling still succeeds");
    assert!(outputs["panic"].0);

    // Repeating the same failures in the same session reports nothing new.
    run_batch(
        &state,
        session_id,
        vec![
            call("missing-again", "fixture.missing", serde_json::json!({})),
            call("strict-again", "fixture.strict", serde_json::json!({})),
        ],
        &bypass(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        observed_matching(0, for_session).await.len(),
        observed.len()
    );

    // Discovery reports a plugin that cannot list its tools, once per daemon.
    let broken = |failure: &HostFailure| {
        failure.kind == HostFailureKind::PluginUnavailable
            && failure.plugin_id.as_deref() == Some("test.broken-tools")
    };
    drop(state);
    let state = fixture_state(SessionManager::default(), true, true);
    for _ in 0..3 {
        tokio::time::timeout(
            Duration::from_secs(30),
            crate::collect_tool_definitions(&state),
        )
        .await
        .expect("discovery settles");
    }
    let unavailable = observed_matching(1, broken).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(observed_matching(0, broken).await.len(), 1);
    assert_eq!(unavailable[0].session_id, None);
    assert_eq!(unavailable[0].failure_class.as_deref(), Some("unavailable"));
    drop(state);
}

#[tokio::test]
async fn prepared_plugin_tool_receives_session_runtime_context() {
    let workspace = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(workspace.path().join("sessions")).unwrap();
    let session_id = sessions
        .create_session(None, workspace.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let state = Arc::new(fixture_state(sessions, false, false));
    let execution = bcode_session_models::TurnExecutionOptions {
        agent_profile: Some("plan".into()),
        provider_plugin_id: Some("fixture.provider".into()),
        model_id: Some("fixture-model".into()),
        ..bypass()
    };
    let outcome = run_batch(
        &state,
        session_id,
        vec![call("echo", "fixture.echo", serde_json::json!({}))],
        &execution,
    )
    .await;
    assert_eq!(outcome, ToolBatchOutcome::Completed);
    let (is_error, output) = recorded_outputs(&state, session_id).await["echo"].clone();
    assert!(!is_error, "{output}");
    let context: bcode_tool::ToolSessionRuntimeContext = serde_json::from_str(&output).unwrap();
    assert_eq!(
        context,
        bcode_tool::ToolSessionRuntimeContext {
            session_id: session_id.to_string(),
            agent_id: Some("plan".into()),
            provider_plugin_id: Some("fixture.provider".into()),
            model_id: Some("fixture-model".into()),
        }
    );

    // Host preparation outside a model turn still identifies the session.
    let (_, preparation) = crate::prepare_server_tool(
        &state,
        session_id,
        &call("direct", "fixture.echo", serde_json::json!({})),
    )
    .await
    .unwrap();
    let context: bcode_tool::ToolSessionRuntimeContext =
        serde_json::from_value(preparation.descriptor).unwrap();
    assert_eq!(context.session_id, session_id.to_string());
    drop(state);
}

#[test]
fn admission_deduplicates_facts_and_caps_each_session() {
    let mut admission = Admission::default();
    let failure = |session: &str, tool: &str| {
        fact(
            HostFailureKind::UnknownTool,
            Some(session.to_owned()),
            Some(tool),
            None,
            "not_offered",
        )
    };
    assert!(admission.admit(&failure("session", "a")));
    assert!(
        !admission.admit(&failure("session", "a")),
        "identical fact repeats"
    );
    let admitted = (0..100)
        .filter(|index| admission.admit(&failure("session", &format!("tool-{index}"))))
        .count();
    assert_eq!(admitted + 1, MAX_FACTS_PER_SESSION as usize);
    assert!(
        admission.admit(&failure("other", "a")),
        "the cap is per session"
    );
    let unavailable = |session: &str| {
        fact(
            HostFailureKind::PluginUnavailable,
            Some(session.into()),
            None,
            Some("plugin"),
            "unavailable",
        )
    };
    assert!(admission.admit(&unavailable("third")));
    assert!(
        !admission.admit(&unavailable("fourth")),
        "plugin availability is daemon-wide"
    );
}

#[test]
fn admission_memory_stays_bounded() {
    let mut admission = Admission::default();
    for index in 0..(MAX_REMEMBERED_FACTS * 2) {
        assert!(admission.admit(&fact(
            HostFailureKind::PluginUnavailable,
            None,
            None,
            Some(&format!("plugin-{index}")),
            "unavailable",
        )));
    }
    assert_eq!(admission.remembered.len(), MAX_REMEMBERED_FACTS);
    for index in 0..(MAX_TRACKED_SESSIONS * 2) {
        admission.admit(&fact(
            HostFailureKind::UnknownTool,
            Some(format!("session-{index}")),
            Some("tool"),
            None,
            "not_offered",
        ));
    }
    assert!(admission.per_session.len() <= MAX_TRACKED_SESSIONS);
}

#[tokio::test]
async fn reporting_without_observers_does_nothing() {
    let state = fixture_state(SessionManager::default(), false, true);
    state.host_failures.report(
        &state.plugins,
        &fact(
            HostFailureKind::UnknownTool,
            Some("session".into()),
            Some("tool"),
            None,
            "not_offered",
        ),
    );
    assert!(state.host_failures.sender.get().is_none());
    assert!(
        state
            .host_failures
            .admission
            .lock()
            .unwrap()
            .remembered
            .is_empty()
    );
}

#[tokio::test]
async fn quoted_permission_stream_output_does_not_file_or_request_repair() {
    use bcode_harness_models::HarnessObservationKind;

    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    let quoted: Vec<_> = (1..=3)
        .map(|idx| {
            harness_obs(
                &session_str,
                &format!("quoted-{idx}"),
                HarnessObservationKind::ToolResult {
                    native_tool_id: format!("quoted_{idx}"),
                    output: "Tool permission request failed: AbortError: Stream closed".into(),
                    is_error: true,
                    truncated: false,
                },
            )
        })
        .collect();
    assert!(!state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.claude-code",
        &quoted,
        &[],
        &[],
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        OBSERVED
            .lock()
            .unwrap()
            .iter()
            .all(|failure| failure.session_id.as_deref() != Some(session_str.as_str())),
        "quoted ToolResult output must not file HarnessConnectionFailed"
    );
    assert!(
        state
            .harness_failures
            .permission_stream_issue(session)
            .is_none()
    );
    assert!(
        !state
            .harness_failures
            .needs_permission_stream_repair(session, 1)
    );
    drop(state);
}

#[tokio::test]
async fn closed_permission_stream_in_harness_observations_files_once_and_corroborates_repair() {
    use bcode_harness_models::{HarnessFailureSignal, HarnessObservationKind};

    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    // 1. One structured adapter signal + diagnostic files once and surfaces the session issue,
    //    but waits for corroboration before authorizing transport release.
    let first_closure = vec![
        harness_obs(
            &session_str,
            "obs-sig-1",
            HarnessFailureSignal::PermissionStreamClosed {
                native_tool_id: "toolu_1".into(),
            }
            .observation(),
        ),
        harness_obs(
            &session_str,
            "obs-diag-1",
            HarnessObservationKind::Diagnostic {
                code: "permission_stream_closed".into(),
                message: "the permission stream closed".into(),
            },
        ),
    ];
    observe_harness_page(&state, session, &first_closure);
    assert!(
        state
            .harness_failures
            .permission_stream_issue(session)
            .is_some()
    );
    assert!(
        !state
            .harness_failures
            .needs_permission_stream_repair(session, 1),
        "single uncorroborated signal must not release the transport"
    );

    // 2. A second distinct closed-stream tool failure corroborates closure (still filing only one
    //    feedback item total) and marks the stream ready for idle repair.
    let second_closure = vec![harness_obs(
        &session_str,
        "obs-sig-2",
        HarnessFailureSignal::PermissionStreamClosed {
            native_tool_id: "toolu_2".into(),
        }
        .observation(),
    )];
    observe_harness_page(&state, session, &second_closure);

    let delivered = observed_matching(1, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let all_for_session: Vec<_> = OBSERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|failure| failure.session_id.as_deref() == Some(session_str.as_str()))
        .cloned()
        .collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(all_for_session.len(), 1);
    assert_eq!(
        all_for_session[0].kind,
        HostFailureKind::HarnessConnectionFailed
    );
    assert_eq!(
        all_for_session[0].plugin_id.as_deref(),
        Some("bcode.claude-code")
    );
    assert_eq!(
        all_for_session[0].failure_class.as_deref(),
        Some("permission_stream_closed")
    );
    assert!(
        state
            .harness_failures
            .needs_permission_stream_repair(session, 1)
    );
    assert!(
        state
            .harness_failures
            .clear_broken_permission_stream(session, 1)
    );
    assert!(
        state
            .harness_failures
            .permission_stream_issue(session)
            .is_none()
    );
    drop(state);
}

fn codex_shell_observations(
    session_str: &str,
    prefix: &str,
    command: &str,
    output: &str,
    declined: bool,
) -> Vec<bcode_harness_models::HarnessObservation> {
    use bcode_harness_models::{HarnessFailureSignal, HarnessObservationKind};

    let mut out = Vec::new();
    for idx in 1..=3 {
        let call_id = format!("{prefix}-{idx}");
        out.push(harness_obs(
            session_str,
            &format!("t-{call_id}"),
            HarnessObservationKind::Tool {
                native_tool_id: call_id.clone(),
                name: "shell".into(),
                status: "running".into(),
                input_json: Some(format!(r#"{{"command":"{command}"}}"#)),
            },
        ));
        out.push(harness_obs(
            session_str,
            &format!("r-{call_id}"),
            HarnessObservationKind::ToolResult {
                native_tool_id: call_id.clone(),
                output: output.into(),
                is_error: true,
                truncated: false,
            },
        ));
        if declined {
            out.push(harness_obs(
                session_str,
                &format!("s-{call_id}"),
                HarnessFailureSignal::ToolPermissionRefused {
                    native_tool_id: call_id,
                }
                .observation(),
            ));
        }
    }
    out
}

#[tokio::test]
async fn codex_declined_commands_file_once_while_ordinary_declined_output_files_nothing() {
    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    // 1. Ordinary failed commands printing "Declined" or application errors like
    //    "Error: Approval denied by invoice service" (without structured refusal signals)
    //    must file nothing.
    for (prefix, command, output) in [
        ("ord-dec", "echo Declined && exit 1", "Declined"),
        (
            "ord-inv",
            "curl https://billing.example/approve",
            "Error: Approval denied by invoice service",
        ),
    ] {
        let ordinary = codex_shell_observations(&session_str, prefix, command, output, false);
        state.harness_failures.observe_page(
            &state.plugins,
            &state.host_failures,
            session,
            1,
            "bcode.codex-harness",
            &ordinary,
            &[],
            &[],
        );
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        OBSERVED
            .lock()
            .unwrap()
            .iter()
            .all(|failure| failure.session_id.as_deref() != Some(session_str.as_str())),
        "ordinary failed commands printing Declined or application approval errors must file nothing"
    );

    // 2. Three Codex declined commands carrying structured ToolPermissionRefused file one item.
    let declined = codex_shell_observations(
        &session_str,
        "dec",
        "git push origin main",
        "Declined",
        true,
    );
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.codex-harness",
        &declined,
        &[],
        &[],
    );
    drop(state);

    let delivered = observed_matching(1, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let all_for_session: Vec<_> = OBSERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|failure| failure.session_id.as_deref() == Some(session_str.as_str()))
        .cloned()
        .collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(all_for_session.len(), 1);
    assert_eq!(
        all_for_session[0].kind,
        HostFailureKind::RepeatedPermissionRefusal
    );
    assert_eq!(all_for_session[0].tool_name.as_deref(), Some("shell"));
    assert_eq!(
        all_for_session[0].failure_class.as_deref(),
        Some("git_push")
    );
}

fn opencode_bash_observations(
    session_str: &str,
    prefix: &str,
    command: &str,
    output: Option<&str>,
    refused: bool,
) -> Vec<bcode_harness_models::HarnessObservation> {
    use bcode_harness_models::{HarnessFailureSignal, HarnessObservationKind};

    let mut out = Vec::new();
    for idx in 1..=3 {
        let call_id = format!("{prefix}-{idx}");
        out.push(harness_obs(
            session_str,
            &format!("t-{call_id}"),
            HarnessObservationKind::Tool {
                native_tool_id: call_id.clone(),
                name: "bash".into(),
                status: "running".into(),
                input_json: Some(format!(r#"{{"command":"{command}"}}"#)),
            },
        ));
        if let Some(output) = output {
            out.push(harness_obs(
                session_str,
                &format!("r-{call_id}"),
                HarnessObservationKind::ToolResult {
                    native_tool_id: call_id.clone(),
                    output: output.into(),
                    is_error: true,
                    truncated: false,
                },
            ));
        }
        if refused {
            out.push(harness_obs(
                session_str,
                &format!("s-{call_id}"),
                HarnessFailureSignal::ToolPermissionRefused {
                    native_tool_id: call_id,
                }
                .observation(),
            ));
        }
    }
    out
}

fn observe_opencode_host_policy_denials(state: &crate::ServerState, session: SessionId) {
    use bcode_harness_models::{
        HarnessApprovalInput, HarnessInteraction, HarnessInteractionKind, HarnessObservationKind,
    };
    use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};

    let session_str = session.to_string();
    let mut approval_obs = Vec::new();
    let mut approval_inputs = Vec::new();
    let mut host_decisions = Vec::new();
    for idx in 1..=3 {
        let request_id = format!("opencode-req-{idx}");
        approval_obs.push(harness_obs(
            &session_str,
            &format!("i-{request_id}"),
            HarnessObservationKind::Interaction {
                interaction: HarnessInteraction {
                    request_id: request_id.clone(),
                    session_id: session_str.clone(),
                    generation: 1,
                    kind: HarnessInteractionKind::Approval,
                    prompt: "Approve bash".into(),
                    scope: "bash".into(),
                    choices: Vec::new(),
                    tool_name: Some("bash".into()),
                    input_preview: Some(r#"{"command":"git push origin main"}"#.into()),
                },
            },
        ));
        approval_inputs.push(HarnessApprovalInput {
            request_id: request_id.clone(),
            input_json: r#"{"command":"git push origin main"}"#.into(),
        });
        host_decisions.push(HostApprovalDecision {
            request_id,
            approved: false,
            reason: Some("denied by agent policy".into()),
            decided_by: HostApprovalAuthority::AgentPolicy,
        });
    }
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &approval_obs,
        &approval_inputs,
        &host_decisions,
    );
}

#[tokio::test]
async fn opencode_executed_permission_like_errors_file_nothing_while_refusals_file_once() {
    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    // 1. Three executed OpenCode tool failures with permission-like application errors file nothing.
    let executed_failures = opencode_bash_observations(
        &session_str,
        "oc-exec",
        "curl https://billing.example/charge",
        Some("Error: Permission to use the billing API was denied by the upstream service"),
        false,
    );
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &executed_failures,
        &[],
        &[],
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        OBSERVED
            .lock()
            .unwrap()
            .iter()
            .all(|failure| failure.session_id.as_deref() != Some(session_str.as_str())),
        "executed OpenCode failures must file nothing without adapter refusal or host policy denial"
    );

    // 2. Three genuine OpenCode refusals via structured adapter signal file exactly one item.
    let adapter_refusals = opencode_bash_observations(
        &session_str,
        "oc-ref",
        "curl https://billing.example/charge",
        None,
        true,
    );
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &adapter_refusals,
        &[],
        &[],
    );

    // 3. Three genuine OpenCode refusals via direct host AgentPolicy decisions file one item.
    observe_opencode_host_policy_denials(&state, session);
    drop(state);

    let delivered = observed_matching(2, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    let classes: std::collections::BTreeSet<_> = delivered
        .iter()
        .filter_map(|failure| failure.failure_class.as_deref())
        .collect();
    assert_eq!(
        classes,
        std::collections::BTreeSet::from(["curl", "git_push"])
    );
}

fn opencode_edit_refusal_pair(
    session_str: &str,
    call_id: &str,
) -> [bcode_harness_models::HarnessObservation; 2] {
    use bcode_harness_models::{HarnessFailureSignal, HarnessObservationKind};

    [
        harness_obs(
            session_str,
            &format!("t-{call_id}"),
            HarnessObservationKind::Tool {
                native_tool_id: call_id.into(),
                name: "edit".into(),
                status: "running".into(),
                input_json: Some(r#"{"path":"a.txt"}"#.into()),
            },
        ),
        harness_obs(
            session_str,
            &format!("s-{call_id}"),
            HarnessFailureSignal::ToolPermissionRefused {
                native_tool_id: call_id.into(),
            }
            .observation(),
        ),
    ]
}

#[tokio::test]
async fn mixed_host_policy_and_adapter_refusals_count_distinct_invocations_and_dedup_duplicates() {
    use bcode_harness_models::{
        HarnessFailureSignal, HarnessInteraction, HarnessInteractionKind, HarnessObservationKind,
    };
    use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};

    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    // 1. One OpenCode host AgentPolicy denial of `edit a.txt` (call_1), with no paired signal.
    let mut approval_obs = harness_obs(
        &session_str,
        "obs-oc-approval-1",
        HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: "opencode-per_1".into(),
                session_id: session_str.clone(),
                generation: 1,
                kind: HarnessInteractionKind::Approval,
                prompt: "Approve native tool: edit a.txt".into(),
                scope: "edit".into(),
                choices: Vec::new(),
                tool_name: Some("edit".into()),
                input_preview: Some(r#"{"path":"a.txt"}"#.into()),
            },
        },
    );
    approval_obs.native_correlations.push("call_1".into());
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &[approval_obs],
        &[],
        &[HostApprovalDecision {
            request_id: "opencode-per_1".into(),
            approved: false,
            reason: Some("denied by policy".into()),
            decided_by: HostApprovalAuthority::AgentPolicy,
        }],
    );

    // 2. Duplicate adapter refusal for call_1 plus one distinct Plan refusal (call_2): total 2.
    let [t2, s2] = opencode_edit_refusal_pair(&session_str, "call_2");
    let dup_and_second = [
        harness_obs(
            &session_str,
            "s-call_1-dup",
            HarnessFailureSignal::ToolPermissionRefused {
                native_tool_id: "call_1".into(),
            }
            .observation(),
        ),
        t2,
        s2,
    ];
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &dup_and_second,
        &[],
        &[],
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        OBSERVED
            .lock()
            .unwrap()
            .iter()
            .all(|failure| failure.session_id.as_deref() != Some(session_str.as_str())),
        "duplicate call_1 echo plus one distinct refusal must stay below threshold 3"
    );

    // 3. Third independent refusal (call_3) reaches threshold 3 and files one fact.
    let third = opencode_edit_refusal_pair(&session_str, "call_3");
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.opencode-harness",
        &third,
        &[],
        &[],
    );
    drop(state);

    let delivered = observed_matching(1, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].tool_name.as_deref(), Some("edit"));
}

#[tokio::test]
async fn positional_secrets_never_appear_in_observer_payload() {
    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    let echo_refusals = bash_refusal_observations(
        &session_str,
        &[
            ("sec-e1", "echo ExamplePrivateValue"),
            ("sec-e2", "echo ExamplePrivateValue"),
            ("sec-e3", "echo ExamplePrivateValue"),
        ],
    );
    observe_harness_page(&state, session, &echo_refusals);

    let custom_refusals = bash_refusal_observations(
        &session_str,
        &[
            ("sec-c1", "./ExamplePrivateTool ExamplePrivateValue"),
            ("sec-c2", "./ExamplePrivateTool ExamplePrivateValue"),
            ("sec-c3", "./ExamplePrivateTool ExamplePrivateValue"),
        ],
    );
    observe_harness_page(&state, session, &custom_refusals);
    drop(state);

    let delivered = observed_matching(2, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    let classes: std::collections::BTreeSet<_> = delivered
        .iter()
        .filter_map(|failure| failure.failure_class.as_deref())
        .collect();
    assert_eq!(
        classes,
        std::collections::BTreeSet::from(["command", "echo"])
    );
    for failure in &delivered {
        let payload = serde_json::to_string(failure).unwrap();
        assert!(!payload.contains("ExamplePrivateValue"), "{payload}");
        assert!(!payload.contains("ExamplePrivateTool"), "{payload}");
    }
}

fn harness_obs(
    session_str: &str,
    id: &str,
    kind: bcode_harness_models::HarnessObservationKind,
) -> bcode_harness_models::HarnessObservation {
    bcode_harness_models::HarnessObservation {
        observation_id: id.into(),
        session_id: session_str.into(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: bcode_harness_models::HarnessCompleteness::Complete,
        kind,
    }
}

fn ordinary_failure_observations(
    session_str: &str,
) -> Vec<bcode_harness_models::HarnessObservation> {
    use bcode_harness_models::HarnessObservationKind;

    let mut out = Vec::new();
    for idx in 0..5 {
        for (tag, tool, input, output) in [
            (
                "test",
                "Bash",
                r#"{"command":"cargo test"}"#,
                "test result: FAILED. 10 passed; 1 failed; 0 ignored",
            ),
            (
                "read",
                "Read",
                r#"{"file_path":"/workspace/does-not-exist.rs"}"#,
                "File does not exist: /workspace/does-not-exist.rs",
            ),
            (
                "cat",
                "Bash",
                r#"{"command":"cat /etc/shadow"}"#,
                "cat: /etc/shadow: Permission denied",
            ),
            (
                "invoice",
                "Bash",
                r#"{"command":"curl https://billing.example/approve"}"#,
                "Error: Approval denied by invoice service",
            ),
        ] {
            let call_id = format!("{tag}-{idx}");
            out.push(harness_obs(
                session_str,
                &format!("t-{call_id}"),
                HarnessObservationKind::Tool {
                    native_tool_id: call_id.clone(),
                    name: tool.into(),
                    status: "running".into(),
                    input_json: Some(input.into()),
                },
            ));
            out.push(harness_obs(
                session_str,
                &format!("r-{call_id}"),
                HarnessObservationKind::ToolResult {
                    native_tool_id: call_id,
                    output: output.into(),
                    is_error: true,
                    truncated: false,
                },
            ));
        }
    }
    out
}

fn bash_refusal_observations(
    session_str: &str,
    entries: &[(&str, &str)],
) -> Vec<bcode_harness_models::HarnessObservation> {
    use bcode_harness_models::{HarnessFailureSignal, HarnessObservationKind};

    let mut out = Vec::new();
    for (call_id, command) in entries {
        out.push(harness_obs(
            session_str,
            &format!("t-{call_id}"),
            HarnessObservationKind::Tool {
                native_tool_id: (*call_id).into(),
                name: "Bash".into(),
                status: "running".into(),
                input_json: Some(format!(r#"{{"command":"{command}"}}"#)),
            },
        ));
        out.push(harness_obs(
            session_str,
            &format!("r-{call_id}"),
            HarnessObservationKind::ToolResult {
                native_tool_id: (*call_id).into(),
                output: format!("Permission to use Bash with command `{command}` has been denied."),
                is_error: true,
                truncated: false,
            },
        ));
        out.push(harness_obs(
            session_str,
            &format!("s-{call_id}"),
            HarnessFailureSignal::ToolPermissionRefused {
                native_tool_id: (*call_id).into(),
            }
            .observation(),
        ));
    }
    out
}

fn observe_repeated_curl_hook_denials(state: &crate::ServerState, session: SessionId) {
    use bcode_harness_models::{HarnessNativeCall, HarnessNativeVerdict, HarnessNativeVerdictKind};

    let hook_calls: Vec<_> = (1..=3)
        .map(|idx| HarnessNativeCall {
            call_id: format!("hook-{idx}"),
            tool_name: "Bash".into(),
            input_json: format!(
                r#"{{"command":"curl -H 'Authorization: Bearer SECRET_{idx}' https://private.example"}}"#
            ),
        })
        .collect();
    let hook_verdicts: Vec<_> = (1..=3)
        .map(|idx| HarnessNativeVerdict {
            call_id: format!("hook-{idx}"),
            decision: HarnessNativeVerdictKind::Deny,
            reason: Some("curl is not allowed".into()),
        })
        .collect();
    state.harness_failures.observe_native_verdicts(
        &state.plugins,
        &state.host_failures,
        session,
        "bcode.claude-code",
        &hook_calls,
        &hook_verdicts,
    );
}

fn observe_harness_page(
    state: &crate::ServerState,
    session: SessionId,
    observations: &[bcode_harness_models::HarnessObservation],
) {
    state.harness_failures.observe_page(
        &state.plugins,
        &state.host_failures,
        session,
        1,
        "bcode.claude-code",
        observations,
        &[],
        &[],
    );
}

#[tokio::test]
async fn repeated_command_refusals_file_once_while_ordinary_failures_file_nothing() {
    let state = fixture_state(SessionManager::default(), true, false);
    let session = SessionId::new();
    let session_str = session.to_string();

    // Ordinary failures and < 3 refusals must file nothing.
    observe_harness_page(
        &state,
        session,
        &ordinary_failure_observations(&session_str),
    );
    observe_harness_page(
        &state,
        session,
        &bash_refusal_observations(
            &session_str,
            &[
                ("gp-1", "git push origin main"),
                ("gp-2", "git push --force origin feat"),
            ],
        ),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        OBSERVED
            .lock()
            .unwrap()
            .iter()
            .all(|failure| failure.session_id.as_deref() != Some(session_str.as_str())),
        "ordinary failures and fewer than 3 refusals must file nothing"
    );

    // 3rd and 4th refusals of the same normalized command (`git_push`) file exactly one fact.
    observe_harness_page(
        &state,
        session,
        &bash_refusal_observations(
            &session_str,
            &[
                ("gp-3", "git push upstream dev"),
                ("gp-4", "git push origin release"),
            ],
        ),
    );

    let delivered = observed_matching(1, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let all_for_session: Vec<_> = OBSERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|failure| failure.session_id.as_deref() == Some(session_str.as_str()))
        .cloned()
        .collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(all_for_session.len(), 1);
    assert_eq!(
        all_for_session[0].kind,
        HostFailureKind::RepeatedPermissionRefusal
    );
    assert_eq!(all_for_session[0].tool_name.as_deref(), Some("bash"));
    assert_eq!(
        all_for_session[0].failure_class.as_deref(),
        Some("git_push")
    );
    assert!(
        !all_for_session[0]
            .summary
            .as_deref()
            .unwrap_or("")
            .contains("origin"),
        "raw command arguments must never leak into summary"
    );

    // Host PreToolUse hook denials also trigger once at 3 refusals without leaking secrets.
    observe_repeated_curl_hook_denials(&state, session);
    drop(state);

    let delivered = observed_matching(2, |failure| {
        failure.session_id.as_deref() == Some(session_str.as_str())
    })
    .await;
    let curl = delivered
        .iter()
        .find(|failure| failure.failure_class.as_deref() == Some("curl"))
        .expect("repeated hook denial for curl reported");
    assert_eq!(curl.kind, HostFailureKind::RepeatedPermissionRefusal);
    assert!(!format!("{curl:?}").contains("SECRET"));
    assert!(!format!("{curl:?}").contains("private.example"));
}
