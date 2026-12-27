//! A provider turn reaches the custody of its own plugin's providers and nothing else.
use super::*;
use bcode_provider_auth_models::host_contract;
use bcode_provider_auth_models::host_contract::client::{
    UpdateCredentialsEndpoint, UpdateCredentialsRequest,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

const OWNER: &str = "bcode.fake-provider";

fn turn_host(
    state: &crate::ServerState,
    caller_plugin_id: &str,
    config: bcode_config::BcodeConfig,
    custody: Option<Arc<dyn AuthCredentialCustody>>,
) -> ProviderTurnHost {
    ProviderTurnHost {
        turn: Arc::new(Turn {
            plugins: state.plugins.clone(),
            config,
            invalidation: state.optional_judgement.invalidation_handle(),
            caller_plugin_id: caller_plugin_id.to_owned(),
            custody,
        }),
        runtime: Handle::current(),
    }
}

/// What a turn of `caller_plugin_id` gets for `call` in an empty configuration.
async fn answer(
    state: &crate::ServerState,
    caller_plugin_id: &str,
    call: NestedCall,
) -> ServiceOutcome {
    let config = bcode_config::BcodeConfig::default();
    let answer = turn_host(state, caller_plugin_id, config, None).call_service(call);
    answer.await
}

fn update() -> NestedCall {
    NestedCall::new::<UpdateCredentialsEndpoint>(&UpdateCredentialsRequest {
        request: bcode_provider_auth_models::AuthCredentialUpdateRequest {
            schema_version: bcode_provider_auth_models::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            provider_id: "fake".to_owned(),
            profile: "fake".to_owned(),
            credentials: BTreeMap::from([("access_token".to_owned(), Some("rotated".to_owned()))]),
        },
    })
    .expect("update call")
}

fn code(outcome: ServiceOutcome) -> String {
    match outcome {
        ServiceOutcome::Failed { code, .. } => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_provider_turn_reaches_only_the_credentials_its_plugin_owns() {
    let state = crate::tests::test_server_state_with_fake_provider(
        bcode_session::SessionManager::default(),
    );
    // The empty configuration has no such profile: the call got past the ownership check.
    let missing = answer(&state, OWNER, update()).await;
    assert_eq!(code(missing), "auth_profile_unavailable");
    let foreign = answer(&state, "bcode.other-provider", update()).await;
    assert_eq!(code(foreign), "auth_owner_mismatch");

    for (interface_id, operation) in [
        ("judgement-application/v1", "optional-judge"),
        ("session-derivation/v1", "derive"),
        ("model-host/v1", "admission"),
        ("credential-grants/v1", "read"),
    ] {
        let call = NestedCall {
            interface_id: interface_id.to_owned(),
            operation: operation.to_owned(),
            request: Vec::new(),
        };
        let answered = answer(&state, OWNER, call).await;
        assert_eq!(answered, ServiceOutcome::Unsupported, "{interface_id}");
    }
    let mut malformed = update();
    malformed.request.truncate(3);
    let refused = answer(&state, OWNER, malformed).await;
    drop(state);
    assert_eq!(code(refused), "invalid_request");
    assert_eq!(update().interface_id, host_contract::INTERFACE_ID_STR);
}

/// Custody that starts to store, and finishes only when told to.
struct SlowCustody {
    started: tokio::sync::Notify,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    stored: AtomicUsize,
    done: tokio::sync::Notify,
}

impl AuthCredentialCustody for SlowCustody {
    fn persist(
        &self,
        _resolved: &bcode_provider_auth::ResolvedAuthProfile,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<
        Vec<bcode_provider_auth::security::AuthSecurityDiagnostic>,
        bcode_provider_auth::lifecycle::AuthVaultLifecycleError,
    > {
        self.started.notify_one();
        let release = self.release.lock().expect("release");
        release
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("released");
        drop(release);
        self.stored.fetch_add(changes.len(), Ordering::SeqCst);
        self.done.notify_one();
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn storing_a_credential_is_completed_when_nobody_waits_for_it_any_more() {
    let state = crate::tests::test_server_state_with_fake_provider(
        bcode_session::SessionManager::default(),
    );
    let (release, released) = std::sync::mpsc::channel();
    let custody = Arc::new(SlowCustody {
        started: tokio::sync::Notify::new(),
        release: std::sync::Mutex::new(released),
        stored: AtomicUsize::new(0),
        done: tokio::sync::Notify::new(),
    });
    let config = toml::from_str(
        r#"
        [auth.profiles.fake]
        backend = "sshenv"
        provider_id = "fake"
        owner_plugin_id = "bcode.fake-provider"
        scheme = "fake_token"
        [auth.profiles.fake.settings]
        vault = "/nonexistent/vault"
        [auth.profiles.fake.map]
        access_token = { env = "FAKE_ACCESS_TOKEN" }
        refresh_token = { env = "FAKE_REFRESH_TOKEN" }
        expires_at = { env = "FAKE_EXPIRES_AT" }
        "#,
    )
    .expect("config");
    let shared = Arc::clone(&custody) as Arc<dyn AuthCredentialCustody>;
    let waiting = turn_host(&state, OWNER, config, Some(shared)).call_service(update());
    drop(state);
    custody.started.notified().await;
    drop(waiting);
    release.send(()).expect("custody waits");
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, custody.done.notified())
        .await
        .expect("stored");
    assert_eq!(custody.stored.load(Ordering::SeqCst), 1);
}
