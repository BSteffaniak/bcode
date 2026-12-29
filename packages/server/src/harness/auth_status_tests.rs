//! Real client/host readiness routing without native execution or login authority.
use super::*;
use bcode_harness_models::*;
use bcode_plugin_sdk::harness_provider;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const MANIFEST: &str = r#"
id = "test.status-only"
name = "Status-only auth fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Status-only native harness"
[concurrency]
type = "exclusive"
[runtime]
type = "native"
abi_version = 5
library = "unused-status-fixture"
"#;
/// The configuration of an agent whose user is not signed in.
const SIGNED_OUT: &str = "/native/signed-out";
static STATUS_CALLS: AtomicUsize = AtomicUsize::new(0);
static MUTATION_CALLS: AtomicUsize = AtomicUsize::new(0);
#[derive(Default)]
struct StatusOnly;
impl Plugin for StatusOnly {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>();
    }
}
harness_provider!(StatusOnly, serve);

impl StatusOnly {
    #[expect(
        clippy::unused_self,
        reason = "the provider macro calls it as a method"
    )]
    fn serve(
        &self,
        _cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> impl Future<Output = author::Result<HarnessServiceResponse>> + Send {
        assert_eq!(request.kind.operation(), operation);
        let kind = if matches!(
            request.kind,
            HarnessRequestKind::AuthStatus { verify: false }
        ) {
            STATUS_CALLS.fetch_add(1, Ordering::SeqCst);
            HarnessServiceResponseKind::AuthStatus {
                response: bcode_provider_auth_models::managed::ManagedAuthStatus {
                    namespace: bcode_provider_auth_models::managed::AuthNamespace {
                        plugin_id: request.instance.plugin_id.clone(),
                        credential_namespace: request.instance.auth.credential_namespace.clone(),
                    },
                    custody: request.instance.auth.custody,
                    readiness: if request.instance.config_namespace == SIGNED_OUT {
                        bcode_provider_auth_models::managed::AuthReadiness::LoginRequired
                    } else {
                        bcode_provider_auth_models::managed::AuthReadiness::Ready
                    },
                },
                admission: None,
            }
        } else {
            MUTATION_CALLS.fetch_add(1, Ordering::SeqCst);
            HarnessServiceResponseKind::Failure {
                response: HarnessFailure::Unsupported,
            }
        };
        std::future::ready(Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
            operation,
            kind,
        }))
    }
}

/// Capabilities retained before a correction; status must reinspect the enabled plugin.
fn retained_capabilities() -> HarnessCapabilities {
    let capability = HarnessCapability {
        support: HarnessSupportLevel::Unsupported,
        constraints: vec![
            "Retained pre-correction capability; status must reinspect the enabled plugin".into(),
        ],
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

fn instance() -> HarnessInstance {
    HarnessInstance {
        instance_id: "primary".into(),
        plugin_id: "test.status-only".into(),
        executable: "/not-executed".into(),
        config_namespace: "/native/config".into(),
        auth: HarnessAuthBinding {
            provider_id: "native".into(),
            profile: "native".into(),
            credential_namespace: "/native/config".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn state_with_the_agent(sessions: bcode_session::SessionManager) -> Arc<crate::ServerState> {
    let bundle = bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
        fixture_definition!(
            StatusOnly,
            MANIFEST,
            [(
                bcode_harness_models::contract::SERVICE_DESCRIPTOR,
                bcode_harness_models::bpdl::SERVICE_PACKAGES
            )]
        )
    });
    let plugins =
        crate::tests::load_test_plugins(&bcode_plugin::PluginSelection::all_enabled(), &[bundle])
            .unwrap();
    let mut state = crate::tests::test_server_state_with_plugins(sessions, plugins);
    // A window has the configuration of the daemon.
    state.startup_plugin_selection = bcode_config::plugin_selection_with_default_plugin_ids(
        &state.startup_config,
        &state.default_plugin_ids,
    );
    Arc::new(state)
}

#[tokio::test]
async fn an_agent_is_signed_out_only_when_it_says_so_of_its_own_sign_in() {
    let root = tempfile::tempdir().unwrap();
    let (sessions, _) = Box::pin(retained_status_fixture(root.path())).await;
    let agent = crate::harness::HarnessPluginTransport::new(state_with_the_agent(sessions));
    let ready = instance();
    let mut signed_out = instance();
    signed_out.config_namespace = SIGNED_OUT.into();
    let mut kept_by_bcode = signed_out.clone();
    kept_by_bcode.auth.custody = HarnessAuthCustody::VaultManaged;
    let mut unknown = signed_out.clone();
    unknown.plugin_id = "test.missing".into();
    let mut told = Vec::new();
    for instance in [&ready, &signed_out, &kept_by_bcode, &unknown] {
        told.push(agent.is_signed_out(instance).await);
    }
    drop(agent);
    assert_eq!(
        told,
        [false, true, false, false],
        "nobody can tell the last"
    );
}

/// A session whose agent is to be opened, but is not yet.
pub(super) struct OpeningFixture {
    pub(super) sessions: bcode_session::SessionManager,
    pub(super) session_id: bcode_session_models::SessionId,
    owner: bcode_session_models::external_harness::ExternalHarnessOwner,
    open: HarnessRequest,
}

impl OpeningFixture {
    pub(super) async fn new(root: &std::path::Path) -> Self {
        let sessions = bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
            root,
            bcode_metrics::MetricsRegistry::disabled(),
            bcode_session::lease::SessionLeaseOwnerContext {
                build_fingerprint: Some("status-fixture-artifact".into()),
                daemon_instance_id: Some("prior-owner".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let session = sessions
            .create_session(None, root.to_path_buf())
            .await
            .unwrap();
        let owner = bcode_session_models::external_harness::ExternalHarnessOwner {
            session_id: session.id,
            generation: 1,
            artifact_id: "status-fixture-artifact".into(),
            daemon_id: "prior-owner".into(),
        };
        let open = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "fixture-open".into(),
            instance: instance(),
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    context: None,
                    open_id: "fixture-open".into(),
                    session_id: session.id.to_string(),
                    generation: 1,
                    working_directory: root.to_str().unwrap().into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                },
            },
        };
        sessions
            .prepare_external_harness_open(&owner, &open, retained_capabilities(), None)
            .await
            .unwrap();
        Self {
            sessions,
            session_id: session.id,
            owner,
            open,
        }
    }

    /// The agent is there.
    pub(super) async fn opened(&self, sessions: &bcode_session::SessionManager) {
        sessions
            .claim_external_harness_request(&self.owner, &self.open)
            .await
            .unwrap();
        sessions
            .complete_external_harness_request(
                &self.owner,
                &self.open,
                &HarnessServiceResponse {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: self.open.request_id.clone(),
                    operation: HarnessOperation::Open,
                    kind: HarnessServiceResponseKind::Prepared {
                        response: HarnessPreparedSession {
                            open_id: "fixture-open".into(),
                            session_id: self.session_id.to_string(),
                            instance_id: "primary".into(),
                            generation: 1,
                            native_version: "fixture".into(),
                            requested_native_session_id: None,
                        },
                    },
                },
            )
            .await
            .unwrap();
    }
}

async fn retained_status_fixture(
    root: &std::path::Path,
) -> (
    bcode_session::SessionManager,
    bcode_session_models::SessionId,
) {
    let fixture = OpeningFixture::new(root).await;
    fixture.opened(&fixture.sessions).await;
    (fixture.sessions, fixture.session_id)
}

/// A window of the user in `directory`, and the daemon that serves it.
fn window(
    state: &Arc<crate::ServerState>,
    sockets: &std::path::Path,
    directory: &std::path::Path,
) -> (bcode_client::BcodeClient, tokio::task::JoinHandle<()>) {
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(sockets.join("window.sock"));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
    let serving = Arc::clone(state);
    let server = tokio::spawn(async move {
        loop {
            let stream = listener.accept().await.unwrap();
            tokio::spawn(crate::handle_client(stream, Arc::clone(&serving)));
        }
    });
    let window = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
        bcode_ipc::ClientRuntimeContext {
            working_directory: Some(directory.to_path_buf()),
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&state.startup_config).unwrap(),
            )),
            ..Default::default()
        },
    ));
    (window, server)
}

/// A second window looks while the first one has the agent resumed: "no agent" would have it send
/// the next message to another one.
#[tokio::test]
async fn whoever_comes_while_an_agent_is_opened_waits_for_it() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Box::pin(OpeningFixture::new(root.path())).await;
    let session_id = fixture.session_id;
    let state = state_with_the_agent(fixture.sessions.clone());
    let sockets = crate::tests::test_socket_dir().unwrap();
    let (window, server) = window(&state, sockets.path(), root.path());

    let opening = state.opening_agents.begin(session_id);
    assert!(matches!(
        window.managed_session_binding(session_id).await,
        Err(bcode_client::ClientError::Server { code, .. })
            if code == bcode_plugin_sdk::managed_session::SESSION_STARTING
    ));
    let mut settled = Box::pin(window.settled_managed_session_binding(session_id));
    let early = tokio::time::timeout(std::time::Duration::from_millis(700), &mut settled).await;
    assert!(early.is_err(), "it waits: {early:?}");
    fixture.opened(&state.sessions).await;
    drop(opening);
    let binding = settled.await.unwrap().expect("the agent is there");
    assert_eq!(binding.target.generation(), 1);
    server.abort();
    drop(state);
}

/// An agent that did not come leaves a session without one, which is told at once.
#[tokio::test]
async fn a_session_whose_agent_is_gone_takes_no_message_before_a_model_is_chosen() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Box::pin(OpeningFixture::new(root.path())).await;
    let state = state_with_the_agent(fixture.sessions.clone());
    let session_id = fixture.session_id;
    drop(state.opening_agents.begin(session_id));
    let sockets = crate::tests::test_socket_dir().unwrap();
    let (window, server) = window(&state, sockets.path(), root.path());
    let binding = window.settled_managed_session_binding(session_id).await;
    assert!(matches!(binding, Ok(None)), "{binding:?}");
    let code = |sent: Result<_, bcode_client::ClientError>| match sent {
        Err(bcode_client::ClientError::Server { code, .. }) => code,
        Err(error) => panic!("{error}"),
        Ok(()) => "sent".to_owned(),
    };
    let send = || async {
        let placement = bcode_session_models::PromptPlacement::FollowUp;
        let sent = window.send_user_message(session_id, "go on".into(), placement);
        sent.await.map(drop)
    };
    let opening = state.opening_agents.begin(session_id);
    assert_eq!(
        code(send().await),
        bcode_plugin_sdk::managed_session::SESSION_STARTING
    );
    drop(opening);
    assert_eq!(code(send().await), "session_model_required");
    window
        .set_session_model(session_id, Some("test.provider".into()), "chosen".into())
        .await
        .unwrap();
    assert_eq!(code(send().await), "sent", "the user chose who goes on");
    server.abort();
    drop(state);
}

#[tokio::test]
async fn constrained_status_only_readiness_crosses_real_ipc_without_login_or_submission() {
    let root = tempfile::tempdir().unwrap();
    let (sessions, session_id) = Box::pin(retained_status_fixture(root.path())).await;
    let state = state_with_the_agent(sessions);
    install_canonical_backend(&state).unwrap();
    let sockets = crate::tests::test_socket_dir().unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(sockets.path().join("status.sock"));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
    let serving = Arc::clone(&state);
    let server = tokio::spawn(async move {
        crate::handle_client(listener.accept().await.unwrap(), serving)
            .await
            .unwrap();
    });
    let client = bcode_client::BcodeClient::new(endpoint).with_runtime_context(Some(
        bcode_ipc::ClientRuntimeContext {
            working_directory: Some(root.path().to_path_buf()),
            ..Default::default()
        },
    ));
    let mut connection = client.connect("status-only-preflight").await.unwrap();
    let input = bcode_plugin_sdk::managed_session::ManagedAuthRequest {
        session_id: session_id.into(),
        instance_id: "primary".into(),
    };
    let status_before = STATUS_CALLS.load(Ordering::SeqCst);
    let response = connection
        .managed_session_auth(
            bcode_ipc::ManagedSessionRequest::new::<
                bcode_plugin_sdk::managed_session::contract::client::AuthStatusEndpoint,
            >(
                &bcode_plugin_sdk::managed_session::contract::client::AuthStatusRequest {
                    request: input.clone(),
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let status = response
        .decode::<bcode_plugin_sdk::managed_session::contract::client::AuthStatusEndpoint>()
        .unwrap();
    assert_eq!(
        status.readiness,
        bcode_provider_auth_models::managed::AuthReadiness::Ready
    );
    assert_eq!(status.namespace.credential_namespace, "/native/config");
    assert_eq!(STATUS_CALLS.load(Ordering::SeqCst), status_before + 1);
    // A readable constrained capability does not manufacture method/inactivity proof.
    let denied = connection
        .managed_session_auth(
            bcode_ipc::ManagedSessionRequest::new::<
                bcode_plugin_sdk::managed_session::contract::client::AuthBeginEndpoint,
            >(
                &bcode_plugin_sdk::managed_session::contract::client::AuthBeginRequest {
                    request: input,
                },
            )
            .unwrap(),
        )
        .await;
    assert!(matches!(
        denied,
        Err(bcode_client::ClientError::Server { .. })
    ));
    assert_eq!(MUTATION_CALLS.load(Ordering::SeqCst), 0);
    drop(connection);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    drop(state);
}
