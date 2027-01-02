//! Host boundary behavior; no providers, native programs or SQL fixtures.
mod cross_harness;
mod native_observation;
mod native_requests;
mod progress;
use super::*;
use crate::harness::test_tool_queue::tool_queue_provider;
use bcode_harness_models::*;
use bcode_plugin_sdk::harness_provider;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

const MANIFEST: &str = r#"
id = "test.managed-tools"
name = "Managed tools fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Managed fixture"
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-managed-tool-fixture"
"#;
#[derive(Default)]
struct NeverNative;
impl Plugin for NeverNative {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>();
    }
}
harness_provider!(NeverNative, serve);

impl NeverNative {
    #[expect(
        clippy::unused_self,
        reason = "the provider macro calls it as a method"
    )]
    fn serve(
        &self,
        _cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> impl Future<Output = author::Result<HarnessServiceResponse>> + Send + use<> {
        assert_eq!(request.kind.operation(), operation);
        let served = native_requests::serve(&request);
        assert!(
            served.is_some() || matches!(request.kind, HarnessRequestKind::Respond { .. }),
            "only explicit offline approval delivery may invoke this fixture"
        );
        std::future::ready(Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation,
            kind: served.unwrap_or(HarnessServiceResponseKind::Acknowledged {
                mutation_id: request.request_id,
            }),
        }))
    }
}

/// [`NeverNative`] that also declares the host tool queue, which nothing may call.
#[derive(Default)]
struct NeverNativeWithQueue(NeverNative);
impl Plugin for NeverNativeWithQueue {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>()
            .provide::<dyn tool_queue_contract::v1::HarnessToolQueue>();
    }
}
harness_provider!(NeverNativeWithQueue, serve);
tool_queue_provider!(NeverNativeWithQueue, serve_queue);

impl NeverNativeWithQueue {
    fn serve(
        &self,
        cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> impl Future<Output = author::Result<HarnessServiceResponse>> + Send + use<> {
        self.0.serve(cx, operation, request)
    }

    #[expect(
        clippy::unused_self,
        reason = "the provider macro calls it as a method"
    )]
    fn serve_queue(
        &self,
        _cx: &Call,
        _operation: &str,
        _request: ManagedToolQueueRequest,
    ) -> impl Future<Output = author::Result<ManagedToolQueueResponse>> + Send + use<> {
        std::future::poll_fn(|_| panic!("nothing may call this fixture's tool queue"))
    }
}

const STRICT_MANIFEST: &str = "id='test.strict-tools'\nname='Strict tools'\nversion='0.0.1'\n[[services]]\ninterface_id='tool/v2'\nname='Tools'\n[concurrency]\ntype='concurrent'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// One read-only tool, `fixture.strict`, that refuses a call without `path` while preparing it.
#[derive(Default)]
struct StrictTools;
impl Plugin for StrictTools {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>();
    }
}

fn strict_definitions() -> Vec<bcode_tool::ToolDefinition> {
    vec![bcode_tool::ToolDefinition {
        name: "fixture.strict".into(),
        description: "fixture".into(),
        input_schema: serde_json::json!({"type": "object"}),
    }]
}

impl bcode_tool::contract::v2::Tool for StrictTools {
    fn list_tools(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolList>> + Send {
        std::future::ready(Ok(bcode_tool::ToolList {
            tools: strict_definitions(),
            discovery: std::collections::BTreeMap::new(),
            cache_policy: None,
        }))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        preparation: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            bcode_plugin_sdk::prepare_tool(&preparation, strict_definitions(), |request, _| {
                if request.invocation.arguments.get("path").is_none() {
                    return Err("path is required".into());
                }
                Ok(bcode_plugin_sdk::ToolPolicyPreparation::read_only())
            })
            .map_err(author::Error::from),
        )
    }

    fn invoke_tool(
        &self,
        _cx: &Call,
        _request: bcode_tool::ToolInvocationRequest,
        _events: TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolInvocationResponse>> + Send {
        std::future::ready(Ok(bcode_tool::ToolInvocationResponse {
            output: "not invoked".into(),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        }))
    }
}

type Fixture = (
    tempfile::TempDir,
    Arc<ServerState>,
    ManagedCaller,
    ManagedSessionCall,
);
fn fixture() -> std::pin::Pin<Box<dyn Future<Output = Fixture> + Send>> {
    configured_fixture(false)
}
fn configured_fixture(with_open: bool) -> std::pin::Pin<Box<dyn Future<Output = Fixture> + Send>> {
    fixture_session(with_open, false)
}
async fn create_child(
    sessions: &bcode_session::SessionManager,
    parent_id: SessionId,
    directory: &std::path::Path,
) -> bcode_session_models::SessionSummary {
    let request = bcode_session_models::SessionChildCreateRequest {
        child_id: SessionId::new(),
        parent_id,
        name: None,
        working_directory: directory.into(),
    };
    Box::pin(sessions.create_child_session(request))
        .await
        .unwrap()
}
/// The session is a child of another one with `child`.
fn fixture_session(
    with_open: bool,
    child: bool,
) -> std::pin::Pin<Box<dyn Future<Output = Fixture> + Send>> {
    Box::pin(async move {
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some(bcode_ipc::BUILD_FINGERPRINT.into()),
                daemon_instance_id: Some("managed-daemon".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let session = sessions
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let session = if child {
            create_child(&sessions, session.id, root.path()).await
        } else {
            session
        };
        let durable = ExternalHarnessOwner {
            session_id: session.id,
            generation: 1,
            artifact_id: bcode_ipc::BUILD_FINGERPRINT.into(),
            daemon_id: "managed-daemon".into(),
        };
        let instance = HarnessInstance {
            instance_id: "fixture".into(),
            plugin_id: "test.managed-tools".into(),
            executable: "/not-run".into(),
            config_namespace: "/fixture".into(),
            auth: HarnessAuthBinding {
                provider_id: "fixture".into(),
                profile: "native".into(),
                credential_namespace: "fixture".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        let capability = HarnessCapability {
            support: HarnessSupportLevel::Supported,
            constraints: vec![],
        };
        let capabilities = HarnessCapabilities {
            model_switch: bcode_harness_models::HarnessCapability::unsupported(),
            permission_mode: bcode_harness_models::HarnessCapability::unsupported(),
            resume: capability.clone(),
            steering: capability.clone(),
            approval: capability.clone(),
            questions: capability.clone(),
            assistance: capability.clone(),
            interrupt: capability.clone(),
            authoritative_settlement: capability.clone(),
            background_continuation: capability.clone(),
            authentication: capability,
        };
        if with_open {
            let directory = sessions
                .session_working_directory(session.id)
                .await
                .unwrap();
            let opening = native_observation::opening_request(session.id, &instance, &directory);
            Box::pin(sessions.prepare_external_harness_open(
                &durable,
                &opening,
                capabilities,
                session.parent_id,
            ))
            .await
            .unwrap();
        } else {
            sessions
                .configure_external_harness(&durable, instance.clone(), capabilities)
                .await
                .unwrap();
        }
        let state = fixture_server(sessions, durable);
        let client = ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(ClientRuntimeContext {
                    working_directory: Some(root.path().into()),
                    ..Default::default()
                }),
            )
            .await;
        let call = ManagedSessionCall {
            session_id: Some(session.id.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "host-bootstrap".into(),
                instance,
                kind: HarnessRequestKind::Inspect,
            },
        };
        (root, state, ManagedCaller::Client(client), call)
    })
}

fn fixture_server(
    sessions: bcode_session::SessionManager,
    durable: ExternalHarnessOwner,
) -> Arc<ServerState> {
    let bundle = bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
        fixture_definition!(
            NeverNative,
            MANIFEST,
            [(
                bcode_harness_models::contract::SERVICE_DESCRIPTOR,
                bcode_harness_models::bpdl::SERVICE_PACKAGES
            )]
        )
    });
    let mut state = Arc::new(crate::tests::test_server_state_with_plugins(
        sessions,
        crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                bundle,
                bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                    bcode_filesystem_plugin::plugin_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(STRICT_MANIFEST, || {
                    fixture_definition!(
                        StrictTools,
                        STRICT_MANIFEST,
                        [(
                            bcode_tool::contract::SERVICE_DESCRIPTOR,
                            bcode_tool::bpdl::SERVICE_PACKAGES
                        )]
                    )
                }),
            ],
        )
        .unwrap(),
    ));
    {
        let host = Arc::get_mut(&mut state).unwrap();
        host.daemon_status.instance_id = durable.daemon_id;
        host.daemon_status.build_fingerprint = durable.artifact_id;
        host.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
        host.daemon_status.state_location_id = Some(bcode_ipc::state_location_id());
        crate::tests::publish_test_execution_lifetime(host);
    }
    crate::harness::install_canonical_backend(&state).unwrap();
    state
}

async fn bridge(
    state: Arc<ServerState>,
    caller: ManagedCaller,
    call: ManagedSessionCall,
) -> ManagedToolBridge {
    ManagedToolBridge::issue(
        state,
        caller,
        call,
        TurnExecutionOptions {
            tools: bcode_session_models::TurnToolPolicy::ReadOnly,
            ..Default::default()
        },
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap()
    .1
}

fn pinned(grant: &Grant) -> Arc<RetainedPreparation> {
    let call = bcode_model::ToolCall {
        id: "ordinary-call".into(),
        name: "fixture.write".into(),
        arguments: serde_json::json!({"path":"a"}),
    };
    let tool = RegisteredTool::plugin(
        bcode_tool::ToolDefinition {
            name: call.name.clone(),
            description: "fixture".into(),
            input_schema: serde_json::json!({"type":"object"}),
        },
        "test.managed-tools",
    );
    let metadata = bcode_agent_profile::ToolPolicyAuthorizationMetadata {
        requires_permission: true,
        aliases: vec![],
        compatibility_aliases: vec![],
        capabilities: vec![],
        permission_category: None,
        operation: bcode_agent_profile::ToolPolicyOperation::Mutating,
        summary: None,
    };
    let preparation = ToolPreparationResponse {
        authorization: vec![bcode_tool::ToolAuthorizationFact {
            namespace: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_NAMESPACE.into(),
            schema_version: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION,
            action: bcode_agent_profile::TOOL_POLICY_AUTHORIZATION_ACTION_INVOKE.into(),
            resource: Some(call.name.clone()),
            metadata: serde_json::to_value(
                bcode_agent_profile::contract::ToolPolicyAuthorizationMetadata::from(metadata),
            )
            .unwrap(),
        }],
        descriptor: serde_json::json!({"pinned":true}),
    };
    Arc::new(RetainedPreparation {
        identity: ManagedToolIdentity {
            owner: grant.durable_owner.clone(),
            grant_id: grant.id.clone(),
            invocation_id: call.id.clone(),
            producer_plugin_id: "test.managed-tools".into(),
            tool_name: call.name.clone(),
            arguments_sha256: hash_value(&call.arguments).unwrap(),
            preparation_sha256: hash_value(&serde_json::to_value(&preparation).unwrap()).unwrap(),
            working_directory: grant.working_directory.to_str().unwrap().into(),
        },
        call,
        tool,
        preparation,
        cancellation: Arc::new(TurnCancelState::default()),
    })
}
fn request(operation: ManagedToolOperation) -> ManagedToolRequest {
    ManagedToolRequest {
        version: MANAGED_TOOL_BRIDGE_VERSION,
        request_id: "correlation".into(),
        operation,
    }
}

#[tokio::test]
async fn unregistered_client_and_invocation_parentage_cannot_issue_grants() {
    let (_root, state, _, call) = fixture().await;
    for caller in [
        ManagedCaller::Client(ClientId::new()),
        ManagedCaller::Invocation {
            session_id: call.session_id.unwrap().into(),
            plugin_id: call.harness.instance.plugin_id.clone(),
            invocation_id: "native-says-so".into(),
        },
    ] {
        let retry_call = ManagedSessionCall {
            session_id: call.session_id,
            parent_session_id: call.parent_session_id.clone(),
            assistance_destination_session_id: call.assistance_destination_session_id.clone(),
            harness: serde_json::from_value(serde_json::to_value(&call.harness).unwrap()).unwrap(),
        };
        assert!(
            ManagedToolBridge::issue(
                Arc::clone(&state),
                caller,
                retry_call,
                TurnExecutionOptions::default(),
                Arc::new(TurnCancelState::default())
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn an_agent_nobody_attends_is_told_why_a_bridged_call_that_would_ask_is_refused() {
    let (_root, state, caller, call) = fixture().await;
    let session = call.session_id.expect("session").into();
    let bridge = ManagedToolBridge::issue(
        Arc::clone(&state),
        caller,
        call,
        TurnExecutionOptions::default(),
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap()
    .1;
    let mut config = state.session_config(session).await;
    config
        .agent
        .entry(bridge.grant.agent_id.clone())
        .or_default()
        .permission
        .refuse_instead_of_asking = Some(true);
    state.session_configs.lock().await.insert(session, config);
    let outcome = InvocationRunner {
        state: Arc::clone(&state),
        grant: Arc::clone(&bridge.grant),
    }
    .invoke(pinned(&bridge.grant))
    .await
    .unwrap();
    assert!(
        matches!(&outcome, ManagedToolOutcome::Failed { message }
            if message.contains("nobody is there to answer")),
        "{outcome:?}"
    );
    assert!(state.pending_permissions.lock().await.is_empty());
    drop(bridge);
    drop(state);
}

#[tokio::test]
async fn ordinary_approval_denial_never_claims_or_dispatches() {
    let (_root, state, caller, call) = fixture().await;
    let bridge = bridge(Arc::clone(&state), caller, call).await;
    let retained = pinned(&bridge.grant);
    let runner = InvocationRunner {
        state: Arc::clone(&state),
        grant: Arc::clone(&bridge.grant),
    };
    let outcome = runner.invoke(Arc::clone(&retained)).await.unwrap();
    assert!(
        matches!(&outcome, ManagedToolOutcome::Failed { message }
            if message.contains("read-only inspection policy")),
        "{outcome:?}"
    );
    drop(runner);
    assert!(
        state
            .sessions
            .inspect_managed_tool(&bridge.grant.durable_owner, retained.call.id.clone())
            .await
            .unwrap()
            .is_none()
    );
    drop(bridge);
}

#[tokio::test]
async fn postapproval_owner_generation_recheck_prevents_claim() {
    let (_root, state, caller, call) = fixture().await;
    let mut bridge = bridge(Arc::clone(&state), caller, call).await;
    Arc::get_mut(&mut bridge.grant).unwrap().owner.generation += 1;
    let retained = pinned(&bridge.grant);
    let outcome = Mutex::new(None);
    {
        let scope = InvocationScope::new(
            TurnScope::without_events("managed", TurnGeneration::new(1)),
            retained.call.id.clone(),
        );
        assert!(
            PinnedInvoker {
                state: &state,
                grant: &bridge.grant,
                retained: &retained,
                outcome: &outcome,
                claimed: &std::sync::OnceLock::new(),
            }
            .invoke_tool(
                &retained.tool,
                &PreparedToolInvocation {
                    invocation: ToolInvocationDescriptor {
                        invocation_id: retained.call.id.clone(),
                        tool_name: retained.call.name.clone(),
                        arguments: retained.call.arguments.clone()
                    },
                    preparation: retained.preparation.clone(),
                },
                &scope
            )
            .await
            .is_err()
        );
    }
    assert!(
        state
            .sessions
            .inspect_managed_tool(&bridge.grant.durable_owner, retained.call.id.clone())
            .await
            .unwrap()
            .is_none()
    );
    drop(bridge);
}

#[tokio::test]
async fn session_agent_change_revokes_queue_and_postapproval_authority_before_claim() {
    let (_root, state, caller, call) = fixture().await;
    let session = call.session_id.unwrap();
    state
        .sessions
        .set_current_agent(session.into(), "build".into())
        .await
        .unwrap();
    let (grant, (retained, endpoint, serving)) = {
        let bridge = bridge(Arc::clone(&state), caller, call).await;
        assert_eq!(bridge.grant.agent_id, "build");
        assert!(bridge.grant.check(&state).await.is_ok());
        (Arc::clone(&bridge.grant), make_endpoint(bridge))
    };
    state
        .sessions
        .set_current_agent(session.into(), "plan".into())
        .await
        .unwrap();
    let outcome = Mutex::new(None);
    let scope = InvocationScope::new(
        TurnScope::without_events("managed", TurnGeneration::new(1)),
        retained.call.id.clone(),
    );
    assert!(
        PinnedInvoker {
            state: &state,
            grant: &grant,
            retained: &retained,
            outcome: &outcome,
            claimed: &std::sync::OnceLock::new(),
        }
        .invoke_tool(
            &retained.tool,
            &PreparedToolInvocation {
                invocation: ToolInvocationDescriptor {
                    invocation_id: retained.call.id.clone(),
                    tool_name: retained.call.name.clone(),
                    arguments: retained.call.arguments.clone(),
                },
                preparation: retained.preparation.clone(),
            },
            &scope,
        )
        .await
        .is_err()
    );
    assert_eq!(*outcome.lock().await, Some(ManagedToolOutcome::Rejected));
    assert!(
        state
            .sessions
            .inspect_managed_tool(&grant.durable_owner, retained.call.id.clone())
            .await
            .unwrap()
            .is_none()
    );
    drop(grant);
    let response = endpoint
        .request(request(ManagedToolOperation::Catalog {
            after: None,
            limit: 1,
        }))
        .await
        .unwrap();
    assert_eq!(response.request_id, "correlation");
    assert_eq!(response.outcome, ManagedToolOutcome::Rejected);
    drop(endpoint);
    serving.await.unwrap();
}

#[tokio::test]
async fn explicit_execution_profile_is_not_replaced_by_session_agent_changes() {
    let (_root, state, caller, call) = fixture().await;
    let session = call.session_id.unwrap();
    state
        .sessions
        .set_current_agent(session.into(), "build".into())
        .await
        .unwrap();
    let (_endpoint, bridge) = ManagedToolBridge::issue(
        Arc::clone(&state),
        caller,
        call,
        TurnExecutionOptions {
            agent_profile: Some("plan".into()),
            tools: bcode_session_models::TurnToolPolicy::ReadOnly,
            ..Default::default()
        },
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap();
    assert_eq!(bridge.grant.agent_id, "plan");
    assert!(bridge.grant.check(&state).await.is_ok());
    state
        .sessions
        .set_current_agent(session.into(), "plan".into())
        .await
        .unwrap();
    assert!(bridge.grant.check(&state).await.is_ok());
    state
        .sessions
        .set_current_agent(session.into(), "build".into())
        .await
        .unwrap();
    assert!(bridge.grant.check(&state).await.is_ok());
    let retained = pinned(&bridge.grant);
    let outcome = InvocationRunner {
        state: Arc::clone(&state),
        grant: Arc::clone(&bridge.grant),
    }
    .invoke(Arc::clone(&retained))
    .await
    .unwrap();
    assert!(
        matches!(&outcome, ManagedToolOutcome::Failed { message }
            if message.contains("nothing was started")),
        "{outcome:?}"
    );
    assert!(
        state
            .sessions
            .inspect_managed_tool(&bridge.grant.durable_owner, retained.call.id.clone())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn conflicting_preparation_id_is_rejected_without_repreparing() {
    let (_root, state, caller, call) = fixture().await;
    let mut bridge = bridge(state, caller, call).await;
    let retained = pinned(&bridge.grant);
    bridge
        .retained
        .insert(retained.call.id.clone(), Arc::clone(&retained));
    assert_eq!(
        bridge
            .prepare(
                retained.call.id.clone(),
                retained.call.name.clone(),
                retained.call.arguments.clone()
            )
            .await
            .unwrap(),
        prepared_outcome(&retained)
    );
    assert!(
        bridge
            .prepare(
                retained.call.id.clone(),
                retained.call.name.clone(),
                serde_json::json!({"path":"other"})
            )
            .await
            .is_err()
    );
    drop(bridge);
}

#[tokio::test]
async fn exact_replay_returns_canonical_result_and_uncertain_claim_never_dispatches() {
    let (_root, state, caller, call) = fixture().await;
    let mut bridge = bridge(Arc::clone(&state), caller, call).await;
    let retained = pinned(&bridge.grant);
    let ManagedToolClaimOutcome::New(claim) = state
        .sessions
        .claim_managed_tool(retained.identity.clone())
        .await
        .unwrap()
    else {
        panic!("new")
    };
    bridge
        .retained
        .insert(retained.call.id.clone(), Arc::clone(&retained));
    let operation = || {
        request(ManagedToolOperation::Invoke {
            invocation_id: retained.call.id.clone(),
            preparation_sha256: retained.identity.preparation_sha256.clone(),
        })
    };
    let mut altered_identity = retained.identity.clone();
    altered_identity.arguments_sha256 = "c".repeat(64);
    assert!(
        state
            .sessions
            .claim_managed_tool(altered_identity)
            .await
            .is_err()
    );
    assert_eq!(
        bridge.handle(operation()).await.unwrap(),
        ManagedToolOutcome::Uncertain
    );
    state
        .sessions
        .start_managed_tool(retained.identity.clone(), claim.claim_sequence)
        .await
        .unwrap();
    let result = bcode_session_models::ToolInvocationResultRecord {
        invocation_id: retained.call.id.clone(),
        model_output: "canonical result".into(),
        is_error: false,
        content: vec![],
        presentation: None,
        result: None,
    };
    state
        .sessions
        .complete_managed_tool(
            retained.identity.clone(),
            claim.claim_sequence,
            result.clone(),
        )
        .await
        .unwrap();
    let expected = ManagedToolOutcome::Recorded {
        result: serde_json::to_value(result).unwrap(),
    };
    retained.cancellation.close();
    assert_eq!(bridge.handle(operation()).await.unwrap(), expected);
    assert_eq!(bridge.handle(operation()).await.unwrap(), expected);
    assert_eq!(
        bridge
            .handle(request(ManagedToolOperation::Inspect {
                invocation_id: retained.call.id.clone()
            }))
            .await
            .unwrap(),
        expected
    );
    drop(bridge);
}

/// A child of another daemon is only called gone when that daemon ended for certain.
#[tokio::test]
async fn the_agent_of_a_child_is_elsewhere_while_its_daemon_lives_and_gone_after_that() {
    use crate::harness_dispatch::agent_place;
    use bcode_plugin_sdk::managed_session::ManagedDelegationAgent::{Elsewhere, Gone, Here};
    let (root, state, _, call) = fixture().await;
    let session = SessionId::from(call.session_id.unwrap());
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some(bcode_ipc::BUILD_FINGERPRINT.into()),
            daemon_instance_id: Some("next-daemon".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let owner = ExternalHarnessOwner {
        session_id: session,
        generation: 1,
        artifact_id: bcode_ipc::BUILD_FINGERPRINT.into(),
        daemon_id: "next-daemon".into(),
    };
    let next = fixture_server(sessions, owner);
    assert_eq!(agent_place(&state, session).await, Here);

    // It looks at its agent now and then, and holds the child only while it does.
    let held = || {
        bcode_session::lease::certain_session_owner(root.path(), session)
            .unwrap()
            .is_some()
    };
    let look = state
        .sessions
        .acquire_session_ownership(session, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
        .unwrap();
    assert!(held());
    assert_eq!(agent_place(&next, session).await, Elsewhere);
    drop(look);
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while held() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nobody holds it between two looks");
    assert_eq!(agent_place(&next, session).await, Elsewhere);

    drop(state);
    let after_its_end = agent_place(&next, session).await;
    drop(next);
    assert_eq!(after_its_end, Gone);
}

/// Only a call that no attempt claimed may be told that one more try is safe.
#[expect(
    clippy::significant_drop_tightening,
    reason = "the bridge moves into the task that serves it"
)]
#[tokio::test]
async fn a_claimed_call_is_never_called_safe_to_repeat() {
    // What the repeated call finds: its own preparation or none, and its client or none.
    for (retained_here, hash_fits, attended) in [
        (true, false, true),
        (true, true, false),
        (false, true, true),
        (false, false, true),
        (false, true, false),
    ] {
        for claimed in [true, false] {
            let (_root, state, caller, call) = fixture().await;
            let ManagedCaller::Client(client) = caller else {
                panic!("client fixture")
            };
            let mut bridge = bridge(Arc::clone(&state), ManagedCaller::Client(client), call).await;
            let retained = pinned(&bridge.grant);
            if claimed {
                // By an earlier grant.
                let mut identity = retained.identity.clone();
                identity.grant_id = "another-grant".into();
                state.sessions.claim_managed_tool(identity).await.unwrap();
            }
            if retained_here {
                bridge
                    .retained
                    .insert(retained.call.id.clone(), Arc::clone(&retained));
            }
            let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
            bridge.receiver = receiver;
            if !attended {
                state.set_client_runtime_context(client, None).await;
            }
            let serving = tokio::spawn(Box::new(bridge).serve());
            let preparation_sha256 = if hash_fits {
                retained.identity.preparation_sha256.clone()
            } else {
                "c".repeat(64)
            };
            let endpoint = ManagedToolEndpoint { sender };
            let response = endpoint
                .request(request(ManagedToolOperation::Invoke {
                    invocation_id: retained.call.id.clone(),
                    preparation_sha256,
                }))
                .await
                .unwrap();
            let expected = if claimed {
                ManagedToolOutcome::Uncertain
            } else {
                ManagedToolOutcome::Rejected
            };
            let case = (retained_here, hash_fits, attended, claimed);
            assert_eq!(response.outcome, expected, "{case:?}");
            drop(endpoint);
            serving.await.unwrap();
        }
    }
}

#[tokio::test]
async fn revoked_bootstrap_invalidates_an_already_issued_endpoint() {
    let (_root, state, caller, call) = fixture().await;
    let ManagedCaller::Client(client) = caller else {
        panic!("client fixture")
    };
    let mut bridge = bridge(Arc::clone(&state), ManagedCaller::Client(client), call).await;
    state.set_client_runtime_context(client, None).await;
    assert!(
        bridge
            .handle(request(ManagedToolOperation::Inspect {
                invocation_id: "ordinary-call".into()
            }))
            .await
            .is_err()
    );
    drop(bridge);
}

#[tokio::test]
async fn queue_service_is_not_a_public_or_invocation_routing_capability() {
    let (_root, state, _, _) = fixture().await;
    let direct = crate::plugin_operations::invoke_service(
        &state,
        "test.managed-tools",
        bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR,
        "bind".into(),
        vec![],
    )
    .await;
    assert!(direct.is_err());
    let discovered = crate::plugin_operations::call_service(
        &state,
        bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR,
        "bind".into(),
        vec![],
    )
    .await;
    assert!(discovered.is_err());
}

#[tokio::test]
async fn preparation_capacity_is_active_pressure_not_a_session_lifetime_limit() {
    let (_root, state, caller, call) = fixture().await;
    let mut bridge = bridge(state, caller, call).await;
    for index in 0..MAX_PREPARATIONS {
        let mut retained = pinned(&bridge.grant);
        let id = format!("cancelled-{index}");
        let preparation = Arc::get_mut(&mut retained).unwrap();
        preparation.call.id.clone_from(&id);
        preparation.identity.invocation_id.clone_from(&id);
        bridge.retained.insert(id, retained);
    }
    assert!(
        bridge.reclaim_preparations().await.is_err(),
        "live unclaimed work exerts explicit pressure"
    );
    for preparation in bridge.retained.values() {
        preparation.cancellation.close();
    }
    bridge.reclaim_preparations().await.unwrap();
    assert!(bridge.retained.is_empty());
    drop(bridge);
}

fn make_endpoint(
    mut driver: ManagedToolBridge,
) -> (
    Arc<RetainedPreparation>,
    ManagedToolEndpoint,
    tokio::task::JoinHandle<()>,
) {
    let retained = pinned(&driver.grant);
    driver
        .retained
        .insert(retained.call.id.clone(), Arc::clone(&retained));
    let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
    driver.receiver = receiver;
    (
        retained,
        ManagedToolEndpoint { sender },
        tokio::spawn(Box::new(driver).serve()),
    )
}

#[tokio::test]
async fn issued_queue_correlates_inspect_and_cancellation_without_native_lock() {
    let (_root, state, caller, call) = fixture().await;
    let (retained, endpoint, serving) =
        make_endpoint(bridge(Arc::clone(&state), caller, call).await);
    let response = endpoint
        .request(request(ManagedToolOperation::Inspect {
            invocation_id: retained.call.id.clone(),
        }))
        .await
        .unwrap();
    assert_eq!(response.request_id, "correlation");
    assert_eq!(response.outcome, ManagedToolOutcome::Missing);
    assert_eq!(
        endpoint
            .request(request(ManagedToolOperation::Cancel {
                invocation_id: retained.call.id.clone()
            }))
            .await
            .unwrap()
            .outcome,
        ManagedToolOutcome::CancelRequested
    );
    assert!(retained.cancellation.is_cancelled());
    drop(endpoint);
    serving.await.unwrap();
}

#[tokio::test]
async fn production_file_preparation_keeps_canonical_history_responsive() {
    use tracing_subscriber::prelude::*;
    let progress = progress::Progress::new();
    // This current-thread test scopes the subscriber to its runtime thread, including
    // spawned bridge/actor tasks, without changing the process-global subscriber.
    let subscriber = tracing_subscriber::registry().with(progress.clone());
    let _diagnostics = tracing::subscriber::set_default(subscriber);
    Box::pin(async {
        let (root, state, caller, call) = configured_fixture(true).await;
        std::fs::write(root.path().join("fixture.txt"), "offline fixture").unwrap();
        progress
            .live(
                "canonical approval and native tool observation",
                Box::pin(native_observation::observe_native_read(
                    &state, &caller, &call,
                )),
            )
            .await;
        let (endpoint, driver) = ManagedToolBridge::issue(
            Arc::clone(&state),
            caller,
            call,
            TurnExecutionOptions {
                tools: bcode_session_models::TurnToolPolicy::ReadOnly,
                ..Default::default()
            },
            Arc::new(TurnCancelState::default()),
        )
        .await
        .unwrap();
        let owner = driver.grant.owner.session_id;
        let task = tokio::spawn(Box::new(driver).serve());
        let preparation = endpoint.request(ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: "mcp-prepare".into(),
            operation: ManagedToolOperation::Prepare {
                invocation_id: "native-shaped-file-read".into(),
                tool_name: "filesystem.read".into(),
                arguments: serde_json::json!({"path":"fixture.txt"}),
            },
        });
        let history = state.sessions.external_harness_history(owner, None, 16);
        // Preparation must not block canonical history: both finish, however long a
        // loaded machine takes, and neither waits on the other.
        let (prepared, history) = tokio::join!(
            progress.request("prepare", 0, preparation),
            progress.request("history", 0, history),
        );
        let ManagedToolOutcome::Prepared {
            preparation_sha256, ..
        } = prepared.unwrap().outcome
        else {
            panic!("real file preparation must succeed");
        };
        history.unwrap();
        let invoking = endpoint.request(ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: "mcp-invoke".into(),
            operation: ManagedToolOperation::Invoke {
                invocation_id: "native-shaped-file-read".into(),
                preparation_sha256,
            },
        });
        let history = state.sessions.external_harness_history(owner, None, 16);
        let probes = invocation_probes(&endpoint, &progress);
        // All branches begin together and each is awaited by progress, so the latency of
        // 16 sequential probes cannot be mistaken for a blocked Invoke or history read.
        let (invoked, history, ()) = tokio::join!(
            progress.request("invoke", 0, invoking),
            progress.request("history", 0, history),
            progress.branch("probes", 0, probes),
        );
        progress.dump();
        assert!(matches!(
            invoked.unwrap().outcome,
            ManagedToolOutcome::Recorded { .. }
        ));
        history.unwrap();
        drop(endpoint);
        progress.live("bridge shutdown", task).await.unwrap();
    })
    .await;
}

async fn invocation_probes(endpoint: &ManagedToolEndpoint, progress: &progress::Progress) {
    for index in 0..16 {
        let response = progress
            .request(
                "inspect",
                index,
                endpoint.request(ManagedToolRequest {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: format!("concurrent-inspect-{index}"),
                    operation: ManagedToolOperation::Inspect {
                        invocation_id: "native-shaped-file-read".into(),
                    },
                }),
            )
            .await;
        assert!(response.is_ok(), "inspect transport must succeed");
        assert_ne!(response.unwrap().outcome, ManagedToolOutcome::Rejected);
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn independently_scheduled_invocation_releases_gate_during_inline_inspection() {
    let gate = Arc::new(Mutex::new(()));
    let invocation_gate = Arc::clone(&gate);
    let (entered, acquired) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut pending = tokio::task::JoinSet::new();
    pending.spawn(async move {
        let guard = invocation_gate.lock().await;
        entered.send(()).unwrap();
        released.await.unwrap();
        drop(guard);
    });
    acquired.await.unwrap();
    // The driver now waits inline on the same gate, without polling join_next.
    release.send(()).unwrap();
    let guard = tokio::time::timeout(Duration::from_secs(1), gate.lock())
        .await
        .expect("invocation must progress independently of metadata");
    drop(guard);
    pending.join_next().await.unwrap().unwrap();
    assert!(pending.is_empty());
}

#[tokio::test]
async fn dropping_invocation_task_set_aborts_without_detaching_gate_holder() {
    let gate = Arc::new(Mutex::new(()));
    let invocation_gate = Arc::clone(&gate);
    let (entered, acquired) = oneshot::channel();
    let mut pending = tokio::task::JoinSet::new();
    pending.spawn(async move {
        let guard = invocation_gate.lock().await;
        entered.send(()).unwrap();
        std::future::pending::<()>().await;
        drop(guard);
    });
    acquired.await.unwrap();
    drop(pending);
    let guard = tokio::time::timeout(Duration::from_secs(1), gate.lock())
        .await
        .expect("task-set drop must not detach invocation authority");
    drop(guard);
}

const COVERED_BRIDGE_MANIFEST: &str = r#"
id = "test.managed-tools-covered"
name = "Covered managed tools fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Managed fixture"
[[services]]
class = "service"
interface_id = "harness-tool-queue/v1"
name = "Host queue"
[managed_tools]
bridge_tool_prefix = "mcp__bcode-tools__"
covered_tools = ["filesystem.read"]
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-covered-fixture"
"#;

fn covered_fixture_server(
    sessions: bcode_session::SessionManager,
    durable: ExternalHarnessOwner,
) -> Arc<ServerState> {
    let bundle =
        bcode_plugin::StaticBundledPlugin::from_definition(COVERED_BRIDGE_MANIFEST, || {
            fixture_definition!(
                NeverNativeWithQueue,
                COVERED_BRIDGE_MANIFEST,
                [
                    (
                        bcode_harness_models::contract::SERVICE_DESCRIPTOR,
                        bcode_harness_models::bpdl::SERVICE_PACKAGES
                    ),
                    (
                        bcode_harness_models::tool_queue_contract::SERVICE_DESCRIPTOR,
                        bcode_harness_models::bpdl::SERVICE_PACKAGES
                    )
                ]
            )
        });
    let mut state = Arc::new(crate::tests::test_server_state_with_plugins(
        sessions,
        crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                bundle,
                bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                    bcode_filesystem_plugin::plugin_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                    bcode_default_agents_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap(),
    ));
    {
        let host = Arc::get_mut(&mut state).unwrap();
        host.daemon_status.instance_id = durable.daemon_id;
        host.daemon_status.build_fingerprint = durable.artifact_id;
        host.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
        host.daemon_status.state_location_id = Some(bcode_ipc::state_location_id());
        crate::tests::publish_test_execution_lifetime(host);
    }
    crate::harness::install_canonical_backend(&state).unwrap();
    state
}

async fn covered_fixture_with_agents() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some(bcode_ipc::BUILD_FINGERPRINT.into()),
            daemon_instance_id: Some("managed-daemon".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let session = sessions
        .create_session(None, root.path().into())
        .await
        .unwrap();
    let durable = ExternalHarnessOwner {
        session_id: session.id,
        generation: 1,
        artifact_id: bcode_ipc::BUILD_FINGERPRINT.into(),
        daemon_id: "managed-daemon".into(),
    };
    let instance = HarnessInstance {
        instance_id: "primary-harness".into(),
        plugin_id: "test.managed-tools-covered".into(),
        executable: "/not-run".into(),
        config_namespace: "/fixture".into(),
        auth: HarnessAuthBinding {
            provider_id: "fixture".into(),
            profile: "native".into(),
            credential_namespace: "fixture".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    };
    let capability = HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: vec![],
    };
    let capabilities = HarnessCapabilities {
        model_switch: HarnessCapability::unsupported(),
        permission_mode: HarnessCapability::unsupported(),
        resume: capability.clone(),
        steering: capability.clone(),
        approval: capability.clone(),
        questions: capability.clone(),
        assistance: capability.clone(),
        interrupt: capability.clone(),
        authoritative_settlement: capability.clone(),
        background_continuation: capability.clone(),
        authentication: capability,
    };
    sessions
        .configure_external_harness(&durable, instance.clone(), capabilities)
        .await
        .unwrap();
    let state = covered_fixture_server(sessions, durable);
    let client = ClientId::new();
    state
        .set_client_runtime_context(
            client,
            Some(ClientRuntimeContext {
                working_directory: Some(root.path().into()),
                ..Default::default()
            }),
        )
        .await;
    let call = ManagedSessionCall {
        session_id: Some(session.id.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "host-bootstrap".into(),
            instance,
            kind: HarnessRequestKind::Inspect,
        },
    };
    (root, state, ManagedCaller::Client(client), call)
}

/// Every catalog tool name, following `next` across pages as harness bridges do.
async fn catalog_tool_names(bridge: &mut ManagedToolBridge) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut after = None;
    loop {
        let outcome = bridge
            .handle(request(ManagedToolOperation::Catalog { after, limit: 64 }))
            .await
            .unwrap();
        let ManagedToolOutcome::Catalog { tools, next } = outcome else {
            panic!("expected catalog outcome, got {outcome:?}");
        };
        names.extend(
            tools
                .into_iter()
                .filter_map(|value| value.get("name")?.as_str().map(ToOwned::to_owned)),
        );
        if next.is_none() {
            return names;
        }
        after = next;
    }
}

fn clone_call(call: &ManagedSessionCall) -> ManagedSessionCall {
    serde_json::from_value(serde_json::to_value(call).unwrap()).unwrap()
}

/// Replace `session`'s configuration overlay.
async fn set_session_config(
    state: &ServerState,
    session: SessionId,
    cfg: bcode_config::BcodeConfig,
) {
    state.session_configs.lock().await.insert(session, cfg);
}

#[tokio::test]
async fn exposure_modes_covered_tools_and_agent_profile_filter_catalog_prepare_and_advertisements()
{
    let (root, state, caller, call) = covered_fixture_with_agents().await;
    let session = call.session_id.unwrap();
    std::fs::write(root.path().join("note.txt"), "hello").unwrap();

    let (_endpoint, mut bridge) = ManagedToolBridge::issue(
        Arc::clone(&state),
        caller.clone(),
        clone_call(&call),
        TurnExecutionOptions::default(),
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap();

    // Default Complement omits covered_tools (`filesystem.read`) and includes uncovered tools.
    let names = catalog_tool_names(&mut bridge).await;
    assert!(!names.contains("filesystem.read"));
    assert!(names.contains("filesystem.write"));
    assert_unavailable(
        &mut bridge,
        "covered-read",
        "filesystem.read",
        serde_json::json!({"path": "note.txt"}),
    )
    .await;

    let ads = build_bridged_tool_advertisements(&state, &caller, &call).await;
    assert!(!ads.iter().any(|ad| ad.canonical_name == "filesystem.read"));
    assert!(ads.iter().any(|ad| {
        ad.canonical_name == "filesystem.write" && ad.wire_name == "filesystem_write"
    }));

    // Explicit include / exclude overrides Complement.
    let mut cfg = bcode_config::BcodeConfig::default();
    cfg.harness.tools.include.insert("filesystem.read".into());
    cfg.harness.tools.exclude.insert("filesystem.write".into());
    set_session_config(&state, session.into(), cfg).await;
    let names = catalog_tool_names(&mut bridge).await;
    assert!(names.contains("filesystem.read"));
    assert!(!names.contains("filesystem.write"));

    // Per-instance override: mode = All exposes covered tools.
    let mut cfg = bcode_config::BcodeConfig::default();
    cfg.harness.tools.instances.insert(
        "primary-harness".into(),
        bcode_config::HarnessToolExposureOverride {
            mode: Some(bcode_config::ManagedToolExposureMode::All),
            ..Default::default()
        },
    );
    set_session_config(&state, session.into(), cfg).await;
    let names = catalog_tool_names(&mut bridge).await;
    assert!(names.contains("filesystem.read") && names.contains("filesystem.write"));

    // Per-instance override: mode = None hides every tool from Catalog, Prepare, and advertisements.
    let mut cfg = bcode_config::BcodeConfig::default();
    cfg.harness.tools.instances.insert(
        "primary-harness".into(),
        bcode_config::HarnessToolExposureOverride {
            mode: Some(bcode_config::ManagedToolExposureMode::None),
            include: BTreeSet::from(["filesystem.read".into()]),
            ..Default::default()
        },
    );
    set_session_config(&state, session.into(), cfg).await;
    assert_eq!(catalog_tool_names(&mut bridge).await, BTreeSet::new());
    assert_eq!(
        build_bridged_tool_advertisements(&state, &caller, &call).await,
        Vec::new()
    );
    assert_unavailable(
        &mut bridge,
        "none-read",
        "filesystem.read",
        serde_json::json!({"path": "note.txt"}),
    )
    .await;

    // Plan agent profile excludes mutating tools even in mode = All.
    let mut cfg = bcode_config::BcodeConfig::default();
    cfg.harness.tools.mode = bcode_config::ManagedToolExposureMode::All;
    set_session_config(&state, session.into(), cfg).await;
    let (_plan_endpoint, mut plan_bridge) = ManagedToolBridge::issue(
        Arc::clone(&state),
        caller,
        call,
        TurnExecutionOptions {
            agent_profile: Some("plan".into()),
            ..Default::default()
        },
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap();
    let plan_names = catalog_tool_names(&mut plan_bridge).await;
    assert!(plan_names.contains("filesystem.read") && !plan_names.contains("filesystem.write"));
    assert_unavailable(
        &mut plan_bridge,
        "plan-write",
        "filesystem.write",
        serde_json::json!({"path": "blocked.txt", "contents": "x"}),
    )
    .await;
}

/// Prepare `tool` and require the refusal naming it as unavailable.
async fn assert_unavailable(
    bridge: &mut ManagedToolBridge,
    id: &str,
    tool: &str,
    arguments: serde_json::Value,
) {
    let outcome = bridge
        .prepare(id.into(), tool.into(), arguments)
        .await
        .unwrap();
    assert!(
        matches!(&outcome, ManagedToolOutcome::Failed { message } if message.contains(tool)),
        "{outcome:?}"
    );
}

async fn prepare_and_invoke_write(
    bridge: &mut ManagedToolBridge,
    id: &str,
    path: &str,
    contents: &str,
) -> ManagedToolOutcome {
    let ManagedToolOutcome::Prepared {
        preparation_sha256, ..
    } = bridge
        .handle(request(ManagedToolOperation::Prepare {
            invocation_id: id.into(),
            tool_name: "filesystem.write".into(),
            arguments: serde_json::json!({"path": path, "contents": contents}),
        }))
        .await
        .unwrap()
    else {
        panic!("expected prepare to succeed for {id}");
    };
    bridge
        .handle(request(ManagedToolOperation::Invoke {
            invocation_id: id.into(),
            preparation_sha256,
        }))
        .await
        .unwrap()
}

#[tokio::test]
async fn session_scoped_bypass_allows_client_tool_calls_and_narrows_immediately() {
    let (root, state, caller, call) = covered_fixture_with_agents().await;
    let session = call.session_id.unwrap();

    let cfg: bcode_config::BcodeConfig =
        toml::from_str("[agent.build.permission.tools]\n\"filesystem.write\" = \"deny\"\n")
            .unwrap();
    state
        .session_configs
        .lock()
        .await
        .insert(session.into(), cfg);

    // AlwaysAsk is rejected for every caller.
    assert!(
        ManagedToolBridge::issue(
            Arc::clone(&state),
            caller.clone(),
            clone_call(&call),
            TurnExecutionOptions {
                permission_mode: bcode_session_models::TurnPermissionMode::AlwaysAsk,
                ..Default::default()
            },
            Arc::new(TurnCancelState::default()),
        )
        .await
        .is_err()
    );

    let cancellation = Arc::new(TurnCancelState::default());
    let (_endpoint, mut bridge) = ManagedToolBridge::issue(
        Arc::clone(&state),
        caller,
        call,
        TurnExecutionOptions {
            permission_mode: bcode_session_models::TurnPermissionMode::Bypass,
            ..Default::default()
        },
        Arc::clone(&cancellation),
    )
    .await
    .unwrap();

    // Admitted in Bypass: executes without prompting (bypassing agent deny).
    let first = prepare_and_invoke_write(&mut bridge, "bypass-1", "first.txt", "bypassed").await;
    assert!(
        matches!(first, ManagedToolOutcome::Recorded { .. }),
        "expected bypass call to execute and record, got {first:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("first.txt")).unwrap(),
        "bypassed"
    );

    // Revoking bypass narrows the SAME running grant before its next tool call.
    cancellation.revoke_bypass();
    let second = prepare_and_invoke_write(&mut bridge, "bypass-2", "second.txt", "blocked").await;
    let ManagedToolOutcome::Failed { message } = second else {
        panic!("expected the refusal, got {second:?}");
    };
    assert!(message.starts_with("refused, and nothing was started: "));
    // The rule that stands in the way, and what the agent can do about it.
    for part in [
        "\"filesystem.write\" = \"deny\"",
        "build agent",
        "tell the user",
    ] {
        assert!(message.contains(part), "{message}");
    }
    assert!(!root.path().join("second.txt").exists());
}

#[tokio::test]
async fn a_tool_refusing_preparation_returns_its_own_explanation() {
    let (_root, state, caller, call) = fixture().await;
    let (_endpoint, mut bridge) = ManagedToolBridge::issue(
        state,
        caller,
        call,
        TurnExecutionOptions::default(),
        Arc::new(TurnCancelState::default()),
    )
    .await
    .unwrap();
    // `fixture.strict` refuses a call without `path` while preparing it.
    let outcome = bridge
        .prepare(
            "refused".into(),
            "fixture.strict".into(),
            serde_json::json!({"unexpected": true}),
        )
        .await
        .unwrap();
    let ManagedToolOutcome::Failed { message } = outcome else {
        panic!("expected the tool's refusal, got {outcome:?}");
    };
    assert!(message.contains("path is required"), "{message}");
    assert!(message.len() <= bcode_harness_models::MAX_HARNESS_REASON_BYTES);
    // Nothing was retained, so a corrected call prepares afresh.
    assert!(!bridge.retained.contains_key("refused"));
    // A tool the grant does not expose is named as unavailable, not silently denied.
    let unknown = bridge
        .prepare(
            "unknown".into(),
            "fixture.nonexistent".into(),
            serde_json::json!({}),
        )
        .await
        .unwrap();
    assert!(
        matches!(&unknown, ManagedToolOutcome::Failed { message } if message.contains("fixture.nonexistent")),
        "{unknown:?}"
    );
    drop(bridge);
}

#[test]
fn tool_refusals_are_bounded_at_a_character_boundary() {
    let long = "é".repeat(bcode_harness_models::MAX_HARNESS_REASON_BYTES);
    let ManagedToolOutcome::Failed { message } = tool_refusal(&long) else {
        panic!("refusal");
    };
    assert!(message.len() <= bcode_harness_models::MAX_HARNESS_REASON_BYTES);
    assert!(message.chars().all(|c| c == 'é'));
}

#[test]
fn pack_bridged_tool_advertisements_reserves_budget_for_eager_tools() {
    let make_tool = |name: &str, description: String| {
        RegisteredTool::inline(bcode_tool::ToolDefinition {
            name: name.to_owned(),
            description,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"title": {"type": "string"}},
                "required": ["title"]
            }),
        })
    };

    // 1. Count limit (> 128): eager tool sorted past index 128 must still be packed.
    let mut many: Vec<(RegisteredTool, bool)> = (0..140)
        .map(|idx| {
            (
                make_tool(&format!("aaa.tool_{idx:03}"), "regular".into()),
                false,
            )
        })
        .collect();
    many.push((
        make_tool("zzz.feedback.report", "Report friction".into()),
        true,
    ));

    let packed_count = pack_bridged_tool_advertisements(
        many,
        MAX_BRIDGED_TOOL_ADVERTISEMENTS,
        MAX_HARNESS_WIRE_BYTES / 2,
    );
    assert_eq!(packed_count.len(), MAX_BRIDGED_TOOL_ADVERTISEMENTS);
    let eager = packed_count
        .iter()
        .find(|ad| ad.canonical_name == "zzz.feedback.report")
        .expect("eager tool must survive 128-tool catalog truncation");
    assert!(eager.always_load);

    // 2. Byte budget overflow: earlier huge regular schemas must not crowd out an eager tool.
    let mut heavy: Vec<(RegisteredTool, bool)> = (0..10)
        .map(|idx| {
            (
                make_tool(&format!("aaa.heavy_{idx:02}"), "x".repeat(4_000)),
                false,
            )
        })
        .collect();
    heavy.push((
        make_tool("zzz.feedback.report", "Report friction".into()),
        true,
    ));

    let byte_budget = 10_000;
    let packed_bytes =
        pack_bridged_tool_advertisements(heavy, MAX_BRIDGED_TOOL_ADVERTISEMENTS, byte_budget);
    let total_bytes: usize = packed_bytes
        .iter()
        .map(|ad| serde_json::to_vec(ad).unwrap().len())
        .sum();
    assert!(total_bytes <= byte_budget, "total_bytes={total_bytes}");
    let eager = packed_bytes
        .iter()
        .find(|ad| ad.canonical_name == "zzz.feedback.report")
        .expect("eager tool must survive byte-budget overflow");
    assert!(eager.always_load);
}
