use super::*;
use crate::tests::read_http_request;
use bcode_model::{ProviderAuthContext, ProviderAuthCredential};
use bcode_model_provider_runtime::ProviderRuntime;
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceOutcome};
use bcode_provider_auth::{
    ResolvedAuthProfile, lifecycle::AuthVaultLifecycle, operations::RegisteredAuthProviderOwner,
};
use bcode_provider_auth_models::{
    AuthCredentialUpdateResponse, AuthRefreshBeginResponse, host_contract,
};
use std::io::Write as _;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PLUGIN: &str = "bcode.openai-compatible";
const ROTATED: &str =
    r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#;

fn credentials(name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("access_token".to_owned(), format!("{name}-access")),
        ("refresh_token".to_owned(), format!("{name}-refresh")),
        ("expires_at".to_owned(), "1".to_owned()),
        ("auth_mode".to_owned(), "chatgpt".to_owned()),
    ])
}

/// The host's credential custody with one expired `ChatGPT` account in a real vault.
#[derive(Clone)]
struct Host {
    _root: Arc<tempfile::TempDir>,
    config: bcode_config::BcodeConfig,
    profile: ResolvedAuthProfile,
    calls: Arc<Mutex<Vec<String>>>,
    /// Refuses calls once cancelled, as the host does for a cancelled turn: only a dispatched
    /// attempt can still be committed or abandoned.
    cancellation: ServiceCancellation,
    dispatched: Arc<AtomicBool>,
    backoff: Arc<RefreshBackoff>,
}

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("vault directory");
        let profile = bcode_config::AuthProfileConfig {
            backend: "sshenv".to_owned(),
            provider_id: Some("openai".to_owned()),
            owner_plugin_id: Some(PLUGIN.to_owned()),
            scheme: Some("chatgpt".to_owned()),
            map: BTreeMap::new(),
            settings: BTreeMap::from([
                (
                    "vault".to_owned(),
                    root.path().join("vault").display().to_string(),
                ),
                ("device_seal".to_owned(), "off".to_owned()),
                ("provider".to_owned(), "openai".to_owned()),
            ]),
        };
        let mut config = bcode_config::BcodeConfig::default();
        config
            .auth
            .profiles
            .insert("subscription".to_owned(), profile.clone());
        let host = Self {
            _root: Arc::new(root),
            config,
            profile: ResolvedAuthProfile {
                profile_name: "subscription".to_owned(),
                provider_id: "openai".to_owned(),
                owner_plugin_id: PLUGIN.to_owned(),
                profile,
                source: bcode_provider_auth::AuthProfileSource::Declarative,
            },
            calls: Arc::default(),
            cancellation: ServiceCancellation::default(),
            dispatched: Arc::default(),
            backoff: Arc::default(),
        };
        host.sign_in("old");
        host
    }

    fn with_vault<T>(&self, action: impl FnOnce(&AuthVaultLifecycle<'_>) -> T) -> T {
        let method = crate::openai_browser_auth_method();
        action(
            &AuthVaultLifecycle::new(&self.profile, "openai", PLUGIN, &method).expect("lifecycle"),
        )
    }

    fn sign_in(&self, name: &str) {
        self.with_vault(|vault| vault.replace_owned(credentials(name)))
            .expect("sign in");
    }

    fn read(&self) -> Option<BTreeMap<String, String>> {
        self.with_vault(|vault| vault.read().ok())
    }

    fn call(&self, call: &NestedCall) -> ServiceOutcome {
        let settles = (call.names::<CommitRefreshEndpoint>()
            || call.names::<AbandonRefreshEndpoint>())
            && self.dispatched.swap(false, Ordering::SeqCst);
        if self.cancellation.is_cancelled() && !settles {
            return ServiceOutcome::Cancelled;
        }
        if call.names::<DispatchRefreshEndpoint>() {
            self.dispatched.store(true, Ordering::SeqCst);
        }
        self.calls
            .lock()
            .expect("calls")
            .push(call.operation.clone());
        let methods = [crate::openai_browser_auth_method()];
        bcode_provider_auth::operations::resolve_refresh_service_request_with_custody(
            &self.config,
            &bcode_config::RuntimeAuthSubscriptions::default(),
            PLUGIN,
            |_| {
                Some(RegisteredAuthProviderOwner {
                    plugin_id: PLUGIN,
                    methods: &methods,
                })
            },
            call,
            None,
        )
    }

    /// The port of a turn this host serves.
    ///
    /// Its own cancellation stays open, as the settlement of the plugin host keeps it during a
    /// dispatched attempt; [`Self::call`] refuses what a cancelled turn may not do.
    fn port(&self) -> InvocationHostPort {
        InvocationHostPort::serving(
            Arc::new(self.clone()),
            bcode_plugin_sdk::ServiceCancellation::default(),
        )
    }

    /// Refresh the account named `name` as a turn does, through `exchange`.
    fn refresh_with<E, F>(&self, name: &str, exchange: E) -> Result<Refreshed, ProviderError>
    where
        E: FnOnce(Settings, DispatchGate) -> F + Send + 'static,
        F: Future<Output = Result<(Settings, Option<RefreshedChatGptAuth>), ProviderError>>
            + Send
            + 'static,
    {
        let (settings, context) = turn(name);
        let host = self.clone();
        let cancellation = self.cancellation.clone();
        let backoff = Arc::clone(&self.backoff);
        ProviderRuntime::new()
            .expect("runtime")
            .block_on(async move {
                let host = host.port();
                refresh(settings, &context, &cancellation, &backoff, &host, exchange).await
            })
            .expect("runtime")
    }

    /// Refresh the account named `name` at the token endpoint `url`.
    fn refresh_at(&self, name: &str, url: &str) -> Result<Refreshed, ProviderError> {
        let url = url.to_owned();
        self.refresh_with(name, move |mut settings, gate| async move {
            let rotated =
                crate::refresh_chatgpt_auth_if_needed_at(&mut settings, &url, gate).await?;
            Ok((settings, rotated))
        })
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().expect("calls"))
    }
}

impl InvocationHost for Host {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        Box::pin(std::future::ready(self.call(&call)))
    }
}

/// An expired account's settings and request context.
fn turn(name: &str) -> (Settings, ProviderRequestContext) {
    let credentials = credentials(name)
        .into_iter()
        .map(|(id, value)| {
            (
                id,
                ProviderAuthCredential {
                    value,
                    source: None,
                },
            )
        })
        .collect();
    let context = ProviderRequestContext {
        auth: Some(ProviderAuthContext {
            profile: Some("subscription".to_owned()),
            attributes: BTreeMap::from([("provider".to_owned(), "openai".to_owned())]),
            credentials,
            ..ProviderAuthContext::default()
        }),
        ..ProviderRequestContext::default()
    };
    let mut settings = crate::settings_for_context(&context);
    settings.auth = AuthSettings::ChatGpt {
        access_token: format!("{name}-access"),
        refresh_token: Some(format!("{name}-refresh")),
        expires_at: Some(1),
        account_id: None,
        profile: Some("subscription".to_owned()),
    };
    (settings, context)
}

fn rotation() -> RefreshedChatGptAuth {
    RefreshedChatGptAuth {
        access_token: "new-access".to_owned(),
        refresh_token: "new-refresh".to_owned(),
        expires_at: 999_999,
        id_token: Some("new-id".to_owned()),
        account_id: Some("new-account".to_owned()),
    }
}

/// A token endpoint that answers one request with `status` and `body`.
fn endpoint(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/token", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let request = read_http_request(&mut stream);
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("answer");
        request
    });
    (url, server)
}

fn assert_next_refresh_succeeds(host: &Host, name: &str) {
    let (url, server) = endpoint("200 OK", ROTATED);
    host.refresh_at(name, &url).expect("refresh");
    let request = server.join().expect("server");
    assert!(request.contains(&format!("refresh_token={name}-refresh")));
    assert!(!request.to_ascii_lowercase().contains("transfer-encoding"));
    let saved = host.read().expect("readable vault");
    assert_eq!(saved["refresh_token"], "new-refresh");
    assert_eq!(saved["auth_mode"], "chatgpt");
}

/// The account is fenced, and works again after a new sign-in.
fn assert_recovers_through_sign_in(host: &Host) {
    assert_eq!(host.read(), None);
    let error = host
        .refresh_at("old", "http://127.0.0.1:1/unused")
        .expect_err("fenced");
    assert_eq!(error.code, "auth_refresh_blocked");
    assert!(error.message.contains("sign in"));
    host.sign_in("again");
    assert_next_refresh_succeeds(host, "again");
}

fn operations(names: &[bmux_plugin_sdk::OperationId]) -> Vec<String> {
    names.iter().map(|name| name.as_str().to_owned()).collect()
}

#[test]
fn a_rotation_is_dispatched_before_it_is_sent_and_committed_before_it_is_used() {
    let host = Host::new();
    let events = host.calls.clone();
    let (_, credentials) = host
        .refresh_with("old", move |settings, gate| async move {
            gate.pass().await.expect("dispatched");
            events.lock().expect("calls").push("exchange".to_owned());
            Ok((settings, Some(rotation())))
        })
        .expect("committed");
    let mut expected = operations(&[
        host_contract::OP_BEGIN_REFRESH,
        host_contract::OP_DISPATCH_REFRESH,
        host_contract::OP_COMMIT_REFRESH,
    ]);
    expected.insert(2, "exchange".to_owned());
    assert_eq!(host.calls(), expected);
    let credentials = credentials.expect("rotated");
    assert_eq!(credentials.len(), 6);
    assert_eq!(credentials["id_token"].as_deref(), Some("new-id"));
    assert_eq!(credentials["auth_mode"].as_deref(), Some("chatgpt"));
    assert_eq!(host.read().expect("saved")["id_token"], "new-id");
}

#[test]
fn offline_refresh_reports_the_network_and_the_next_request_tries_again() {
    let host = Host::new();
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        format!("http://{}/token", listener.local_addr().expect("address"))
    };
    for url in [closed.as_str(), "http://sign-in.invalid/token"] {
        let error = host.refresh_at("old", url).expect_err("offline");
        assert_eq!(error.code, "token_refresh_failed");
        assert_eq!(error.category, ProviderErrorCategory::Network);
        assert!(error.message.contains("network"), "{}", error.message);
        assert_eq!(
            host.calls(),
            operations(&[
                host_contract::OP_BEGIN_REFRESH,
                host_contract::OP_ABANDON_REFRESH
            ])
        );
        assert_eq!(host.read(), Some(credentials("old")));
    }
    assert_next_refresh_succeeds(&host, "old");
}

#[test]
fn a_clear_refusal_reports_its_reason_and_the_next_request_tries_again() {
    for (status, body, code) in [
        (
            "429 Too Many Requests\r\nRetry-After: 7",
            "",
            "token_refresh_rate_limited",
        ),
        ("401 Unauthorized", "", "token_refresh_requires_reconnect"),
        ("403 Forbidden", "", "token_refresh_access_denied"),
        (
            "400 Bad Request",
            r#"{"error":"invalid_grant"}"#,
            "token_refresh_requires_reconnect",
        ),
        (
            "400 Bad Request",
            r#"{"error":"invalid_request"}"#,
            "token_refresh_rejected",
        ),
    ] {
        let host = Host::new();
        let (url, server) = endpoint(status, body);
        let error = host.refresh_at("old", &url).expect_err("refused");
        server.join().expect("server");
        assert_eq!(error.code, code);
        assert!(!error.message.contains("did not finish"));
        assert_eq!(host.read(), Some(credentials("old")));
        assert_next_refresh_succeeds(&host, "old");
    }
}

#[test]
fn an_unclear_answer_keeps_the_fence_until_a_new_sign_in() {
    for (status, body, cause) in [
        ("200 OK", "unusable", "token_refresh_decode_failed"),
        ("302 Found", "", "token_refresh_decode_failed"),
    ] {
        let host = Host::new();
        let (url, server) = endpoint(status, body);
        let error = host.refresh_at("old", &url).expect_err("ambiguous");
        server.join().expect("server");
        assert_eq!(error.code, "token_refresh_requires_reconnect");
        assert!(error.message.contains(cause), "{}", error.message);
        assert!(error.message.contains("sign in"));
        assert_eq!(
            host.calls(),
            operations(&[
                host_contract::OP_BEGIN_REFRESH,
                host_contract::OP_DISPATCH_REFRESH
            ])
        );
        assert_recovers_through_sign_in(&host);
    }
}

#[test]
fn a_connection_lost_after_sending_is_ambiguous() {
    let host = Host::new();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/token", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        read_http_request(&mut stream);
    });
    let error = host.refresh_at("old", &url).expect_err("ambiguous");
    server.join().expect("server");
    assert_eq!(error.code, "token_refresh_requires_reconnect");
    assert_recovers_through_sign_in(&host);
}

#[test]
fn ambiguous_failures_never_show_what_the_exchange_reported() {
    let host = Host::new();
    let error = host
        .refresh_with("old", |_, gate| async move {
            gate.pass().await.expect("dispatched");
            Err(provider_error(
                "remote_uncertain",
                ProviderErrorCategory::ProviderInternal,
                "old-refresh",
            ))
        })
        .expect_err("ambiguous");
    assert!(!error.message.contains("old-refresh"));
    assert!(error.message.contains("remote_uncertain"));
}

#[test]
fn cancellation_before_sending_never_sends_the_credential() {
    let host = Host::new();
    let cancellation = host.cancellation.clone();
    let error = host
        .refresh_with("old", move |_, gate| async move {
            // Still connecting when the user cancels; the host refuses calls from then on.
            cancellation.cancel();
            let _gate = gate;
            std::future::pending().await
        })
        .expect_err("cancelled");
    assert_eq!(error.category, ProviderErrorCategory::Cancelled);
    assert_eq!(
        host.calls(),
        operations(&[host_contract::OP_BEGIN_REFRESH]),
        "the undispatched admission ends by itself"
    );
}

/// A token endpoint that cancels the turn once it has the credential, and answers later.
fn cancelling_endpoint(
    cancel: impl FnOnce() + Send + 'static,
    answer: &'static str,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/token", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        read_http_request(&mut stream);
        cancel();
        std::thread::sleep(Duration::from_millis(200));
        stream.write_all(answer.as_bytes()).expect("answer");
    });
    (url, server)
}

fn answer(status: &str, body: &str) -> &'static str {
    let length = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
        .leak()
}

#[test]
fn cancellation_after_sending_still_settles_the_attempt() {
    for (answer, saved, settled) in [
        (
            answer("200 OK", ROTATED),
            Some("new-refresh"),
            Some(host_contract::OP_COMMIT_REFRESH),
        ),
        (
            answer("429 Too Many Requests", ""),
            Some("old-refresh"),
            Some(host_contract::OP_ABANDON_REFRESH),
        ),
        (
            answer("503 Service Unavailable", ""),
            Some("old-refresh"),
            Some(host_contract::OP_ABANDON_REFRESH),
        ),
        // The connection closes without an answer.
        ("", None, None),
    ] {
        let host = Host::new();
        let cancellation = host.cancellation.clone();
        let (url, server) = cancelling_endpoint(move || cancellation.cancel(), answer);
        let _ = host.refresh_at("old", &url);
        server.join().expect("server");
        let mut expected = vec![
            host_contract::OP_BEGIN_REFRESH,
            host_contract::OP_DISPATCH_REFRESH,
        ];
        expected.extend(settled);
        assert_eq!(host.calls(), operations(&expected));
        let kept = host
            .read()
            .and_then(|mut values| values.remove("refresh_token"));
        assert_eq!(kept.as_deref(), saved);
    }
}

static TOKEN_URL: Mutex<Option<String>> = Mutex::new(None);

/// The token endpoint of a turn that runs in the plugin host.
pub fn token_url() -> Option<String> {
    TOKEN_URL.lock().expect("token url").clone()
}

#[tokio::test]
async fn a_turn_stopped_during_the_exchange_saves_the_rotation_through_the_plugin_host() {
    let plugins = bcode_plugin_config::load_plugin_runtime_host(
        &bcode_plugin::PluginSelection::all_enabled(),
        Vec::new(),
        &[bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../bcode-plugin.toml"),
            crate::plugin_definition,
        )],
        BTreeMap::new(),
    )
    .expect("plugin host");
    let host = Host::new();
    let (sent, credential_sent) = tokio::sync::oneshot::channel();
    let (url, server) = cancelling_endpoint(
        move || sent.send(()).expect("the turn waits"),
        answer("200 OK", ROTATED),
    );
    *TOKEN_URL.lock().expect("token url") = Some(url);
    let bridge = bcode_plugin::PluginInvocationBridge::new(|_, _| {
        Err("a provider turn has no other host services".to_owned())
    })
    .with_host(Arc::new(host.clone()))
    .with_refresh_settlement();
    let mut request = crate::verification_turn_request(&bcode_model::VerifyModelRequest {
        model_id: "gpt-5".to_owned(),
        prompt: "hello".to_owned(),
        provider_context: turn("old").1,
        metadata: BTreeMap::new(),
        timeout_seconds: None,
    });
    request.turn_id = "turn".to_owned();
    let mut invocation = plugins
        .invoke_service_with_events_and_bridge_scoped(
            PLUGIN,
            bcode_model::contract::INTERFACE_ID_STR,
            bcode_model::contract::OP_RUN_TURN.as_str(),
            bcode_model::run_turn_payload(&request).expect("payload"),
            bcode_plugin::PluginInvocationScope::Global,
            Some(bridge),
        )
        .await
        .expect("turn started");
    tokio::time::timeout(Duration::from_secs(10), credential_sent)
        .await
        .expect("the credential is sent")
        .expect("server");
    // The user stops the turn; the exchange has no answer yet.
    let settlement = invocation.cancel_and_settle(Duration::from_secs(10)).await;
    drop(invocation);
    server.join().expect("server");
    let bcode_plugin::PluginInvocationSettlement::Settled(response) = settlement else {
        panic!("the turn settles");
    };
    assert!(response.error.is_some(), "a stopped turn does not go on");
    assert_eq!(
        host.calls(),
        operations(&[
            host_contract::OP_BEGIN_REFRESH,
            host_contract::OP_DISPATCH_REFRESH,
            host_contract::OP_COMMIT_REFRESH,
        ])
    );
    assert_eq!(host.read().expect("saved")["refresh_token"], "new-refresh");
    *TOKEN_URL.lock().expect("token url") = None;
    drop(plugins);
}

#[test]
fn a_server_error_is_retried_after_a_wait_and_only_a_refused_retry_needs_a_sign_in() {
    for refused in [false, true] {
        let host = Host::new();
        let (url, server) = endpoint("503 Service Unavailable", "");
        let error = host.refresh_at("old", &url).expect_err("server error");
        server.join().expect("server");
        assert_eq!(error.code, "token_refresh_transient");
        assert!(error.retryable);
        assert!(!error.message.contains("sign in to"), "{}", error.message);
        assert_eq!(host.read(), Some(credentials("old")));
        host.calls();

        let waiting = host
            .refresh_at("old", "http://127.0.0.1:1/unused")
            .expect_err("waiting");
        assert_eq!(waiting.code, "token_refresh_transient");
        let hint = waiting.retry.expect("when to retry");
        assert!(hint.retry_after_ms.is_some_and(|wait| wait <= 5_000));
        assert_eq!(host.calls(), Vec::<String>::new(), "nothing is sent");

        host.backoff.elapse();
        if refused {
            let (url, server) = endpoint("401 Unauthorized", "");
            let error = host.refresh_at("old", &url).expect_err("used up");
            server.join().expect("server");
            assert_eq!(error.code, "token_refresh_requires_reconnect");
            host.sign_in("again");
            assert_next_refresh_succeeds(&host, "again");
        } else {
            assert_next_refresh_succeeds(&host, "old");
        }
    }
}

#[test]
fn a_cancelled_turn_admits_no_refresh() {
    let host = Host::new();
    host.cancellation.cancel();
    let error = host
        .refresh_with("old", |_, _| async { panic!("no exchange") })
        .expect_err("cancelled");
    assert_eq!(error.category, ProviderErrorCategory::Cancelled);
    assert_eq!(host.calls(), Vec::<String>::new());
}

#[test]
fn a_sign_in_during_the_exchange_wins_over_its_result() {
    let host = Host::new();
    let other = host.clone();
    let error = host
        .refresh_with("old", move |settings, gate| async move {
            gate.pass().await.expect("dispatched");
            other.sign_in("again");
            Ok((settings, Some(rotation())))
        })
        .expect_err("superseded");
    assert_eq!(error.code, "token_refresh_persist_failed");
    assert_eq!(host.read(), Some(credentials("again")));

    // A sign-in while still connecting keeps the replaced credential from being sent.
    let other = host.clone();
    let error = host
        .refresh_with("again", move |settings, gate| async move {
            other.sign_in("third");
            gate.pass().await.map_err(|_| {
                provider_error("not_sent", ProviderErrorCategory::Network, "not sent")
            })?;
            panic!("sent {:?}", settings.auth_diagnostics.detail)
        })
        .expect_err("superseded");
    assert_eq!(error.code, "auth_refresh_stale");
    assert_eq!(host.read(), Some(credentials("third")));
}

/// Answers every call with the outcome its function gives.
struct Answers<F>(F);

impl<F: Fn(&NestedCall) -> ServiceOutcome + Send + Sync> InvocationHost for Answers<F> {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        Box::pin(std::future::ready((self.0)(&call)))
    }
}

/// Refresh against a host that answers with `answer`.
fn refresh_answered(
    cancellation: ServiceCancellation,
    answer: impl Fn(&NestedCall) -> ServiceOutcome + Send + Sync + 'static,
    exchange: impl FnOnce() + Send + 'static,
) -> Result<Refreshed, ProviderError> {
    let (settings, context) = turn("old");
    ProviderRuntime::new()
        .expect("runtime")
        .block_on(async move {
            // The port of a dispatched attempt stays open when its turn is cancelled.
            let host = InvocationHostPort::serving(
                Arc::new(Answers(answer)),
                bcode_plugin_sdk::ServiceCancellation::default(),
            );
            refresh(
                settings,
                &context,
                &cancellation,
                &RefreshBackoff::default(),
                &host,
                |settings, gate| async move {
                    gate.pass().await.expect("dispatched");
                    exchange();
                    Ok((settings, Some(rotation())))
                },
            )
            .await
        })
        .expect("runtime")
}

fn admitted(schema_version: u16, attempt: &str) -> ServiceOutcome {
    ServiceOutcome::answer::<BeginRefreshEndpoint>(&AuthRefreshBeginResponse {
        schema_version,
        attempt: attempt.to_owned(),
    })
}

fn acknowledged(call: &NestedCall, updated: &[&str]) -> ServiceOutcome {
    let schema_version = AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION;
    if call.names::<BeginRefreshEndpoint>() {
        admitted(schema_version, "host-attempt")
    } else if call.names::<CommitRefreshEndpoint>() {
        ServiceOutcome::answer::<CommitRefreshEndpoint>(&AuthCredentialUpdateResponse {
            schema_version,
            updated_credentials: updated.iter().map(|&id| id.to_owned()).collect(),
        })
    } else {
        ServiceOutcome::answer::<DispatchRefreshEndpoint>(&AuthRefreshAttemptResponse {
            schema_version,
        })
    }
}

#[test]
fn refused_or_incompatible_admission_never_exchanges() {
    for answer in [
        ServiceOutcome::Responded {
            response: Vec::new(),
        },
        admitted(0, "host-attempt"),
        admitted(AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION, ""),
    ] {
        let error = refresh_answered(
            ServiceCancellation::default(),
            move |_| answer.clone(),
            || panic!("no exchange"),
        )
        .expect_err("admission rejected");
        assert_eq!(error.code, "token_refresh_requires_reconnect");
        assert!(!error.message.contains("old-refresh"));
    }
}

#[test]
fn unacknowledged_commit_never_delivers_rotated_credentials() {
    let error = refresh_answered(
        ServiceCancellation::default(),
        |call| acknowledged(call, &["access_token"]),
        || (),
    )
    .expect_err("commit not acknowledged");
    assert!(!error.message.contains("new-access"));
}

#[test]
fn completed_rotation_commits_even_when_cancellation_arrives() {
    let cancellation = ServiceCancellation::default();
    let cancel = cancellation.clone();
    let result = refresh_answered(
        cancellation,
        |call| {
            acknowledged(
                call,
                &[
                    "access_token",
                    "refresh_token",
                    "id_token",
                    "expires_at",
                    "account_id",
                    "auth_mode",
                ],
            )
        },
        move || cancel.cancel(),
    )
    .expect("committed before cancellation is surfaced");
    assert!(result.1.is_some());
}
