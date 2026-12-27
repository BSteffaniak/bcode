//! Offline account-routing regression tests. All credentials and state are temporary fixtures.

use bcode_model::contract::v1::ModelProvider;
use bcode_plugin_sdk::{activation, model_provider_service};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use bcode_provider_auth_models::{
    AuthMethodContribution, AuthProviderContribution, AuthSecretField,
};

const PROVIDER: &str = "bcode.test-account-provider";
const MANIFEST: &str = r#"
id = "bcode.test-account-provider"
name = "Account routing fixture"
version = "0.0.1"
[[services]]
interface_id = "model-provider/v1"
[runtime]
type = "native"
library = "libaccount_fixture.dylib"
abi_version = 5
"#;

fn method() -> AuthMethodContribution {
    AuthMethodContribution::SecretFields {
        method_id: "api_key".into(),
        display_name: "API key".into(),
        fields: vec![AuthSecretField {
            credential_id: "api_key".into(),
            storage_key: "API_KEY".into(),
            prompt: "Key".into(),
            optional: false,
            validation: bcode_provider_auth_models::AuthSecretValidation::default(),
            invocation_env: Vec::new(),
            discovery_sources: Vec::new(),
        }],
        supports_verification: false,
        supports_revocation: false,
    }
}

#[derive(Default)]
struct Provider<const MAPPED: bool>;

fn declarations() -> [AuthProviderContribution; 2] {
    [("openai", "Sol/OpenAI"), ("opencode-go", "OpenCode Go")].map(|(id, name)| {
        AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            schema_version: bcode_provider_auth_models::AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: id.into(),
            display_name: name.into(),
            methods: vec![method()],
            external_sources: Vec::new(),
        }
    })
}

impl<const MAPPED: bool> Plugin for Provider<MAPPED> {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>()
            .extend::<activation::point::Point>();
    }
}

impl<const MAPPED: bool> activation::point::Behavior for Provider<MAPPED> {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &declarations()))
    }
}

impl<const MAPPED: bool> ModelProvider for Provider<MAPPED> {
    fn capabilities(
        &self,
        _cx: &Call,
        _request: bcode_model::ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ProviderCapabilities>> + Send {
        std::future::ready(Ok(capabilities()))
    }

    fn validate_config(
        &self,
        _cx: &Call,
        _request: bcode_model::ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ValidateConfigResponse>> + Send {
        std::future::ready(Err(model_provider_service::unsupported()))
    }

    fn context_management_capabilities(
        &self,
        _cx: &Call,
        _request: bcode_model::ContextManagementCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ContextManagementCapabilities>> + Send
    {
        std::future::ready(Ok(bcode_model::ContextManagementCapabilities::default()))
    }

    fn models(
        &self,
        _cx: &Call,
        request: bcode_model::ModelListRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ModelList>> + Send {
        // Account routing requests carry routing settings only; no credentials may be
        // required to answer them.
        assert!(request.provider_context.auth.is_none());
        let catalog_provider = request
            .provider_context
            .settings
            .get("catalog_provider_id")
            .cloned()
            .unwrap_or_default();
        let ids = match catalog_provider.as_str() {
            "opencode-go" => vec!["glm-5", "grok-4.7"],
            _ => vec!["gpt-5"],
        };
        std::future::ready(Ok(bcode_model::ModelList {
            models: ids
                .into_iter()
                .map(|id| bcode_model::ModelInfo {
                    model_id: id.into(),
                    display_name: id.into(),
                    is_default: false,
                    context_window: None,
                    max_output_tokens: None,
                    max_image_input_base64_bytes: None,
                    capabilities: bcode_model::sorted_set([
                        bcode_model::ModelCapability::ToolCalls,
                    ]),
                    feature_support: bcode_model::ModelFeatureSupport::default(),
                    reasoning: None,
                    cache: bcode_model::ModelCacheInfo::default(),
                    metadata_source: None,
                    pricing: None,
                    api_surface: None,
                    visibility: bcode_model::ModelVisibility::default(),
                })
                .collect(),
            catalog: bcode_model::ModelCatalogHints {
                policy: if MAPPED {
                    bcode_model::ModelCatalogPolicy::EnrichOnly {
                        provider_id: catalog_provider,
                        target: None,
                        authority: bcode_model::ModelListAuthority::Authoritative,
                    }
                } else {
                    bcode_model::ModelCatalogPolicy::Unmapped
                },
                ..bcode_model::ModelCatalogHints::default()
            },
        }))
    }

    async fn run_turn(
        &self,
        _cx: &Call,
        request: bcode_model::ModelTurnRequest,
        events: TypedServiceEventSink<bcode_model::ProviderTurnEvent>,
        _cancellation: ServiceCancellation,
    ) -> author::Result<bcode_model::RunTurnResponse> {
        assert_eq!(
            request.provider_context.account_reference.as_deref(),
            Some("go")
        );
        assert_eq!(
            request.provider_context.settings["base_url"],
            "https://go.invalid/v1"
        );
        assert_eq!(
            request.provider_context.request.get("fixture-extension"),
            Some(&bcode_model::ProviderRequestValue::from(
                serde_json::json!({"keep": true})
            ))
        );
        let auth = request.provider_context.auth.as_ref().unwrap();
        assert_eq!(auth.profile.as_deref(), Some("go"));
        assert_eq!(auth.credentials["api_key"].value, "fixture-go-secret");
        Ok(account_dispatched(&events).await)
    }

    fn startup_model_choices(
        &self,
        _cx: &Call,
        request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupModelChoicesResponse>> + Send {
        let (model, endpoint) = match request.auth_provider_id.as_str() {
            "openai" => ("gpt-5", "https://sol.invalid/v1"),
            "opencode-go" => ("glm-5", "https://go.invalid/v1"),
            _ => panic!("unexpected fixture provider"),
        };
        std::future::ready(Ok(bcode_model::StartupModelChoicesResponse {
            choices: vec![bcode_model::StartupRecommendation {
                provider_plugin_id: PROVIDER.into(),
                model_id: model.into(),
                settings: BTreeMap::from([
                    ("base_url".into(), endpoint.into()),
                    ("dialect".into(), "chat_completions".into()),
                    ("catalog_provider_id".into(), request.auth_provider_id),
                ]),
            }],
            routing_settings: vec![
                "base_url".into(),
                "dialect".into(),
                "catalog_provider_id".into(),
            ],
        }))
    }

    bcode_plugin_sdk::unsupported_model_operations!(
        startup_readiness,
        startup_recommendation,
        history_capabilities,
        list_history_page,
        load_history_snapshot,
        compact_context,
        verify_image_upload,
        verify_model,
        native_web_search,
        auth_usage,
        auth_prime,
        auth_reset_credits,
        auth_reset_credit_consume,
        normalize_usage,
    );
}

fn capabilities() -> bcode_model::ProviderCapabilities {
    bcode_model::ProviderCapabilities {
        provider_id: PROVIDER.into(),
        display_name: "Account routing fixture".into(),
        capabilities: Vec::new(),
        feature_support: bcode_model::ModelFeatureSupport::default(),
        auth_schemes: vec!["api_key".into()],
        retry_rules: Vec::new(),
        metadata: BTreeMap::new(),
    }
}

fn config(root: &std::path::Path) -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.plugins.enabled.insert(PROVIDER.into());
    for (name, provider) in [
        ("sol", "openai"),
        ("go", "opencode-go"),
        ("work", "opencode-go"),
    ] {
        config.auth.profiles.insert(
            name.into(),
            bcode_config::AuthProfileConfig {
                backend: "sshenv".into(),
                provider_id: Some(provider.into()),
                owner_plugin_id: Some(PROVIDER.into()),
                scheme: Some("api_key".into()),
                map: BTreeMap::new(),
                settings: BTreeMap::from([
                    ("profile".into(), name.into()),
                    ("vault".into(), root.join(name).display().to_string()),
                    ("device_seal".into(), "off".into()),
                ]),
            },
        );
        let resolved = bcode_provider_auth::ResolvedAuthProfile {
            profile_name: name.into(),
            provider_id: provider.into(),
            owner_plugin_id: PROVIDER.into(),
            profile: config.auth.profiles[name].clone(),
            source: bcode_provider_auth::AuthProfileSource::Declarative,
        };
        bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
            &resolved,
            provider,
            PROVIDER,
            &method(),
        )
        .unwrap()
        .upsert(BTreeMap::from([(
            "api_key".into(),
            format!("fixture-{name}-secret"),
        )]))
        .unwrap();
    }
    config
}

fn caller(config: &bcode_config::BcodeConfig) -> crate::ClientRuntimeContext {
    crate::ClientRuntimeContext {
        config_launch: Some(Box::default()),
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(config).unwrap(),
        )),
        ..Default::default()
    }
}

fn fixture_state(
    sessions: bcode_session::SessionManager,
    config: bcode_config::BcodeConfig,
) -> ServerState {
    provider_state::<false>(sessions, config)
}

/// A daemon on the fixture provider, whose model lists the catalog enriches if `MAPPED`.
fn provider_state<const MAPPED: bool>(
    sessions: bcode_session::SessionManager,
    config: bcode_config::BcodeConfig,
) -> ServerState {
    let fixture = bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
        crate::test_model_provider::declared::<Provider<MAPPED>>(MANIFEST)
    });
    let plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from([PROVIDER.into()]),
            disabled: BTreeSet::new(),
        },
        &[fixture],
    )
    .unwrap();
    let mut state = crate::tests::test_server_state_with_plugins(sessions, plugins);
    state.startup_plugin_selection =
        bcode_config::plugin_selection_with_default_plugin_ids(&config, &state.default_plugin_ids);
    state.startup_config = config;
    state
}

#[test]
fn model_changes_within_the_default_provider_keep_its_configured_context() {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some(PROVIDER.into());
    config.model.model_id = Some("default-model".into());
    config
        .model
        .settings
        .insert("base_url".into(), "https://example.invalid/v1".into());
    // No profile names the provider: the [model] context is the only one configured.
    let same = crate::configured_provider_context(&config, Some(PROVIDER), Some("other-model"));
    assert_eq!(
        same.settings.get("base_url").map(String::as_str),
        Some("https://example.invalid/v1")
    );
    let other =
        crate::configured_provider_context(&config, Some("bcode.other-provider"), Some("model"));
    assert!(other.settings.is_empty());
}

#[test]
fn oversized_account_sources_fail_explicitly_without_enumerating_candidates() {
    let config = bcode_config::BcodeConfig::default();
    let mut runtime = bcode_config::RuntimeAuthSubscriptions::default();
    for index in 0..65 {
        runtime.profiles.insert(
            format!("account-{index}"),
            bcode_config::RuntimeAuthProfile::default(),
        );
    }
    assert!(
        require_discovery_budget(&config, &runtime)
            .unwrap_err()
            .contains("source limit")
    );
    runtime.profiles.clear();
    let pool = bcode_config::RuntimeAuthSubscriptionPool {
        profiles: (0..65)
            .map(|index| bcode_config::RuntimeAuthSubscriptionProfile {
                auth_profile: format!("member-{index}"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    runtime.pools.insert("oversized".into(), pool);
    assert!(require_discovery_budget(&config, &runtime).is_err());
}

#[tokio::test]
async fn independent_accounts_validate_materialize_and_resume_without_transient_sol() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let sessions_root = root.path().join("sessions");
    let sessions = bcode_session::SessionManager::persistent(&sessions_root).unwrap();
    let session = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let state = std::sync::Arc::new(fixture_state(sessions, config.clone()));
    let request = Box::pin(assert_account_discovery_and_dispatch(
        &state, &config, session.id,
    ))
    .await;
    state.sessions.shutdown_catalog_updates().await;
    drop(state);
    let sessions = bcode_session::SessionManager::persistent(&sessions_root).unwrap();
    let restored = fixture_state(sessions, config.clone());
    Box::pin(assert_account_resume(
        &restored, &config, session.id, &request,
    ))
    .await;
    Box::pin(assert_child_inherits_account(
        &restored,
        &config,
        root.path(),
    ))
    .await;
    Box::pin(assert_account_rejections(&restored, config, session.id)).await;
    // ...but never after a later selection replaces the one it authorized.
    assert!(
        authorized_account_config(&restored, session.id)
            .await
            .is_some()
    );
    restored
        .sessions
        .append_event(
            session.id,
            bcode_session_models::SessionEventKind::ModelChanged {
                provider: PROVIDER.into(),
                model: "glm-5".into(),
                selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: None,
                execution_fingerprint: None,
            },
        )
        .await
        .unwrap();
    assert!(
        authorized_account_config(&restored, session.id)
            .await
            .is_none()
    );
    restored.sessions.shutdown_catalog_updates().await;
    drop(restored);
}

/// The daemon's catalog, in which a downloaded catalog calls one model deprecated.
fn catalog_deprecating(
    cache: &std::path::Path,
    provider: &str,
    model: &str,
) -> bcode_model_catalog::ModelCatalogResolver {
    let mut document = bcode_model_catalog::load_embedded_catalog().unwrap();
    let entry = serde_json::from_value(serde_json::json!({
        "model_id": model, "display_name": model, "status": "deprecated",
    }))
    .unwrap();
    let provider = document.providers.get_mut(provider).unwrap();
    provider.models.insert(model.into(), entry);
    std::fs::write(
        cache.join("catalog.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    bcode_model_catalog::ModelCatalogResolver::new(bcode_model_catalog::RemoteCatalogOptions {
        base_url: "https://catalog.invalid/v1/catalog.json".into(),
        cache_dir: cache.to_owned(),
        disabled: false,
        ..bcode_model_catalog::RemoteCatalogOptions::disabled()
    })
    .unwrap()
}

/// A daemon that enriches the fixture provider's model lists from `catalog`.
fn catalog_state(
    catalog: bcode_model_catalog::ModelCatalogResolver,
    config: bcode_config::BcodeConfig,
) -> std::sync::Arc<ServerState> {
    let mut state = provider_state::<true>(bcode_session::SessionManager::default(), config);
    state.model_catalog = catalog;
    std::sync::Arc::new(state)
}

#[tokio::test]
async fn an_account_lists_the_deprecated_model_that_only_its_caller_configures() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    let state = catalog_state(
        catalog_deprecating(cache.path(), "opencode-go", "grok-4.7"),
        config.clone(),
    );
    let client = ClientId::new();
    for (configured, expected) in [(false, None), (true, Some("(deprecated)"))] {
        if configured {
            config.model.profiles.insert(
                "old".into(),
                bcode_config::ModelProfileConfig {
                    provider_plugin_id: PROVIDER.into(),
                    model_id: Some("grok-4.7".into()),
                    ..bcode_config::ModelProfileConfig::default()
                },
            );
        }
        state
            .set_client_runtime_context(client, Some(caller(&config)))
            .await;
        let accounts = discover(&state, client).await.unwrap();
        let account = accounts
            .iter()
            .find(|account| account.account_reference == "go")
            .unwrap();
        let listed = account
            .models
            .models
            .iter()
            .find(|model| model.model_id == "grok-4.7")
            .map(|model| model.display_name.rsplit(' ').next().unwrap());
        assert_eq!(listed, expected);
    }
    drop(state);
}

/// The account's live list supplements the offline choices: live-only models appear in the
/// picker, and selecting one keeps the provider-owned routing settings.
async fn assert_live_only_models_are_selectable(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    go: &(ProviderRequestContext, ModelList),
) {
    assert!(go.1.models.iter().any(|model| model.model_id == "grok-4.7"));
    let live_only = route(state, config, PROVIDER, "go", Some("grok-4.7"))
        .await
        .unwrap();
    assert_eq!(live_only.0.settings["base_url"], "https://go.invalid/v1");
    assert!(
        live_only
            .1
            .models
            .iter()
            .any(|model| model.model_id == "grok-4.7")
    );
    assert!(
        materialize(state, config, PROVIDER, "grok-4.7", "go")
            .await
            .is_ok()
    );
}

async fn assert_account_discovery(
    state: &std::sync::Arc<ServerState>,
    config: &bcode_config::BcodeConfig,
) {
    let client = ClientId::new();
    state
        .set_client_runtime_context(client, Some(caller(config)))
        .await;
    let discovered = discover(state, client).await.unwrap();
    assert_eq!(discovered.len(), 3);
    let work = materialize(state, config, PROVIDER, "glm-5", "work")
        .await
        .unwrap();
    assert_eq!(work.account_reference.as_deref(), Some("work"));
    assert_eq!(
        work.auth.unwrap().credentials["api_key"].value,
        "fixture-work-secret"
    );
    let public = serde_json::to_string(&discovered).unwrap();
    assert!(!public.contains("fixture-work-secret"));
    assert!(!public.contains("fixture-go-secret"));
    assert!(!public.contains("fixture-sol-secret"));
    assert!(!public.contains(config.auth.profiles["go"].settings["vault"].as_str()));
    assert!(
        discovered
            .iter()
            .any(|account| account.account_reference == "go"
                && account.display_name.starts_with("OpenCode Go"))
    );
    assert!(
        discovered
            .iter()
            .find(|account| account.account_reference == "go")
            .unwrap()
            .models
            .models
            .iter()
            .any(|model| model.model_id == "grok-4.7")
    );
}

async fn assert_account_discovery_and_dispatch(
    state: &std::sync::Arc<ServerState>,
    config: &bcode_config::BcodeConfig,
    session_id: SessionId,
) -> bcode_model::ModelTurnRequest {
    assert_account_discovery(state, config).await;
    let sol = route(state, config, PROVIDER, "sol", Some("gpt-5"))
        .await
        .unwrap();
    let go = route(state, config, PROVIDER, "go", Some("glm-5"))
        .await
        .unwrap();
    assert_ne!(sol.0.settings["base_url"], go.0.settings["base_url"]);
    assert_eq!(go.1.models[0].model_id, "glm-5");
    assert_live_only_models_are_selectable(state, config, &go).await;
    assert!(go.0.auth.is_none());
    assert!(go.0.env.is_empty());
    set(
        state,
        session_id,
        config,
        Some(PROVIDER.into()),
        "glm-5".into(),
        "go".into(),
    )
    .await
    .unwrap();
    let selected = crate::session_model_selection_with_runtime_context(
        state,
        session_id,
        Some(crate::ClientRuntimeContext {
            selected_provider_plugin_id: Some(PROVIDER.into()),
            selected_model_id: Some("gpt-5".into()),
            provider_context: sol.0.clone(),
            ..Default::default()
        }),
    )
    .await;
    let mut context = selected.provider_context;
    crate::overlay_transient_provider_context(
        &mut context,
        ProviderRequestContext {
            auth_profile: Some("sol".into()),
            settings: sol.0.settings.clone(),
            auth: Some(bcode_model::ProviderAuthContext::default()),
            ..Default::default()
        },
    );
    assert_eq!(context.account_reference.as_deref(), Some("go"));
    assert_eq!(context.settings["base_url"], "https://go.invalid/v1");
    context.request.insert(
        "fixture-extension".into(),
        bcode_model::ProviderRequestValue::from(serde_json::json!({"keep": true})),
    );
    let dispatch = materialize(state, config, PROVIDER, "glm-5", "go")
        .await
        .unwrap();
    assert_eq!(
        dispatch.auth.as_ref().unwrap().profile.as_deref(),
        Some("go")
    );
    assert!(dispatch.auth_pool.is_none());
    assert_eq!(dispatch.auth_candidates.len(), 0);
    let request: bcode_model::ModelTurnRequest = serde_json::from_value(serde_json::json!({
        "session_id": session_id, "turn_id": "account-test", "model_id": "glm-5", "messages": [],
        "provider_context": context,
    }))
    .unwrap();
    let mut conflicting = request.clone();
    conflicting.provider_context.external_auth_binding = Some("other".into());
    assert!(matches!(
        crate::external_auth::context_for_dispatch(state, PROVIDER, &conflicting, None).await,
        Err(bcode_provider_auth_models::external::ExternalAuthError::DestinationRejected)
    ));
    let invocation = crate::invoke_model_provider_run_turn_at_home(
        state,
        Some(PROVIDER.into()),
        &request,
        bcode_plugin::PluginInvocationScope::session(session_id.to_string()),
        config,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        crate::tests::run_turn_text(invocation).await,
        "account-dispatched"
    );
    request
}

/// The auth profile a compaction request for the `go` account dispatches with.
async fn compaction_account_auth(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<String>, String> {
    let mut context = ProviderRequestContext {
        account_reference: Some("go".into()),
        ..Default::default()
    };
    materialize_for_session(state, session_id, Some(PROVIDER), "glm-5", &mut context).await?;
    Ok(context.auth.and_then(|auth| auth.profile))
}

/// Before any turn verifies the restored selection, work produced after a turn settles cannot
/// route the account either: no client is attached to stand in for it.
async fn assert_unverified_settled_turn_work_has_no_account(
    state: &ServerState,
    session_id: SessionId,
) {
    assert!(
        crate::judgement_session_model::resolve_session_target(state, session_id)
            .await
            .is_none()
    );
    assert!(
        crate::settled_turn_observers::follow_up_runtime_context(
            state,
            session_id,
            bcode_session_models::ClientId::new()
        )
        .await
        .is_none()
    );
}

/// Work produced after an account-bound turn settles (the continuation judge and an observer's
/// follow-up) runs with the account the turn verified, with no client attached.
async fn assert_settled_turn_work_uses_the_verified_account(
    state: &ServerState,
    session_id: SessionId,
) {
    let (provider, target, _) =
        crate::judgement_session_model::resolve_session_target(state, session_id)
            .await
            .expect("the judge resolves the session's account");
    assert_eq!(provider, PROVIDER);
    assert_eq!(target.model_id, "glm-5");
    assert_eq!(
        target.provider_context.account_reference.as_deref(),
        Some("go")
    );
    let auth = target.provider_context.auth.as_ref().unwrap();
    assert_eq!(auth.profile.as_deref(), Some("go"));
    assert_eq!(auth.credentials["api_key"].value, "fixture-go-secret");

    // The triggering client is gone; the follow-up still gets an executable context.
    let runtime = crate::settled_turn_observers::follow_up_runtime_context(
        state,
        session_id,
        bcode_session_models::ClientId::new(),
    )
    .await
    .expect("a follow-up has the verified account's context");
    assert_eq!(
        runtime.provider_context.account_reference.as_deref(),
        Some("go")
    );
    assert!(runtime.provider_context.auth.is_none(), "secret-free");
    // ...which authorizes and pins the account exactly as the follow-up's turn does.
    let mut selection = crate::session_model_selection(state, session_id).await;
    assert!(
        authorized_turn_config(state, session_id, Some(&runtime), &mut selection, u64::MAX)
            .await
            .unwrap()
            .is_some()
    );
    crate::account_routing::freeze_for_turn(state, session_id, &mut selection, Some(&runtime))
        .await
        .unwrap();
    assert_eq!(
        selection.provider_context.account_reference.as_deref(),
        Some("go")
    );
}

async fn assert_account_resume(
    restored: &ServerState,
    config: &bcode_config::BcodeConfig,
    session_id: SessionId,
    request: &bcode_model::ModelTurnRequest,
) {
    let mut selected = crate::session_model_selection(restored, session_id).await;
    assert!(selected.provider_context.settings.is_empty());
    // Nothing has authorized the restored selection yet, so requests outside a turn
    // (compaction) cannot route the account.
    assert!(
        authorized_account_config(restored, session_id)
            .await
            .is_none()
    );
    assert!(compaction_account_auth(restored, session_id).await.is_err());
    assert_unverified_settled_turn_work_has_no_account(restored, session_id).await;
    assert!(
        authorized_turn_config(restored, session_id, None, &mut selected, u64::MAX)
            .await
            .is_err()
    );
    let mut changed = config.clone();
    changed.auth.profiles.remove("go");
    assert!(
        authorized_turn_config(
            restored,
            session_id,
            Some(&caller(&changed)),
            &mut selected,
            u64::MAX
        )
        .await
        .is_err()
    );
    let verified = authorized_turn_config(
        restored,
        session_id,
        Some(&caller(config)),
        &mut selected,
        u64::MAX,
    )
    .await
    .unwrap()
    .unwrap();
    // The verifying caller's launch provenance is kept with its configuration for children.
    assert!(
        authorized_account_caller(restored, session_id)
            .await
            .is_some_and(|caller| caller.launch.is_some())
    );
    // The verified configuration routes the same account for non-turn requests...
    assert_eq!(
        authorized_account_config(restored, session_id)
            .await
            .as_ref(),
        Some(&verified)
    );
    Box::pin(assert_settled_turn_work_uses_the_verified_account(
        restored, session_id,
    ))
    .await;
    // Compaction dispatches its own requests: they carry the account's credentials too.
    assert_eq!(
        compaction_account_auth(restored, session_id)
            .await
            .unwrap()
            .as_deref(),
        Some("go")
    );
    selected.provider_context = validate(restored, &verified, PROVIDER, "glm-5", "go")
        .await
        .unwrap();
    assert_eq!(
        selected.provider_context.account_reference.as_deref(),
        Some("go")
    );
    assert_eq!(
        selected.provider_context.settings["base_url"],
        "https://go.invalid/v1"
    );
    let status =
        crate::model_status_for_selection(restored, selected.clone(), Some(session_id), config)
            .await;
    assert_eq!(status.account_reference.as_deref(), Some("go"));
    let runtime = crate::session_runtime_selection_payload(restored, session_id).await;
    assert_eq!(runtime.account_reference.as_deref(), Some("go"));
    let mut resumed_request = request.clone();
    resumed_request.provider_context = selected.provider_context.clone();
    resumed_request
        .provider_context
        .request
        .clone_from(&request.provider_context.request);
    let invocation = crate::invoke_model_provider_run_turn_at_home(
        restored,
        Some(PROVIDER.into()),
        &resumed_request,
        bcode_plugin::PluginInvocationScope::session(session_id.to_string()),
        config,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        crate::tests::run_turn_text(invocation).await,
        "account-dispatched"
    );
}

/// A delegated child inheriting the parent's account records it durably, so the child's own
/// turns authorize the account under the configuration it was spawned with.
async fn assert_child_inherits_account(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    root: &std::path::Path,
) {
    let child = state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id;
    let mut runtime = caller(config);
    runtime.selected_provider_plugin_id = Some(PROVIDER.into());
    runtime.selected_model_id = Some("glm-5".into());
    runtime.provider_context.account_reference = Some("go".into());
    assert!(
        crate::session_spawning::bind_inherited_account(state, child, Some(&runtime))
            .await
            .is_none()
    );
    let durable = state
        .sessions
        .current_runtime_selection(child)
        .await
        .unwrap();
    assert_eq!(durable.account_reference.as_deref(), Some("go"));
    let mut selection = crate::session_model_selection(state, child).await;
    assert_eq!(
        selection.provider_context.account_reference.as_deref(),
        Some("go")
    );
    assert!(
        authorized_turn_config(state, child, Some(&runtime), &mut selection, u64::MAX)
            .await
            .unwrap()
            .is_some()
    );
    // The child's turn pins the account itself, which needs the caller's launch provenance.
    let mut unpinned = selection.clone();
    let mut without_launch = runtime.clone();
    without_launch.config_launch = None;
    assert_eq!(
        crate::account_routing::freeze_for_turn(state, child, &mut unpinned, Some(&without_launch))
            .await
            .unwrap_err(),
        "caller configuration provenance unavailable"
    );
    crate::account_routing::freeze_for_turn(state, child, &mut selection, Some(&runtime))
        .await
        .unwrap();
    assert!(selection.provider_context.account_routing_frozen);
    // An account the configuration does not own is refused before any turn.
    let other = state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id;
    runtime.provider_context.account_reference = Some("not-owned".into());
    assert!(
        crate::session_spawning::bind_inherited_account(state, other, Some(&runtime))
            .await
            .is_some()
    );
}

async fn assert_account_rejections(
    restored: &ServerState,
    config: bcode_config::BcodeConfig,
    session_id: SessionId,
) {
    assert!(
        validate(restored, &config, PROVIDER, "gpt-5", "go")
            .await
            .is_err()
    );
    assert!(
        validate(restored, &config, "bcode.other", "glm-5", "go")
            .await
            .is_err()
    );
    let mut scoped = config.clone();
    scoped.active_context = Some("isolated".into());
    assert!(
        validate(restored, &scoped, PROVIDER, "glm-5", "go")
            .await
            .is_err()
    );
    let before = restored
        .sessions
        .current_runtime_selection(session_id)
        .await
        .unwrap();
    for (bad_config, provider, model, account) in [
        (&config, PROVIDER, "gpt-5", "go"),
        (&config, "bcode.other", "glm-5", "go"),
        (&scoped, PROVIDER, "glm-5", "go"),
    ] {
        assert!(
            set(
                restored,
                session_id,
                bad_config,
                Some(provider.into()),
                model.into(),
                account.into()
            )
            .await
            .is_err()
        );
        let after = restored
            .sessions
            .current_runtime_selection(session_id)
            .await
            .unwrap();
        assert_eq!(before.account_reference, after.account_reference);
        assert_eq!(before.model_id, after.model_id);
    }
    Box::pin(assert_unavailable_credentials(restored, config, session_id)).await;
}

async fn assert_unavailable_credentials(
    restored: &ServerState,
    config: bcode_config::BcodeConfig,
    session_id: SessionId,
) {
    let owned = bcode_provider_auth::ResolvedAuthProfile {
        profile_name: "go".into(),
        provider_id: "opencode-go".into(),
        owner_plugin_id: PROVIDER.into(),
        profile: config.auth.profiles["go"].clone(),
        source: bcode_provider_auth::AuthProfileSource::Declarative,
    };
    // A present but empty required secret is rejected before model-change publication.
    bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
        &owned,
        "opencode-go",
        PROVIDER,
        &method(),
    )
    .unwrap()
    .replace_owned(BTreeMap::from([("api_key".into(), String::new())]))
    .unwrap();
    assert!(
        set(
            restored,
            session_id,
            &config,
            Some(PROVIDER.into()),
            "glm-5".into(),
            "go".into()
        )
        .await
        .is_err()
    );
    assert!(
        materialize(restored, &config, PROVIDER, "glm-5", "go")
            .await
            .is_err()
    );
    assert_eq!(
        restored
            .sessions
            .current_runtime_selection(session_id)
            .await
            .unwrap()
            .account_reference
            .as_deref(),
        Some("go")
    );
    let mut removed = config;
    removed.auth.profiles.remove("go");
    assert!(
        materialize(restored, &removed, PROVIDER, "glm-5", "go")
            .await
            .is_err()
    );
    assert!(
        set(
            restored,
            session_id,
            &removed,
            Some(PROVIDER.into()),
            "glm-5".into(),
            "missing".into()
        )
        .await
        .is_err()
    );
    assert_eq!(
        restored
            .sessions
            .current_runtime_selection(session_id)
            .await
            .unwrap()
            .account_reference
            .as_deref(),
        Some("go")
    );
}

/// A session in `root` whose selection is the `go` account, and the launch provenance of a
/// client whose configuration file authorizes it.
async fn account_recipe_fixture(
    root: &std::path::Path,
    config: &bcode_config::BcodeConfig,
) -> (
    std::sync::Arc<ServerState>,
    SessionId,
    bcode_config::ConfigLaunchContext,
) {
    let path = root.join("original.toml");
    std::fs::write(
        &path,
        bcode_config::encode_effective_config(config).unwrap(),
    )
    .unwrap();
    let launch = bcode_config::ConfigLaunchContext {
        recovery_sources: Some(bcode_config::recovery::ConfigRecoverySources {
            cwd: root.to_owned(),
            exclusive_config_path: Some(path),
            ..Default::default()
        }),
        ..Default::default()
    };
    let sessions = bcode_session::SessionManager::persistent(root.join("sessions")).unwrap();
    let session_id = sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id;
    let state = std::sync::Arc::new(fixture_state(sessions, config.clone()));
    set(
        &state,
        session_id,
        config,
        Some(PROVIDER.into()),
        "glm-5".into(),
        "go".into(),
    )
    .await
    .unwrap();
    (state, session_id, launch)
}

/// A queued submission on an account-bound session records the account in its recovery
/// recipe, and replay after the daemon lost every client resolves that same account again.
#[tokio::test]
async fn account_recipes_replay_the_same_account_and_are_unavailable_once_it_is_gone() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let (state, session_id, launch) = account_recipe_fixture(root.path(), &config).await;
    let selection = crate::session_model_selection(&state, session_id).await;
    let descriptor = crate::capture_submission_execution_descriptor(
        &state,
        session_id,
        &selection,
        &config,
        &bcode_session_models::TurnExecutionOptions::default(),
        Some(&launch),
    )
    .await
    .expect("an account selection has a recovery recipe");
    assert_eq!(descriptor.version, 2);
    assert_eq!(descriptor.account_reference.as_deref(), Some("go"));
    let recipe = descriptor.recovery_recipe.as_ref().unwrap();
    assert_eq!(
        (
            &recipe.model_profile,
            &recipe.auth_profile,
            &recipe.auth_pool
        ),
        (&None, &None, &None),
        "the account is the whole auth policy"
    );
    let encoded = serde_json::to_string(&descriptor).unwrap();
    assert!(!encoded.contains("fixture-go-secret"), "secret-free");
    assert_eq!(
        serde_json::from_str::<bcode_session_models::SubmissionExecutionDescriptor>(&encoded)
            .unwrap(),
        descriptor
    );

    // Replay resolves the configuration from its sources and routes the same account.
    let replayed = crate::resolve_submission_context(&state, session_id, &descriptor)
        .await
        .unwrap();
    assert_eq!(
        replayed.provider_context.account_reference.as_deref(),
        Some("go")
    );
    assert!(replayed.provider_context.auth.is_none());
    crate::verify_submission_model_target(&state, &descriptor, &replayed)
        .await
        .unwrap();
    // The replayed context authorizes the session's account exactly as its turn does.
    let mut turn_selection = selection.clone();
    assert!(
        authorized_turn_config(
            &state,
            session_id,
            Some(&replayed),
            &mut turn_selection,
            u64::MAX
        )
        .await
        .unwrap()
        .is_some()
    );
    // Request-only recipes never stand in for a session's verified account.
    assert!(
        crate::execution_recipe_runtime_context(
            &descriptor,
            root.path(),
            &state.startup_config.config_recovery
        )
        .is_err()
    );

    // Once the account's credentials are gone, the input stays pending as unavailable.
    std::fs::remove_file(root.path().join("go")).unwrap();
    assert_eq!(
        crate::resolve_submission_context(&state, session_id, &descriptor)
            .await
            .unwrap_err(),
        bcode_session_models::SubmissionContextIssue::Unavailable
    );
    state.sessions.shutdown_catalog_updates().await;
}

/// Run one operation of the host's credential refresh service as the account's provider does.
fn refresh<E: bcode_model::host_operation::TypedServiceEndpoint>(
    config: &bcode_config::BcodeConfig,
    request: &E::Request,
) -> E::Response
where
    E::Response: serde::de::DeserializeOwned,
{
    use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
    let methods = [method()];
    match bcode_provider_auth::operations::resolve_refresh_service_request_with_custody(
        config,
        &bcode_config::RuntimeAuthSubscriptions::default(),
        PROVIDER,
        |_| {
            Some(
                bcode_provider_auth::operations::RegisteredAuthProviderOwner {
                    plugin_id: PROVIDER,
                    methods: &methods,
                },
            )
        },
        &NestedCall::new::<E>(request).unwrap(),
        None,
    ) {
        ServiceOutcome::Responded { response } => {
            bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response).unwrap()
        }
        other => panic!("{} failed: {other:?}", E::OPERATION.as_str()),
    }
}

/// Start a refresh of the `go` account's credentials, which fences its vault until the attempt it
/// returns is committed.
fn begin_refresh(config: &bcode_config::BcodeConfig) -> String {
    use bcode_provider_auth_models::host_contract::client;
    refresh::<client::BeginRefreshEndpoint>(
        config,
        &client::BeginRefreshRequest {
            request: bcode_provider_auth_models::AuthRefreshBeginRequest {
                schema_version: 1,
                provider_id: "opencode-go".into(),
                profile: "go".into(),
                credentials: BTreeMap::from([("api_key".into(), Some("fixture-go-secret".into()))]),
                staged: None,
            },
        },
    )
    .attempt
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_being_refreshed_is_waited_for() {
    use bcode_provider_auth_models::host_contract::client;
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let (state, _, _) = account_recipe_fixture(root.path(), &config).await;
    let attempt = begin_refresh(&config);
    let refreshing = config.clone();
    let finish = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(700));
        refresh::<client::CommitRefreshEndpoint>(
            &refreshing,
            &client::CommitRefreshRequest {
                request: bcode_provider_auth_models::AuthRefreshCommitRequest {
                    schema_version: 1,
                    provider_id: "opencode-go".into(),
                    profile: "go".into(),
                    attempt,
                    credentials: BTreeMap::from([(
                        "api_key".into(),
                        Some("rotated-go-secret".into()),
                    )]),
                },
            },
        );
    });
    let context = materialize(&state, &config, PROVIDER, "glm-5", "go")
        .await
        .unwrap();
    finish.join().unwrap();
    assert_eq!(
        context.auth.unwrap().credentials["api_key"].value,
        "rotated-go-secret"
    );
    state.sessions.shutdown_catalog_updates().await;
}

#[tokio::test]
async fn a_child_refused_during_a_refresh_says_why_and_that_it_may_retry() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let (state, session_id, _) = account_recipe_fixture(root.path(), &config).await;
    begin_refresh(&config);
    let child = state
        .sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let selection = crate::session_model_selection(&state, session_id).await;
    let mut runtime = caller(&config);
    runtime.selected_provider_plugin_id = selection.provider_plugin_id;
    runtime.selected_model_id = selection.model_id;
    runtime.provider_context = selection.provider_context;
    let failure = crate::session_spawning::bind_inherited_account(&state, child, Some(&runtime))
        .await
        .unwrap();
    assert_eq!(failure.code, crate::session_spawning::ACCOUNT_BUSY);
    assert!(
        failure.message.contains("credential refresh"),
        "{}",
        failure.message
    );
    assert!(!failure.message.contains("secret"), "{}", failure.message);
    assert!(
        !failure
            .message
            .contains(root.path().to_string_lossy().as_ref())
    );
    // An account the configuration does not have is not transient.
    runtime.provider_context.account_reference = Some("not-owned".into());
    let failure = crate::session_spawning::bind_inherited_account(&state, child, Some(&runtime))
        .await
        .unwrap();
    assert_eq!(failure.code, "session_spawn_selection_unavailable");
    state.sessions.shutdown_catalog_updates().await;
}

/// What a caller that repeats a spawn after [`crate::session_spawning::ACCOUNT_BUSY`] relies on:
/// the identical request finds the child the refused one made, and admits its one turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_refused_as_busy_is_admitted_when_repeated() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let (state, parent, _) = account_recipe_fixture(root.path(), &config).await;
    let attempt = begin_refresh(&config);
    let selection = crate::session_model_selection(&state, parent).await;
    let mut runtime = caller(&config);
    runtime.selected_provider_plugin_id = selection.provider_plugin_id;
    runtime.selected_model_id = selection.model_id;
    runtime.provider_context = selection.provider_context;
    let child = SessionId::new();
    let request = bcode_session_models::SessionSpawnRequest {
        version: 1,
        creation: bcode_session_models::SessionChildCreateRequest {
            child_id: child,
            parent_id: parent,
            name: Some("child".into()),
            working_directory: root.path().to_path_buf(),
        },
        worktree_directory: None,
        input: "work".into(),
        admission: bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test.workflow".into(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("step".into()),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        },
        auth_profile: None,
        managed: None,
        delegation: None,
    };
    let client = ClientId::new();
    state
        .set_client_runtime_context(client, Some(runtime))
        .await;
    let spawn = || crate::session_spawning::spawn(&state, client, request.clone());
    let refused = Box::pin(spawn()).await;
    assert_eq!(
        refused.failure.map(|failure| failure.code).as_deref(),
        Some(crate::session_spawning::ACCOUNT_BUSY)
    );
    assert!(refused.admission.is_none());
    refresh::<bcode_provider_auth_models::host_contract::client::CommitRefreshEndpoint>(
        &config,
        &bcode_provider_auth_models::host_contract::client::CommitRefreshRequest {
            request: bcode_provider_auth_models::AuthRefreshCommitRequest {
                schema_version: 1,
                provider_id: "opencode-go".into(),
                profile: "go".into(),
                attempt,
                credentials: BTreeMap::from([("api_key".into(), Some("fixture-go-secret".into()))]),
            },
        },
    );
    let admitted = Box::pin(spawn()).await;
    assert_eq!(admitted.failure, None);
    assert_eq!(admitted.session.map(|session| session.id), Some(child));
    let Some(bcode_session_models::TurnAdmission::Accepted(first)) = admitted.admission else {
        panic!("the repeated spawn is admitted: {:?}", admitted.admission);
    };
    let again = Box::pin(spawn()).await;
    let Some(bcode_session_models::TurnAdmission::Existing(same)) = again.admission else {
        panic!("the turn is admitted once: {:?}", again.admission);
    };
    assert_eq!(first.turn_id, same.turn_id);
    state.sessions.shutdown_catalog_updates().await;
}

/// A restarted daemon has no record of who verified the parent's account, but the parent's last
/// turn stored how to reproduce that configuration.
#[tokio::test]
async fn a_restarted_daemon_passes_the_parents_account_on() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let (state, session_id, launch) = account_recipe_fixture(root.path(), &config).await;
    let selection = crate::session_model_selection(&state, session_id).await;
    assert_eq!(
        crate::native_delegation::child_runtime(&state, session_id, &selection)
            .await
            .unwrap_err()
            .code,
        crate::native_delegation::ACCOUNT_UNAVAILABLE,
        "no turn has verified the account yet"
    );
    let descriptor = crate::capture_submission_execution_descriptor(
        &state,
        session_id,
        &selection,
        &config,
        &bcode_session_models::TurnExecutionOptions::default(),
        Some(&launch),
    )
    .await
    .unwrap();
    let accepted = state
        .sessions
        .accept_submission(
            session_id,
            bcode_session_models::PromptSubmission {
                id: bcode_session_models::SubmissionId("user".into()),
                client_id: ClientId::new(),
                text: "work".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: bcode_session_models::SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId("turn-user".into()),
                },
                execution_descriptor: Some(Box::new(descriptor)),
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    state
        .sessions
        .activate_submission(session_id, accepted.receipt.submission_id)
        .await
        .unwrap();
    let runtime = crate::native_delegation::child_runtime(&state, session_id, &selection)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.provider_context.account_reference.as_deref(),
        Some("go")
    );
    assert!(runtime.config_launch.is_some());
    // The session's account changed since: the recorded turn does not speak for the new one.
    state
        .session_authorized_account_configs
        .lock()
        .await
        .clear();
    let mut other = selection.clone();
    other.provider_context.account_reference = Some("work".into());
    assert_eq!(
        crate::native_delegation::child_runtime(&state, session_id, &other)
            .await
            .unwrap_err()
            .code,
        crate::native_delegation::ACCOUNT_UNAVAILABLE
    );
    state.sessions.shutdown_catalog_updates().await;
}

/// The digest builds before default pruning was fixed recorded: every serialized field except
/// presentation and transport sections. Kept here only as an external compatibility input.
fn digest_written_by_previous_build(config: &bcode_config::BcodeConfig) -> String {
    use sha2::Digest as _;
    let mut value = serde_json::to_value(config).unwrap();
    for section in [
        "tui",
        "client",
        "daemon",
        "onboarding",
        "observability",
        "metrics",
    ] {
        value.as_object_mut().unwrap().remove(section);
    }
    hex::encode(sha2::Sha256::digest(serde_json::to_vec(&value).unwrap()))
}

/// An account binding a previous daemon build recorded is verified again by a restarted daemon
/// for the same caller configuration, and still refused once that configuration changes.
#[tokio::test]
async fn account_bindings_recorded_by_a_previous_build_survive_a_daemon_restart() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let sessions_root = root.path().join("sessions");
    let sessions = bcode_session::SessionManager::persistent(&sessions_root).unwrap();
    let session = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap();
    let previous = fixture_state(sessions, config.clone());
    let current = bcode_config::recovery::execution_fingerprint(&config).unwrap();
    let recorded = digest_written_by_previous_build(&config);
    assert_ne!(recorded, current);
    previous
        .sessions
        .append_event(
            session.id,
            bcode_session_models::SessionEventKind::ModelChanged {
                provider: PROVIDER.into(),
                model: "glm-5".into(),
                selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: Some("go".into()),
                execution_fingerprint: Some(recorded),
            },
        )
        .await
        .unwrap();
    previous.sessions.shutdown_catalog_updates().await;
    drop(previous);

    let sessions = bcode_session::SessionManager::persistent(&sessions_root).unwrap();
    let restarted = fixture_state(sessions, config.clone());
    let selection = crate::session_model_selection(&restarted, session.id).await;
    assert_eq!(
        selection.provider_context.account_reference.as_deref(),
        Some("go")
    );
    // A genuinely changed caller configuration is refused...
    let mut changed = config.clone();
    changed.auth.profiles.remove("work");
    let mut refused = selection.clone();
    assert!(
        authorized_turn_config(
            &restarted,
            session.id,
            Some(&caller(&changed)),
            &mut refused,
            u64::MAX
        )
        .await
        .unwrap_err()
        .contains("reselect the model")
    );
    // ...and so is a different account or model than the binding names.
    let mut other_account = selection.clone();
    other_account.provider_context.account_reference = Some("work".into());
    let mut other_model = selection.clone();
    other_model.model_id = Some("gpt-5".into());
    for mut mismatched in [other_account, other_model] {
        assert!(
            authorized_turn_config(
                &restarted,
                session.id,
                Some(&caller(&config)),
                &mut mismatched,
                u64::MAX
            )
            .await
            .is_err()
        );
    }
    // The unchanged configuration verifies the binding, so its turn runs with the account.
    let mut verified = selection;
    let authorized = authorized_turn_config(
        &restarted,
        session.id,
        Some(&caller(&config)),
        &mut verified,
        u64::MAX,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        bcode_config::recovery::execution_fingerprint(&authorized).unwrap(),
        current
    );
    let context = validate(&restarted, &authorized, PROVIDER, "glm-5", "go")
        .await
        .unwrap();
    assert_eq!(context.account_reference.as_deref(), Some("go"));
    assert_eq!(
        compaction_account_auth(&restarted, session.id)
            .await
            .unwrap()
            .as_deref(),
        Some("go")
    );
    restarted.sessions.shutdown_catalog_updates().await;
    drop(restarted);
}

/// A session bound to the `go` account under `recorded`, and the binding's revision.
async fn bound_session(
    root: &std::path::Path,
    recorded: &bcode_config::BcodeConfig,
) -> (std::sync::Arc<ServerState>, SessionId, u64) {
    let sessions = bcode_session::SessionManager::default();
    let session = sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap();
    let state = std::sync::Arc::new(fixture_state(sessions, recorded.clone()));
    set(
        &state,
        session.id,
        recorded,
        Some(PROVIDER.into()),
        "glm-5".into(),
        "go".into(),
    )
    .await
    .unwrap();
    let revision = state
        .sessions
        .session_model_revision(session.id)
        .await
        .unwrap();
    (state, session.id, revision)
}

/// Admit one interactive submission from a client with `runtime`, returning its trigger event.
async fn admit_from(
    state: &std::sync::Arc<ServerState>,
    session_id: SessionId,
    runtime: Option<crate::ClientRuntimeContext>,
    execution: bcode_session_models::TurnExecutionOptions,
) -> bcode_session_models::SessionEvent {
    let client = ClientId::new();
    state.set_client_runtime_context(client, runtime).await;
    let (_, trigger) = crate::admit_turn(
        state,
        session_id,
        client,
        "continue".into(),
        bcode_session_models::TurnAdmissionMetadata {
            execution,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    trigger.expect("accepted submission")
}

/// Whether the turn `trigger` starts passes the session's execution binding check.
async fn turn_authorized(
    state: &ServerState,
    session_id: SessionId,
    runtime: Option<&crate::ClientRuntimeContext>,
    trigger: &bcode_session_models::SessionEvent,
) -> Result<Option<bcode_config::BcodeConfig>, String> {
    let mut selection =
        crate::submission_bound_model_selection(state, session_id, trigger, runtime.cloned())
            .await
            .unwrap();
    authorized_turn_config(state, session_id, runtime, &mut selection, trigger.sequence).await
}

async fn binding_refresh_notices(state: &ServerState, session_id: SessionId) -> Vec<String> {
    state
        .sessions
        .session_events_range(session_id, 0, u64::MAX, 4096)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            bcode_session_models::SessionEventKind::PluginStatusNote {
                plugin_id,
                note_id,
                text,
                ..
            } if plugin_id == BINDING_REFRESH_NOTICE_SOURCE_ID
                && note_id == BINDING_REFRESH_NOTICE_ID =>
            {
                Some(text)
            }
            _ => None,
        })
        .collect()
}

/// A configuration edit that leaves the selected provider, model and account intact refreshes
/// the binding at admission, before acceptance, so the submitted turn runs and says why.
#[tokio::test]
async fn an_unchanged_selection_is_rebound_when_only_the_configuration_changed() {
    let root = tempfile::tempdir().unwrap();
    let recorded = config(root.path());
    let (state, session_id, bound) = bound_session(root.path(), &recorded).await;
    let mut edited = recorded.clone();
    edited.auth.profiles.remove("work");
    let current = bcode_config::recovery::execution_fingerprint(&edited).unwrap();
    assert_ne!(
        current,
        bcode_config::recovery::execution_fingerprint(&recorded).unwrap()
    );
    let runtime = caller(&edited);
    // Without the refresh, the edited configuration's turn would need a manual reselect.
    let mut before = crate::session_model_selection(&state, session_id).await;
    assert!(
        authorized_turn_config(&state, session_id, Some(&runtime), &mut before, u64::MAX)
            .await
            .unwrap_err()
            .contains("reselect the model")
    );

    let trigger = admit_from(
        &state,
        session_id,
        Some(runtime.clone()),
        bcode_session_models::TurnExecutionOptions::default(),
    )
    .await;

    let refreshed = state
        .sessions
        .session_model_revision(session_id)
        .await
        .unwrap();
    assert!(bound < refreshed && refreshed < trigger.sequence);
    let event = state
        .sessions
        .session_events_range(session_id, refreshed, refreshed, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        event.kind,
        bcode_session_models::SessionEventKind::ModelChanged {
            provider: PROVIDER.into(),
            model: "glm-5".into(),
            selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
            external_auth_binding: None,
            account_reference: Some("go".into()),
            execution_fingerprint: Some(current.clone()),
        }
    );
    let authorized = turn_authorized(&state, session_id, Some(&runtime), &trigger)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bcode_config::recovery::execution_fingerprint(&authorized).unwrap(),
        current
    );
    let notices = binding_refresh_notices(&state, session_id).await;
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("glm-5"));
    assert!(notices[0].contains("configuration changed"));

    // A follow-up from the same configuration finds the binding current: nothing more is recorded.
    admit_from(
        &state,
        session_id,
        Some(runtime),
        bcode_session_models::TurnExecutionOptions::default(),
    )
    .await;
    assert_eq!(
        state
            .sessions
            .session_model_revision(session_id)
            .await
            .unwrap(),
        refreshed
    );
    assert_eq!(binding_refresh_notices(&state, session_id).await.len(), 1);
}

/// A changed model, a removed account and a caller without a verifiable configuration keep the
/// existing reselect error: the binding and the session's history are left untouched.
#[tokio::test]
async fn changed_or_unverifiable_selections_are_not_rebound() {
    let root = tempfile::tempdir().unwrap();
    let recorded = config(root.path());
    let (state, session_id, revision) = bound_session(root.path(), &recorded).await;
    let mut edited = recorded.clone();
    edited.auth.profiles.remove("work");
    let mut without_account = recorded.clone();
    without_account.auth.profiles.remove("go");
    let other_model = bcode_session_models::TurnExecutionOptions {
        model_id: Some("grok-4.7".into()),
        ..Default::default()
    };
    let unchanged = bcode_session_models::TurnExecutionOptions::default;
    let cases = [
        (Some(caller(&edited)), other_model),
        (Some(caller(&without_account)), unchanged()),
        (Some(crate::ClientRuntimeContext::default()), unchanged()),
        (None, unchanged()),
    ];
    for (runtime, execution) in cases {
        let trigger = admit_from(&state, session_id, runtime.clone(), execution).await;
        assert_eq!(
            state
                .sessions
                .session_model_revision(session_id)
                .await
                .unwrap(),
            revision
        );
        assert!(
            turn_authorized(&state, session_id, runtime.as_ref(), &trigger)
                .await
                .is_err()
        );
    }
    // The removed account reports the same reselect error a stale binding always has.
    let runtime = caller(&without_account);
    let trigger = admit_from(
        &state,
        session_id,
        Some(runtime.clone()),
        bcode_session_models::TurnExecutionOptions::default(),
    )
    .await;
    assert!(
        turn_authorized(&state, session_id, Some(&runtime), &trigger)
            .await
            .unwrap_err()
            .contains("reselect the model")
    );
    assert_eq!(
        binding_refresh_notices(&state, session_id).await,
        Vec::<String>::new()
    );
}

/// Select `model` (and `provider`, when given) and return the provider the binding recorded.
async fn select_recorded_provider(
    state: &ServerState,
    config: &bcode_config::BcodeConfig,
    session_id: SessionId,
    provider: Option<&str>,
    model: &str,
) -> String {
    let expected_revision = state
        .sessions
        .session_model_revision(session_id)
        .await
        .unwrap();
    let revision = crate::session_operations::set_model_checked(
        state,
        session_id,
        config,
        crate::session_operations::ModelChange {
            provider_plugin_id: provider.map(str::to_owned),
            model_id: model.to_owned(),
            external_auth_binding: None,
            account_reference: None,
            expected_revision,
        },
    )
    .await
    .unwrap();
    match state
        .sessions
        .session_events_range(session_id, revision, revision, 1)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .kind
    {
        bcode_session_models::SessionEventKind::ModelChanged { provider, .. } => provider,
        other => panic!("expected a model change, got {other:?}"),
    }
}

/// A model-only selection with no configured default provider records the provider its turns run
/// on, so the turn is authorized instead of asking for a reselect that records the same thing.
#[tokio::test]
async fn a_model_only_selection_binds_a_provider_its_turn_verifies() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    assert_eq!(config.resolved_model_selection().provider_plugin_id, None);
    let sessions = bcode_session::SessionManager::default();
    let session_id = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let state = std::sync::Arc::new(fixture_state(sessions, config.clone()));

    // The daemon's only model provider is the one the turn runs on.
    assert_eq!(
        select_recorded_provider(&state, &config, session_id, None, "glm-5").await,
        PROVIDER
    );
    let runtime = caller(&config);
    let trigger = admit_from(
        &state,
        session_id,
        Some(runtime.clone()),
        bcode_session_models::TurnExecutionOptions::default(),
    )
    .await;
    assert!(
        turn_authorized(&state, session_id, Some(&runtime), &trigger)
            .await
            .unwrap()
            .is_some()
    );

    // A model-only change keeps the provider the session explicitly selected.
    assert_eq!(
        select_recorded_provider(
            &state,
            &config,
            session_id,
            Some("bcode.other-provider"),
            "glm-5"
        )
        .await,
        "bcode.other-provider"
    );
    assert_eq!(
        select_recorded_provider(&state, &config, session_id, None, "gpt-5").await,
        "bcode.other-provider"
    );
    drop(state);
}

/// Descriptors written before accounts could be recorded still parse, without an account.
#[test]
fn descriptors_without_an_account_still_parse() {
    let descriptor: bcode_session_models::SubmissionExecutionDescriptor =
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "provider": "provider",
            "model": "model",
            "reasoning": null,
            "model_profile": null,
            "auth_profile": "work",
            "config_identity": "identity",
        }))
        .unwrap();
    assert_eq!(descriptor.account_reference, None);
    assert!(
        !serde_json::to_string(&descriptor)
            .unwrap()
            .contains("account_reference")
    );
}

#[cfg(unix)]
mod daemon_lifecycle;

/// Finish a fixture turn, emitting the evidence that it was dispatched with the account.
async fn account_dispatched(
    events: &TypedServiceEventSink<bcode_model::ProviderTurnEvent>,
) -> bcode_model::RunTurnResponse {
    let evidence = bcode_model::ProviderTurnEvent::TextDelta {
        text: "account-dispatched".into(),
    };
    events.emit(evidence).await.unwrap();
    bcode_model::RunTurnResponse::stopped(bcode_model::StopReason::EndTurn)
}
