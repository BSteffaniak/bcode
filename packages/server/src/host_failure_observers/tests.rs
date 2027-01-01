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
                if invocation.name == "fixture.strict" {
                    return std::future::ready(Err(author::Error::service(
                        "invalid_arguments",
                        "path must be an absolute path",
                    )));
                }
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
async fn model_tool_batch_reports_each_rejection_and_deduplicates_other_failures() {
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
            call(
                "strict",
                "fixture.strict",
                serde_json::json!({"secret-key": "private-value"}),
            ),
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
    assert_eq!(
        rejected.summary.as_deref(),
        Some("path is required; fields: {?:string}")
    );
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

    // Only the four additional rejections should reach the observer.
    run_batch(
        &state,
        session_id,
        vec![
            call("missing-again", "fixture.missing", serde_json::json!({})),
            call("strict-2", "fixture.strict", serde_json::json!({})),
            call("strict-3", "fixture.strict", serde_json::json!({})),
            call("strict-4", "fixture.strict", serde_json::json!({})),
            call("strict-5", "fixture.strict", serde_json::json!({})),
        ],
        &bypass(),
    )
    .await;
    let repeated = observed_matching(7, for_session).await;
    assert_eq!(repeated.len(), 7);
    assert_eq!(
        repeated
            .iter()
            .filter(|fact| fact.kind == HostFailureKind::ArgumentsRejected)
            .count(),
        5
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
async fn invocation_rejection_reports_a_rule_without_the_path_value() {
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
        vec![call(
            "relative",
            "fixture.strict",
            serde_json::json!({"path":"secret-file"}),
        )],
        &bypass(),
    )
    .await;
    let session = session_id.to_string();
    let observed = observed_matching(1, |fact| fact.session_id.as_deref() == Some(&session)).await;
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].kind, HostFailureKind::ArgumentsRejected);
    let summary = observed[0].summary.as_deref().unwrap();
    assert!(summary.starts_with("path must be an absolute path"));
    assert!(summary.contains("path:string"));
    assert!(!summary.contains("secret-file"));
}

#[test]
fn rejection_repeats_still_exhaust_the_session_budget() {
    let mut admission = Admission::default();
    let rejection = fact(
        HostFailureKind::ArgumentsRejected,
        Some("session".into()),
        Some("fixture.strict"),
        None,
        "invalid_request",
    );
    for _ in 0..MAX_FACTS_PER_SESSION {
        assert!(admission.admit(&rejection));
    }
    assert!(!admission.admit(&rejection));
}

#[test]
fn rejection_evidence_omits_values_unknown_keys_and_untrusted_error_text() {
    let schema = serde_json::json!({"properties": {
        "path": {"type":"string"}, "token": {"type":"string"}, "options": {"type":"object"}
    }});
    let arguments = serde_json::json!({"path":false,"token":"private-token","options":{"private-key":"private-text"}});
    let violation = super::schema_violation(&schema, &arguments);
    let summary = super::rejection_summary(
        &schema,
        &arguments,
        Some("invalid path false for private-token"),
        violation.as_deref(),
    );
    assert!(summary.starts_with("path must be string"), "{summary}");
    for field in ["path:boolean", "token:string", "options:{?:string}"] {
        assert!(summary.contains(field), "{summary}");
    }
    assert!(!summary.contains("private"));
    assert!(!summary.contains("false"));
    let withheld = super::rejection_summary(&schema, &arguments, Some("private-token"), None);
    assert!(!withheld.contains("private"));
}

#[test]
fn schema_valid_rejection_reports_owner_rule_and_nested_types() {
    let schema = serde_json::json!({"properties":{"changes":{"items":{"anyOf":[{"properties":{
        "state":{"enum":["blocked","delivered"]}, "id":{}, "reason":{}
    }}]}}}});
    let arguments = serde_json::json!({"changes":[{"state":"blocked","id":"private-id"}]});
    let summary = super::rejection_summary(
        &schema,
        &arguments,
        Some("changes[0]: state blocked requires a reason"),
        None,
    );
    assert!(summary.contains("state blocked requires a reason"));
    assert!(summary.contains("changes:array["));
    assert!(summary.contains("id:string"));
    assert!(summary.contains("state:string"));
    assert!(!summary.contains("private-id"));
}

#[test]
fn rejection_shape_bounds_large_inputs_and_masks_map_keys() {
    let schema = serde_json::json!({"type":"object", "additionalProperties": false});
    let arguments = serde_json::Value::Object(
        (0..100)
            .map(|i| {
                (
                    format!("private-{i}"),
                    serde_json::json!([{"secret":"private"}]),
                )
            })
            .collect(),
    );
    let violation = super::schema_violation(&schema, &arguments);
    let summary = super::rejection_summary(&schema, &arguments, None, violation.as_deref());
    assert!(summary.contains("additionalProperties"));
    assert!(summary.contains("..."));
    assert!(summary.len() <= host_failure::MAX_SUMMARY_BYTES);
    assert!(!summary.contains("private"));
    assert!(!summary.contains("secret"));
}
