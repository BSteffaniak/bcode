//! Fresh Start crosses production admission, canonical delivery and static native transport.
//! Queue support must not require a target before Open has created that target.
mod idle;
use super::*;
use crate::harness::test_tool_queue::tool_queue_provider;
use bcode_harness_models::*;
use bcode_plugin_sdk::harness_provider;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MANIFEST: &str = r#"
id = "test.start-queue"
name = "Fresh Start queue fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Native lifecycle"
[[services]]
class = "service"
interface_id = "harness-tool-queue/v1"
name = "Host queue"
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-start-queue-fixture"
"#;
static OPENS: AtomicUsize = AtomicUsize::new(0);
static SUBMITS: AtomicUsize = AtomicUsize::new(0);
static QUEUES: AtomicUsize = AtomicUsize::new(0);
static BINDS: AtomicUsize = AtomicUsize::new(0);
static FAIL_DRAIN: AtomicBool = AtomicBool::new(false);
static COMPLETIONS: AtomicUsize = AtomicUsize::new(0);
static CONFIRMED_CATALOG: AtomicBool = AtomicBool::new(false);
static FAIL_INSPECT: AtomicBool = AtomicBool::new(false);
#[derive(Default)]
struct StartQueue(std::sync::Mutex<StartQueueState>);
#[derive(Default)]
struct StartQueueState {
    bind_attempts: usize,
    scope: Option<ManagedToolQueueScope>,
    catalog_pending: bool,
}

/// Ends a test that hangs. How long the steps take depends on how busy the machine is and says
/// nothing about the queue.
const HANG: Duration = Duration::from_secs(120);

/// Wait until the native side got more than `before` answers. A queue that stops before it
/// delivers one, as `serving` tells, fails the test at once: nothing else would deliver it.
async fn delivered_after(before: usize, serving: impl Fn() -> bool + Send + Sync, what: &str) {
    let delivered = || COMPLETIONS.load(Ordering::SeqCst) > before;
    tokio::time::timeout(HANG, async {
        while !delivered() {
            // Read before the count: a queue may deliver and then stop.
            let serving = serving();
            assert!(serving || delivered(), "the queue stopped: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the queue delivered nothing: {what}"));
}

fn capabilities() -> HarnessCapabilities {
    let capability = HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: vec![],
    };
    HarnessCapabilities {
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
    }
}
fn prepared_response(
    open: &HarnessOpenRequest,
    instance: &HarnessInstance,
) -> HarnessServiceResponseKind {
    OPENS.fetch_add(1, Ordering::SeqCst);
    HarnessServiceResponseKind::Prepared {
        response: HarnessPreparedSession {
            open_id: open.open_id.clone(),
            session_id: open.session_id.clone(),
            instance_id: instance.instance_id.clone(),
            generation: open.generation,
            native_version: "fixture".into(),
            requested_native_session_id: Some(open.session_id.clone()),
        },
    }
}

impl StartQueueState {
    fn queue_response(&mut self, request: ManagedToolQueueRequest) -> ManagedToolQueueResponse {
        match request {
            ManagedToolQueueRequest::Bind { scope } => {
                BINDS.fetch_add(1, Ordering::SeqCst);
                self.bind_attempts += 1;
                self.scope = Some(scope);
                self.catalog_pending = true;
                // Simulate a bind applied natively with an unusable acknowledgement.
                // The host must revoke even though it cannot accept this response.
                if self.bind_attempts == 1 {
                    ManagedToolQueueResponse::Rejected
                } else {
                    ManagedToolQueueResponse::Bound
                }
            }
            ManagedToolQueueRequest::Revoke { scope } => {
                if self.scope.as_ref() == Some(&scope) {
                    self.scope = None;
                }
                ManagedToolQueueResponse::Revoked
            }
            ManagedToolQueueRequest::Drain { scope, .. } => {
                if FAIL_DRAIN.swap(false, Ordering::SeqCst) {
                    ManagedToolQueueResponse::Rejected
                } else if self.scope.as_ref() == Some(&scope) {
                    let requests = if std::mem::take(&mut self.catalog_pending)
                        || CONFIRMED_CATALOG.swap(false, Ordering::SeqCst)
                    {
                        vec![ManagedToolRequest {
                            version: MANAGED_TOOL_BRIDGE_VERSION,
                            request_id: "fixture-catalog".into(),
                            operation: ManagedToolOperation::Catalog {
                                after: None,
                                limit: 1,
                            },
                        }]
                    } else {
                        vec![]
                    };
                    ManagedToolQueueResponse::Requests { requests }
                } else {
                    ManagedToolQueueResponse::Rejected
                }
            }
            ManagedToolQueueRequest::Complete { response, .. } => {
                assert!(
                    matches!(response.outcome, ManagedToolOutcome::Catalog { .. }),
                    "fresh admitted queue must deliver a catalog, not a rejected liveness result"
                );
                COMPLETIONS.fetch_add(1, Ordering::SeqCst);
                ManagedToolQueueResponse::Completed
            }
        }
    }
}

impl Plugin for StartQueue {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>()
            .provide::<dyn tool_queue_contract::v1::HarnessToolQueue>();
    }
}
harness_provider!(StartQueue, serve);
tool_queue_provider!(StartQueue, serve_queue);

impl StartQueue {
    fn serve_queue(
        &self,
        _cx: &Call,
        operation: &str,
        request: ManagedToolQueueRequest,
    ) -> impl Future<Output = author::Result<ManagedToolQueueResponse>> + Send + use<> {
        assert_eq!(request.operation(), operation);
        QUEUES.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(self.0.lock().unwrap().queue_response(request)))
    }

    fn serve(
        &self,
        _cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> impl Future<Output = author::Result<HarnessServiceResponse>> + Send + use<> {
        std::future::ready(self.answer(operation, request))
    }

    fn answer(
        &self,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> author::Result<HarnessServiceResponse> {
        assert_eq!(request.kind.operation(), operation);
        let kind = match &request.kind {
            HarnessRequestKind::Inspect => {
                if FAIL_INSPECT.swap(false, Ordering::SeqCst) {
                    return Err(author::Error::service(
                        "unavailable",
                        "fixture inspection unavailable",
                    ));
                }
                HarnessServiceResponseKind::Inspection {
                    response: HarnessInspection {
                        native_version: "fixture".into(),
                        executable_identity: request.instance.executable.clone(),
                        config_namespace: request.instance.config_namespace.clone(),
                        capabilities: capabilities(),
                    },
                }
            }
            HarnessRequestKind::Open { request: open } => {
                prepared_response(open, &request.instance)
            }
            HarnessRequestKind::Submit { submission, .. } => {
                SUBMITS.fetch_add(1, Ordering::SeqCst);
                assert!(
                    self.0.lock().unwrap().scope.is_some(),
                    "first input requires an installed host queue"
                );
                HarnessServiceResponseKind::Receipt {
                    response: HarnessReceipt {
                        submission_id: submission.submission_id.clone(),
                        attempt_id: submission.attempt_id.clone(),
                        session_id: submission.session_id.clone(),
                        generation: submission.generation,
                        state: HarnessDeliveryState::NativeAccepted,
                        native_request_id: Some("fixture-request".into()),
                    },
                }
            }
            _ => panic!("unexpected lifecycle operation"),
        };
        Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
            operation,
            kind,
        })
    }
}

#[tokio::test]
async fn fresh_start_delivers_open_before_any_tool_grant_and_retry_never_redelivers() {
    fresh_start_journey().await;
}

fn start_queue_state(sessions: bcode_session::SessionManager) -> ServerState {
    let mut state = crate::tests::test_server_state_with_plugins(
        sessions,
        crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[bcode_plugin::StaticBundledPlugin::from_definition(
                MANIFEST,
                || {
                    fixture_definition!(
                        StartQueue,
                        MANIFEST,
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
                },
            )],
        )
        .unwrap(),
    );
    state.daemon_status.build_fingerprint = "fresh-start".into();
    state.daemon_status.instance_id = "fresh-daemon".into();
    state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    crate::tests::publish_test_execution_lifetime(&mut state);
    state
}

fn fresh_open_call(session: SessionId, directory: &std::path::Path) -> ManagedSessionCall {
    ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "fresh-open".into(),
            instance: HarnessInstance {
                instance_id: "native".into(),
                plugin_id: "test.start-queue".into(),
                executable: "/not-executed".into(),
                config_namespace: "/fixture".into(),
                auth: HarnessAuthBinding {
                    provider_id: "native".into(),
                    profile: "native".into(),
                    credential_namespace: "/fixture".into(),
                    custody: HarnessAuthCustody::NativeManaged,
                },
            },
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "fresh-open".into(),
                    session_id: session.to_string(),
                    generation: 1,
                    working_directory: directory.to_str().unwrap().into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    }
}

fn fresh_start_journey() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async {
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some("fresh-start".into()),
                daemon_instance_id: Some("fresh-daemon".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let state = Arc::new(start_queue_state(sessions));
        crate::harness::install_canonical_backend(&state).unwrap();
        let client = bcode_session_models::ClientId::new();
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(root.path().into()),
                    ..Default::default()
                }),
            )
            .await;
        let session = SessionId::new();
        let call = fresh_open_call(session, root.path());
        assert!(!queue_eligible(
            &state,
            &ManagedCaller::Client(client),
            &call
        ));
        let first = crate::harness_dispatch::dispatch(
            &state,
            ManagedCaller::Client(client),
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Start,
                &call,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let response = first
            .decode::<bcode_plugin_sdk::managed_session::contract::client::StartEndpoint>()
            .unwrap();
        assert!(matches!(
            response.kind,
            HarnessServiceResponseKind::Prepared { .. }
        ));
        let snapshot = state
            .sessions
            .session_external_harness_state(session)
            .await
            .unwrap()
            .unwrap();
        assert!(
            snapshot.target.is_some(),
            "ordinary Open canonically publishes its prepared target"
        );
        let retry = crate::harness_dispatch::dispatch(
            &state,
            ManagedCaller::Client(client),
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Start,
                &call,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(first.frame, retry.frame);
        assert_eq!(OPENS.load(Ordering::SeqCst), 1);
        assert_eq!(
            QUEUES.load(Ordering::SeqCst),
            0,
            "Open/replay never issues tool authority"
        );
        let target = snapshot.target.unwrap();
        submit_journey(&state, client, session, call, target, root.path().into()).await;
        drop(state);
    })
}

fn submit_journey(
    state: &Arc<ServerState>,
    client: bcode_session_models::ClientId,
    session: SessionId,
    call: ManagedSessionCall,
    target: HarnessSessionTarget,
    working_directory: std::path::PathBuf,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        let mut submit = call;
        submit.harness.request_id = "fresh-submit".into();
        submit.harness.kind = HarnessRequestKind::Submit {
            target,
            submission: HarnessSubmission {
                submission_id: "fresh-submit".into(),
                attempt_id: "fresh-attempt".into(),
                session_id: session.to_string(),
                generation: 1,
                text: "fixture input".into(),
                placement: HarnessPlacement::NextTurn,
            },
        };
        let host = ToolQueueHost::default();
        let caller = ManagedCaller::Client(client);
        let denied = crate::harness_dispatch::dispatch(
            state,
            caller.clone(),
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Followup,
                &submit,
            )
            .unwrap(),
        )
        .await;
        assert!(denied.is_err());
        assert!(
            state
                .sessions
                .read_external_harness_retained_request(session, &submit.harness)
                .await
                .unwrap()
                .is_none(),
            "failed queue binding must precede canonical submission delivery"
        );
        assert!(host.live.lock().await.is_empty());
        assert_eq!(
            QUEUES.load(Ordering::SeqCst),
            2,
            "failed Bind must issue exact Revoke"
        );
        let _ = host.install(state, &caller, &submit).await.unwrap();
        let first_grant = host.live.lock().await.get(&session).unwrap().clone();
        assert!(endpoint_live(&first_grant.endpoint).await);
        delivered_after(
            0,
            || !first_grant.cancellation.is_cancelled(),
            "exclusive plugin lock released before catalog and completion",
        )
        .await;
        let _ = host.install(state, &caller, &submit).await.unwrap();
        assert_eq!(
            host.live.lock().await.get(&session).unwrap().scope,
            first_grant.scope,
            "unchanged authorized Submit reuses the exact grant"
        );

        // Same client/generation is not sufficient: its exact bootstrap has changed.
        state
            .set_client_runtime_context(
                client,
                Some(bcode_ipc::ClientRuntimeContext {
                    working_directory: Some(working_directory),
                    selected_model_id: Some("changed-bootstrap".into()),
                    ..Default::default()
                }),
            )
            .await;
        let _ = host.install(state, &caller, &submit).await.unwrap();
        let replacement = host.live.lock().await.get(&session).unwrap().clone();
        assert_ne!(first_grant.scope.bridge_id, replacement.scope.bridge_id);
        assert!(first_grant.cancellation.is_cancelled());
        assert!(!endpoint_live(&first_grant.endpoint).await);
        assert!(endpoint_live(&replacement.endpoint).await);
        host.revoke_exact(state, &first_grant.scope).await;
        assert!(
            endpoint_live(&replacement.endpoint).await,
            "stale failed Submit cannot revoke replacement scope"
        );
        host.revoke(state, session).await;
        assert!(replacement.cancellation.is_cancelled());
        assert!(!endpoint_live(&replacement.endpoint).await);
        assert!(host.live.lock().await.is_empty());
        failed_queue_journey(state, &host, &caller, &submit).await;
        cancelled_bind_journey(Arc::clone(state), session).await;
        production_submit_journey(
            Arc::clone(state),
            caller.clone(),
            serde_json::from_value(serde_json::to_value(&submit).unwrap()).unwrap(),
        )
        .await;
        Box::pin(confirmed_grant_journey(state, &caller, &submit)).await;
    })
}

fn confirmation_page(
    session: SessionId,
    prepared: HarnessPreparedSession,
) -> HarnessObservationPage {
    let status = HarnessExecutionStatus {
        connectivity: HarnessConnectivity::Connected,
        activity: HarnessActivity::Running,
        attention: HarnessAttention::None,
        continuation: HarnessContinuation::Available,
        completeness: HarnessCompleteness::Complete,
    };
    let binding = HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: session.to_string(),
        instance_id: prepared.instance_id,
        generation: prepared.generation,
        native_version: prepared.native_version,
        native_session_id: prepared.requested_native_session_id.unwrap(),
    };
    HarnessObservationPage {
        live: Vec::new(),
        approval_inputs: Vec::new(),
        native_calls: Vec::new(),
        retention: None,
        hydration_requests: vec![],
        inventory_page: None,
        observations: vec![HarnessObservation {
            observation_id: "fixture-confirmation".into(),
            session_id: session.to_string(),
            generation: prepared.generation,
            native_correlations: vec![],
            completeness: HarnessCompleteness::Complete,
            kind: HarnessObservationKind::BindingConfirmed {
                open_id: prepared.open_id,
                binding,
            },
        }],
        next_after: Some("fixture-confirmation".into()),
        completeness: HarnessCompleteness::Complete,
        status,
    }
}

fn check_observation_authority(
    before: &bcode_session_models::external_harness::ExternalHarnessState,
    after: &bcode_session_models::external_harness::ExternalHarnessState,
) {
    let validate = super::super::CanonicalHarnessStore::validate_owner_observation;
    assert_ne!(before.observation_after, after.observation_after);
    validate(before, after).unwrap();
    let mut progressed = after.clone();
    progressed.observation_after = Some("later-observation-cursor".into());
    validate(after, &progressed).unwrap();
    progressed.owner.generation += 1;
    assert!(validate(after, &progressed).is_err());
    let mut replaced = after.clone();
    if let Some(HarnessSessionTarget::Confirmed { session: binding }) = &mut replaced.target {
        binding.native_session_id = "replacement-native-session".into();
        replaced.binding = Some(binding.clone());
    }
    assert!(validate(after, &replaced).is_err());
    let mut reconfigured = after.clone();
    reconfigured.instance.config_namespace = "/replacement/config".into();
    assert!(validate(after, &reconfigured).is_err());
}

fn confirmation_and_tool_page(
    session: SessionId,
    prepared: HarnessPreparedSession,
    generation: u64,
) -> HarnessObservationPage {
    let mut page = confirmation_page(session, prepared);
    page.observations.push(HarnessObservation {
        observation_id: "fixture-native-file-tool".into(),
        session_id: session.to_string(),
        generation,
        native_correlations: vec![],
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Tool {
            input_json: None,
            native_tool_id: "native-file-tool".into(),
            name: "mcp__bcode-tools__filesystem_read".into(),
            status: "observed".into(),
        },
    });
    page.next_after = Some("fixture-native-file-tool".into());
    page
}

async fn confirmed_grant_journey(
    state: &Arc<ServerState>,
    caller: &ManagedCaller,
    submit: &ManagedSessionCall,
) {
    use crate::harness_dispatch::ManagedSessionAdmission;
    let copy = serde_json::from_value(serde_json::to_value(submit).unwrap()).unwrap();
    let cancellation = Arc::new(TurnCancelState::default());
    let (endpoint, driver) = ManagedToolBridge::issue(
        Arc::clone(state),
        caller.clone(),
        copy,
        admitted_ceiling(state, caller, submit, false)
            .await
            .unwrap(),
        Arc::clone(&cancellation),
    )
    .await
    .unwrap();
    let driver = tokio::spawn(Box::new(driver).serve());
    let session = submit.session_id.unwrap();
    let selected = state
        .sessions
        .session_external_harness_state(session.into())
        .await
        .unwrap()
        .unwrap();
    let before_confirmation = selected.clone();
    let Some(HarnessSessionTarget::Prepared { session: prepared }) = selected.target else {
        panic!("fresh Open must still be prepared");
    };
    let page = confirmation_and_tool_page(session.into(), prepared, selected.owner.generation);
    state
        .sessions
        .commit_external_harness_page(
            &selected.owner,
            selected.observation_after.as_deref(),
            &page,
            Vec::new(),
        )
        .await
        .unwrap();
    let after_confirmation = state
        .sessions
        .session_external_harness_state(session.into())
        .await
        .unwrap()
        .unwrap();
    check_observation_authority(&before_confirmation, &after_confirmation);
    let admission = super::super::CanonicalManagedAdmission::new(
        super::super::CanonicalHarnessStore::new(state),
    );
    assert!(
        admission.existing(caller, submit).await.is_err(),
        "fresh dispatch must not adopt a historical target"
    );
    drop(admission);
    assert!(
        endpoint_live(&endpoint).await,
        "same-open confirmation must not revoke retained authority"
    );
    let response = endpoint
        .request(ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: "after-confirmation-catalog".into(),
            operation: ManagedToolOperation::Catalog {
                after: None,
                limit: 16,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        response.outcome,
        ManagedToolOutcome::Catalog { .. }
    ));
    assert_eq!(
        super::super::CanonicalHarnessStore::new(state)
            .current_owner(session.into())
            .await
            .unwrap()
            .generation,
        selected.owner.generation,
        "native confirmation page and catalog delivery must preserve readable ownership"
    );
    assert!(!cancellation.is_cancelled());
    let completed = COMPLETIONS.load(Ordering::SeqCst);
    CONFIRMED_CATALOG.store(true, Ordering::SeqCst);
    delivered_after(
        completed,
        || state.has_live_tool_queue(session.into()),
        "production Submit pump must survive confirmation and deliver queued catalog",
    )
    .await;
    cancellation.close();
    assert!(!endpoint_live(&endpoint).await);
    driver.await.unwrap();
    state.shutdown_requested.store(true, Ordering::SeqCst);
}

async fn failed_queue_journey(
    state: &Arc<ServerState>,
    host: &ToolQueueHost,
    caller: &ManagedCaller,
    submit: &ManagedSessionCall,
) {
    let session = SessionId::from(submit.session_id.unwrap());
    let failed_scope = host.install(state, caller, submit).await.unwrap().unwrap();
    let failed = host.live.lock().await.get(&session).unwrap().clone();
    assert_eq!(failed.scope, failed_scope);
    FAIL_DRAIN.store(true, Ordering::SeqCst);
    tokio::time::timeout(HANG, failed.cancellation.cancelled())
        .await
        .expect("queue transport rejection must close grant admission");
    assert!(!endpoint_live(&failed.endpoint).await);
    let _ = host.install(state, caller, submit).await.unwrap();
    let last = host.live.lock().await.get(&session).unwrap().clone();
    assert_ne!(failed.scope.bridge_id, last.scope.bridge_id);
    host.shutdown().await;
    assert!(last.cancellation.is_cancelled());
    assert!(!endpoint_live(&last.endpoint).await);
    assert!(host.live.lock().await.is_empty());
    tokio::time::timeout(HANG, async {
        loop {
            if queue_call(
                state,
                "test.start-queue",
                &ManagedToolQueueRequest::Drain {
                    scope: last.scope.clone(),
                    wait_millis: 0,
                },
            )
            .await
            .unwrap()
                == ManagedToolQueueResponse::Rejected
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("shutdown must revoke native scope before new binding");
}

fn production_submit_journey(
    state: Arc<ServerState>,
    caller: ManagedCaller,
    submit: ManagedSessionCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        let first = crate::harness_dispatch::dispatch(
            &state,
            caller.clone(),
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Followup,
                &submit,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let mut inspection: ManagedSessionCall =
            serde_json::from_value(serde_json::to_value(&submit).unwrap()).unwrap();
        inspection.harness.request_id = "failed-concurrent-inspect".into();
        inspection.harness.kind = HarnessRequestKind::Inspect;
        FAIL_INSPECT.store(true, Ordering::SeqCst);
        let failed = crate::harness_dispatch::dispatch(
            &state,
            caller.clone(),
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Inspect,
                &inspection,
            )
            .unwrap(),
        )
        .await;
        assert!(failed.is_err());
        let completed = COMPLETIONS.load(Ordering::SeqCst);
        CONFIRMED_CATALOG.store(true, Ordering::SeqCst);
        delivered_after(
            completed,
            || state.has_live_tool_queue(submit.session_id.unwrap().into()),
            "failed Inspect must not revoke the admitted Submit queue",
        )
        .await;
        let binds = BINDS.load(Ordering::SeqCst);
        let retry = crate::harness_dispatch::dispatch(
            &state,
            caller,
            bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Followup,
                &submit,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(first.frame, retry.frame);
        assert_eq!(SUBMITS.load(Ordering::SeqCst), 1);
        assert_eq!(
            BINDS.load(Ordering::SeqCst),
            binds,
            "retained response must not bind a queue"
        );
    })
}

fn cancelled_bind_journey(
    state: Arc<ServerState>,
    session: SessionId,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        // Cancellation while an acknowledged native Bind has not been adopted must revoke
        // that exact scope. This tests cleanup without replaying any lifecycle mutation.
        let scope = ManagedToolQueueScope {
            session_id: session.to_string(),
            generation: 1,
            bridge_id: "cancelled-install".into(),
        };
        let cancellation = Arc::new(TurnCancelState::default());
        let (ready, bound) = tokio::sync::oneshot::channel();
        let binding = PendingBind {
            state: Arc::downgrade(&state),
            plugin: "test.start-queue".into(),
            scope: Some(scope.clone()),
            cancellation: Arc::clone(&cancellation),
        };
        let task_state = Arc::clone(&state);
        let task_scope = scope.clone();
        let task = tokio::spawn(async move {
            let _binding = binding;
            assert_eq!(
                queue_call(
                    &task_state,
                    "test.start-queue",
                    &ManagedToolQueueRequest::Bind { scope: task_scope }
                )
                .await
                .unwrap(),
                ManagedToolQueueResponse::Bound
            );
            let _ = ready.send(());
            std::future::pending::<()>().await;
        });
        bound.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(cancellation.is_cancelled());
        tokio::time::timeout(HANG, async {
            loop {
                if queue_call(
                    &state,
                    "test.start-queue",
                    &ManagedToolQueueRequest::Drain {
                        scope: scope.clone(),
                        wait_millis: 0,
                    },
                )
                .await
                .unwrap()
                    == ManagedToolQueueResponse::Rejected
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled install must revoke native scope");
    })
}

const BYPASS_QUEUE_MANIFEST: &str = r#"
id = "test.bypass-queue"
name = "Bypass queue fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Native lifecycle"
[[services]]
class = "service"
interface_id = "harness-tool-queue/v1"
name = "Host queue"
[managed_tools]
bridge_tool_prefix = "mcp__bcode-tools__"
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-bypass-queue-fixture"
"#;

#[derive(Default)]
struct BypassQueuePlugin {
    scope: std::sync::Mutex<Option<ManagedToolQueueScope>>,
}

impl Plugin for BypassQueuePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>()
            .provide::<dyn tool_queue_contract::v1::HarnessToolQueue>();
    }
}
harness_provider!(BypassQueuePlugin, serve);
tool_queue_provider!(BypassQueuePlugin, serve_queue);

impl BypassQueuePlugin {
    fn serve_queue(
        &self,
        _cx: &Call,
        operation: &str,
        request: ManagedToolQueueRequest,
    ) -> impl Future<Output = author::Result<ManagedToolQueueResponse>> + Send + use<> {
        assert_eq!(request.operation(), operation);
        let mut bound = self.scope.lock().unwrap();
        let response = match request {
            ManagedToolQueueRequest::Bind { scope } => {
                *bound = Some(scope);
                ManagedToolQueueResponse::Bound
            }
            ManagedToolQueueRequest::Revoke { scope } => {
                if bound.as_ref() == Some(&scope) {
                    *bound = None;
                }
                ManagedToolQueueResponse::Revoked
            }
            ManagedToolQueueRequest::Drain { scope, .. } => {
                if bound.as_ref() == Some(&scope) {
                    ManagedToolQueueResponse::Requests { requests: vec![] }
                } else {
                    ManagedToolQueueResponse::Rejected
                }
            }
            ManagedToolQueueRequest::Complete { .. } => ManagedToolQueueResponse::Completed,
        };
        drop(bound);
        std::future::ready(Ok(response))
    }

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
        std::future::ready(Ok(Self::answer(operation, request)))
    }

    fn answer(operation: HarnessOperation, request: HarnessRequest) -> HarnessServiceResponse {
        assert_eq!(request.kind.operation(), operation);
        let kind = match &request.kind {
            HarnessRequestKind::Inspect => HarnessServiceResponseKind::Inspection {
                response: HarnessInspection {
                    native_version: "fixture".into(),
                    executable_identity: request.instance.executable.clone(),
                    config_namespace: request.instance.config_namespace.clone(),
                    capabilities: capabilities(),
                },
            },
            HarnessRequestKind::Open { request: open } => {
                assert!(
                    !open.bridged_tools.is_empty(),
                    "queue-capable harness must receive pre-open bridged tool advertisements"
                );
                HarnessServiceResponseKind::Prepared {
                    response: HarnessPreparedSession {
                        open_id: open.open_id.clone(),
                        session_id: open.session_id.clone(),
                        instance_id: request.instance.instance_id.clone(),
                        generation: open.generation,
                        native_version: "fixture".into(),
                        requested_native_session_id: Some(open.session_id.clone()),
                    },
                }
            }
            HarnessRequestKind::Submit { submission, .. } => HarnessServiceResponseKind::Receipt {
                response: HarnessReceipt {
                    submission_id: submission.submission_id.clone(),
                    attempt_id: submission.attempt_id.clone(),
                    session_id: submission.session_id.clone(),
                    generation: submission.generation,
                    state: HarnessDeliveryState::NativeAccepted,
                    native_request_id: Some("req".into()),
                },
            },
            HarnessRequestKind::Close { request: control } => {
                HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                }
            }
            _ => panic!("unexpected operation"),
        };
        HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
            operation,
            kind,
        }
    }
}

fn bypass_queue_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(BYPASS_QUEUE_MANIFEST, || {
        fixture_definition!(
            BypassQueuePlugin,
            BYPASS_QUEUE_MANIFEST,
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
    })
}

/// `harness` provides the native session and queue under the id `test.bypass-queue`.
fn queue_server(
    sessions: bcode_session::SessionManager,
    harness: bcode_plugin::StaticBundledPlugin,
) -> Arc<ServerState> {
    let mut server = crate::tests::test_server_state_with_plugins(
        sessions,
        crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                harness,
                bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                    bcode_default_agents_plugin::plugin_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(
                    include_str!("../../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                    bcode_filesystem_plugin::plugin_definition,
                ),
            ],
        )
        .unwrap(),
    );
    server.daemon_status.build_fingerprint = "bypass-queue".into();
    server.daemon_status.instance_id = "bypass-daemon".into();
    server.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    crate::tests::publish_test_execution_lifetime(&mut server);
    let state = Arc::new(server);
    crate::harness::install_canonical_backend(&state).unwrap();
    state
}

async fn queue_fixture(
    harness: bcode_plugin::StaticBundledPlugin,
) -> (
    tempfile::TempDir,
    Arc<ServerState>,
    bcode_session_models::ClientId,
    SessionId,
    HarnessInstance,
    HarnessSessionTarget,
) {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some("bypass-queue".into()),
            daemon_instance_id: Some("bypass-daemon".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let state = queue_server(sessions, harness);
    let client = bcode_session_models::ClientId::new();
    state
        .set_client_runtime_context(
            client,
            Some(bcode_ipc::ClientRuntimeContext {
                working_directory: Some(root.path().into()),
                ..Default::default()
            }),
        )
        .await;
    let session = SessionId::new();
    let instance = HarnessInstance {
        instance_id: "bypass-native".into(),
        plugin_id: "test.bypass-queue".into(),
        executable: "/not-executed".into(),
        config_namespace: "/fixture".into(),
        auth: HarnessAuthBinding {
            provider_id: "native".into(),
            profile: "native".into(),
            credential_namespace: "/fixture".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    };
    let open_call = ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "open-1".into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "open-1".into(),
                    session_id: session.to_string(),
                    generation: 1,
                    working_directory: root.path().to_str().unwrap().into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    };
    // Open receives non-empty bridged_tools (asserted inside BypassQueuePlugin).
    crate::harness_dispatch::dispatch(
        &state,
        ManagedCaller::Client(client),
        bcode_ipc::ManagedSessionRequest::call(
            bcode_plugin_sdk::managed_session::CallOperation::Start,
            &open_call,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(!state.has_live_tool_queue(session));
    let target = state
        .sessions
        .session_external_harness_state(session)
        .await
        .unwrap()
        .unwrap()
        .target
        .unwrap();
    (root, state, client, session, instance, target)
}

#[tokio::test]
async fn queue_bypass_widens_only_at_next_submit_and_narrows_immediately_on_step_out() {
    let (_root, state, client, session, instance, target) =
        Box::pin(queue_fixture(bypass_queue_plugin())).await;
    let submit_call = |id: &str| ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: id.into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Submit {
                target: target.clone(),
                submission: HarnessSubmission {
                    submission_id: id.into(),
                    attempt_id: format!("{id}-attempt"),
                    session_id: session.to_string(),
                    generation: 1,
                    text: "hello".into(),
                    placement: HarnessPlacement::NextTurn,
                },
            },
        },
    };

    let host = ToolQueueHost::default();
    let caller = ManagedCaller::Client(client);

    // 1. First Submit under Enforce installs an Enforce queue.
    let scope_enforce = host
        .install(&state, &caller, &submit_call("sub-1"))
        .await
        .unwrap()
        .expect("enforce queue installed");
    assert!(host.has_live_queue(session));
    assert_eq!(
        host.live
            .lock()
            .await
            .get(&session)
            .unwrap()
            .ceiling
            .permission_mode,
        TurnPermissionMode::Enforce
    );

    // 2. Stepping INTO Bypass does NOT widen the running Enforce queue mid-turn.
    crate::permission_mode::set(&state, session, TurnPermissionMode::Bypass).await;
    assert_eq!(
        host.live
            .lock()
            .await
            .get(&session)
            .unwrap()
            .ceiling
            .permission_mode,
        TurnPermissionMode::Enforce
    );

    // 3. Next Submit while in Bypass replaces the Enforce queue with a Bypass queue.
    let scope_bypass = host
        .install(&state, &caller, &submit_call("sub-2"))
        .await
        .unwrap()
        .expect("bypass queue installed");
    assert_ne!(scope_bypass.bridge_id, scope_enforce.bridge_id);
    assert_eq!(
        host.live
            .lock()
            .await
            .get(&session)
            .unwrap()
            .ceiling
            .permission_mode,
        TurnPermissionMode::Bypass
    );

    // 4. Revoking bypass marks the live queue's cancellation immediately without closing it.
    host.revoke_bypass(session);
    let revoked_entry = Arc::clone(host.live.lock().await.get(&session).unwrap());
    assert!(revoked_entry.cancellation.bypass_revoked());
    assert!(!revoked_entry.cancellation.is_cancelled());

    // 5. Even if session is still in Bypass, a revoked Bypass queue is NOT reused on next Submit.
    let scope_fresh_bypass = host
        .install(&state, &caller, &submit_call("sub-3"))
        .await
        .unwrap()
        .expect("fresh bypass queue installed");
    drop(state);
    assert_ne!(scope_fresh_bypass.bridge_id, scope_bypass.bridge_id);
    let fresh_entry = Arc::clone(host.live.lock().await.get(&session).unwrap());
    assert!(!fresh_entry.cancellation.bypass_revoked());

    host.shutdown().await;
    assert!(!host.has_live_queue(session));
}

/// A managed child of a Bcode parent session, opened by a client, ready for tool grants.
async fn delegated_queue_fixture(
    harness: bcode_plugin::StaticBundledPlugin,
) -> (
    tempfile::TempDir,
    Arc<ServerState>,
    SessionId,
    SessionId,
    HarnessInstance,
    HarnessSessionTarget,
) {
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some("bypass-queue".into()),
            daemon_instance_id: Some("bypass-daemon".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let state = queue_server(sessions, harness);
    let parent = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let instance = HarnessInstance {
        instance_id: "bypass-native".into(),
        plugin_id: "test.bypass-queue".into(),
        executable: "/not-executed".into(),
        config_namespace: "/fixture".into(),
        auth: HarnessAuthBinding {
            provider_id: "native".into(),
            profile: "native".into(),
            credential_namespace: "/fixture".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    };
    let (child, target) = open_managed_child(&state, root.path(), parent, &instance).await;
    (root, state, parent, child, instance, target)
}

/// Open a managed child of `parent` as a client does.
async fn open_managed_child(
    state: &Arc<ServerState>,
    directory: &std::path::Path,
    parent: SessionId,
    instance: &HarnessInstance,
) -> (SessionId, HarnessSessionTarget) {
    let client = bcode_session_models::ClientId::new();
    state
        .set_client_runtime_context(
            client,
            Some(bcode_ipc::ClientRuntimeContext {
                working_directory: Some(directory.into()),
                ..Default::default()
            }),
        )
        .await;
    let child = SessionId::new();
    let open_id = format!("open-{child}");
    let open_call = ManagedSessionCall {
        session_id: Some(child.into()),
        parent_session_id: Some(parent.to_string()),
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: open_id.clone(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: open_id.clone(),
                    session_id: child.to_string(),
                    generation: 1,
                    working_directory: directory.to_str().unwrap().into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    };
    crate::harness_dispatch::dispatch(
        state,
        ManagedCaller::Client(client),
        bcode_ipc::ManagedSessionRequest::call(
            bcode_plugin_sdk::managed_session::CallOperation::Start,
            &open_call,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let target = state
        .sessions
        .session_external_harness_state(child)
        .await
        .unwrap()
        .unwrap()
        .target
        .unwrap();
    (child, target)
}

/// Make `session`'s current Bcode turn one admitted with `mode`, as a delegating parent's.
async fn install_parent_turn(state: &ServerState, session: SessionId, mode: TurnPermissionMode) {
    let execution = TurnExecutionOptions {
        permission_mode: mode,
        ..TurnExecutionOptions::default()
    };
    install_turn(state, session, execution).await;
}

/// Make `session`'s current Bcode turn one with these options.
pub(in crate::harness) async fn install_turn(
    state: &ServerState,
    session: SessionId,
    execution: TurnExecutionOptions,
) {
    let (followup_commands, _) = tokio::sync::mpsc::channel(1);
    let (steering_commands, _) = tokio::sync::mpsc::channel(1);
    let (cancel_commands, _) = tokio::sync::mpsc::channel(1);
    state.session_runtimes.lock().await.insert(
        session,
        crate::SessionRuntimeHandle {
            followup_commands,
            steering_commands,
            cancel_commands,
            queued_followups: Arc::new(crate::activity_changes::ActivityCounter::new(0)),
            queued_steering: Arc::new(crate::activity_changes::ActivityCounter::new(0)),
            phase: Arc::new(crate::activity_changes::ActivityMutex::new(
                crate::SessionRuntimePhase::ProviderActive,
            )),
            current_turn: Arc::new(tokio::sync::Mutex::new(Some(crate::RuntimeCurrentTurn {
                interaction_route: None,
                kind: crate::RuntimeOperationKind::ModelTurn,
                client_id: bcode_session_models::ClientId::new(),
                turn_id: "parent-turn".into(),
                cancel_state: Arc::new(TurnCancelState::default()),
                model: None,
                agent_profile: Some("build".into()),
                execution: Some(execution),
                selection: None,
                admitted_account: None,
            }))),
        },
    );
}

#[tokio::test]
async fn parent_tool_calls_give_children_inherited_tool_grants_that_outlive_the_call() {
    let (root, state, parent, child, instance, target) =
        Box::pin(delegated_queue_fixture(bypass_queue_plugin())).await;
    let submit_call = |id: &str| ManagedSessionCall {
        session_id: Some(child.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: id.into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Submit {
                target: target.clone(),
                submission: HarnessSubmission {
                    submission_id: id.into(),
                    attempt_id: format!("{id}-attempt"),
                    session_id: child.to_string(),
                    generation: 1,
                    text: "delegated work".into(),
                    placement: HarnessPlacement::NextTurn,
                },
            },
        },
    };
    let invocation = |session_id| ManagedCaller::Invocation {
        session_id,
        plugin_id: "bcode.harness".into(),
        invocation_id: "delegate-call".into(),
    };
    let host = ToolQueueHost::default();
    let live = |host: &ToolQueueHost| {
        host.live
            .try_lock()
            .unwrap()
            .get(&child)
            .map(|entry| (entry.principal.clone(), entry.ceiling.permission_mode))
            .unwrap()
    };

    // The parent's tool call installs a grant under the parent's delegating authority; it is
    // not tied to the (no longer active) invocation, so the child keeps its tools afterwards.
    host.install(&state, &invocation(parent), &submit_call("sub-1"))
        .await
        .unwrap()
        .expect("delegated grant installed");
    assert_eq!(
        live(&host),
        (format!("parent:{parent}"), TurnPermissionMode::Enforce)
    );

    // A session stepped into bypass mid-turn does not widen that turn: its child stays enforced.
    crate::permission_mode::set(&state, parent, TurnPermissionMode::Bypass).await;
    install_parent_turn(&state, parent, TurnPermissionMode::Enforce).await;
    host.install(&state, &invocation(parent), &submit_call("sub-2a"))
        .await
        .unwrap()
        .expect("enforced grant installed");
    assert_eq!(live(&host).1, TurnPermissionMode::Enforce);

    // A delegating turn admitted in bypass hands its children bypass at their next submission.
    install_parent_turn(&state, parent, TurnPermissionMode::Bypass).await;
    host.install(&state, &invocation(parent), &submit_call("sub-2"))
        .await
        .unwrap()
        .expect("inherited bypass grant installed");
    assert_eq!(live(&host).1, TurnPermissionMode::Bypass);
    assert_eq!(
        crate::permission_mode::current(&state, child),
        TurnPermissionMode::Bypass
    );

    // Stepping the parent out of bypass steps the inheriting child out with it.
    crate::permission_mode::set(&state, parent, TurnPermissionMode::Enforce).await;
    assert_eq!(
        crate::permission_mode::current(&state, child),
        TurnPermissionMode::Enforce
    );

    // An unrelated session's tool call gets no authority over the child.
    let stranger = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    assert!(
        host.install(&state, &invocation(stranger), &submit_call("sub-3"))
            .await
            .is_err()
    );
    // A tool call addressing its own session is not delegation.
    assert_eq!(
        grant_caller(&invocation(child), &submit_call("sub-4")).map(|_| ()),
        None
    );
    drop(state);
    host.shutdown().await;
}

/// A busy computer does not take the tools of an agent away in the middle of its turn.
#[tokio::test(start_paused = true)]
async fn an_endpoint_that_does_not_answer_in_time_has_not_lost_its_grant() {
    let (silent, held) = ManagedToolEndpoint::silent();
    assert_eq!(probe(&silent).await, None);
    drop(held);
    assert_eq!(probe(&silent).await, Some(false));
}

/// An agent that starts an agent that starts an agent: the last one has no more authority than
/// each of those above it, also when one of them leaves permission bypass on the way.
#[tokio::test]
async fn bypass_reaches_a_grandchild_only_while_everyone_above_it_has_it() {
    let (root, state, first, second, instance, second_target) =
        Box::pin(delegated_queue_fixture(bypass_queue_plugin())).await;
    let (third, third_target) =
        Box::pin(open_managed_child(&state, root.path(), second, &instance)).await;
    let host = ToolQueueHost::default();
    let mut submissions = 0;
    // What the grant of `child` runs with after a tool call of `parent` submitted to it.
    let mut submit = async |parent, child: SessionId, target: &HarnessSessionTarget| {
        submissions += 1;
        let id = format!("submission-{submissions}");
        let caller = ManagedCaller::Invocation {
            session_id: parent,
            plugin_id: "bcode.harness".into(),
            invocation_id: id.clone(),
        };
        let call = ManagedSessionCall {
            session_id: Some(child.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: id.clone(),
                instance: instance.clone(),
                kind: HarnessRequestKind::Submit {
                    target: target.clone(),
                    submission: HarnessSubmission {
                        submission_id: id.clone(),
                        attempt_id: format!("{id}-attempt"),
                        session_id: child.to_string(),
                        generation: 1,
                        text: "delegated work".into(),
                        placement: HarnessPlacement::NextTurn,
                    },
                },
            },
        };
        host.install(&state, &caller, &call)
            .await
            .unwrap()
            .expect("delegated grant installed");
        host.live.lock().await[&child].ceiling.permission_mode
    };
    let modes = || [second, third].map(|session| crate::permission_mode::current(&state, session));
    let (bypass, enforce) = (TurnPermissionMode::Bypass, TurnPermissionMode::Enforce);

    for leaving in [first, second] {
        crate::permission_mode::set(&state, first, bypass).await;
        install_parent_turn(&state, first, bypass).await;
        assert_eq!(submit(first, second, &second_target).await, bypass);
        assert_eq!(submit(second, third, &third_target).await, bypass);
        assert_eq!(modes(), [bypass, bypass]);
        // Whoever leaves takes everyone below along at once, and for what they start next.
        crate::permission_mode::set(&state, leaving, enforce).await;
        assert_eq!(modes(), [enforce, enforce]);
        assert_eq!(submit(second, third, &third_target).await, enforce);
        assert_eq!(modes(), [enforce, enforce]);
    }
    drop(state);
    host.shutdown().await;
}

#[tokio::test]
async fn parent_tool_calls_opening_children_advertise_bridged_tools() {
    let (root, state, parent, child, instance, _target) =
        Box::pin(delegated_queue_fixture(bypass_queue_plugin())).await;
    let invocation = |session_id| ManagedCaller::Invocation {
        session_id,
        plugin_id: "bcode.harness".into(),
        invocation_id: "delegate-call".into(),
    };
    let resume = ManagedSessionCall {
        session_id: Some(child.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "resume-child".into(),
            instance,
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "resume-child".into(),
                    session_id: child.to_string(),
                    generation: 1,
                    working_directory: root.path().to_str().unwrap().into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        },
    };
    let advertised = super::super::tool_invocation::build_bridged_tool_advertisements(
        &state,
        &invocation(parent),
        &resume,
    )
    .await;
    assert_ne!(advertised.len(), 0);
    let own = super::super::tool_invocation::build_bridged_tool_advertisements(
        &state,
        &invocation(child),
        &resume,
    )
    .await;
    assert_eq!(own.len(), 0);
    drop(state);
}

#[tokio::test]
async fn a_parent_tool_call_submitting_to_its_child_installs_the_childs_tool_grant() {
    let (_root, state, parent, child, instance, target) =
        Box::pin(delegated_queue_fixture(bypass_queue_plugin())).await;
    let _registration = crate::ActivePluginInvocationRegistration::register(
        Arc::clone(&state.active_plugin_invocations),
        Arc::clone(&state.active_artifacts),
        parent,
        "delegate-call",
        crate::ActivePluginInvocation {
            producer_plugin_id: "test.bypass-queue".into(),
            inputs: tokio::sync::mpsc::channel(1).0,
        },
        None,
    )
    .unwrap();
    let submit = ManagedSessionCall {
        session_id: Some(child.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "delegated-first-turn".into(),
            instance,
            kind: HarnessRequestKind::Submit {
                target,
                submission: HarnessSubmission {
                    submission_id: "delegated-first-turn".into(),
                    attempt_id: "delegated-first-turn-attempt".into(),
                    session_id: child.to_string(),
                    generation: 1,
                    text: "delegated work".into(),
                    placement: HarnessPlacement::NextTurn,
                },
            },
        },
    };
    let resolution = crate::harness_dispatch::invocation(
        &state,
        ManagedCaller::Invocation {
            session_id: parent,
            plugin_id: "test.bypass-queue".into(),
            invocation_id: "delegate-call".into(),
        },
        &bcode_plugin_sdk::NestedCall::new::<
            bcode_plugin_sdk::managed_session::contract::client::FollowupEndpoint,
        >(
            &bcode_plugin_sdk::managed_session::contract::client::FollowupRequest { call: submit }
        )
        .unwrap(),
    )
    .await;
    assert!(
        matches!(
            resolution,
            bcode_plugin_sdk::ServiceOutcome::Responded { .. }
        ),
        "{resolution:?}"
    );
    assert!(state.has_live_tool_queue(child));
    drop(state);
}
