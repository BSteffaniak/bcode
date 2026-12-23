use crate::{ServerState, external_context_for_dispatch, invoke_model_provider_run_turn_at_home};
use bcode_model::ModelTurnRequest;
use bcode_model::contract::v1::ModelProvider;
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::{activation, model_provider_service};
use bcode_provider_auth::external_auth::{ExternalAuthStore, SourceRoots, discover};
use bcode_provider_auth_models::external::{
    AuthExternalCredential, AuthExternalLocation, AuthExternalSource, AuthLiteralTokenPolicy,
};
use bcode_provider_auth_models::{
    AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution, AuthProviderContribution,
    AuthSecretField, AuthSecretValidation,
};
use bcode_session::SessionManager;
use bcode_session_models::SessionId;
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use std::collections::{BTreeMap, BTreeSet};

const PLUGIN: &str = "test.external-dispatch";
const MANIFEST: &str = r#"
id = "test.external-dispatch"
name = "Synthetic External Dispatch"
version = "0.0.1"
[[services]]
interface_id = "model-provider/v1"
name = "Synthetic Provider"
[runtime]
type = "native"
abi_version = 5
library = "test"
"#;

fn declaration() -> AuthProviderContribution {
    AuthProviderContribution {
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: "synthetic".into(),
        display_name: "Synthetic".into(),
        methods: vec![AuthMethodContribution::SecretFields {
            method_id: "api_key".into(),
            display_name: "Synthetic".into(),
            supports_verification: false,
            supports_revocation: false,
            fields: vec![AuthSecretField {
                credential_id: "api_key".into(),
                prompt: "Key".into(),
                storage_key: "KEY".into(),
                optional: false,
                invocation_env: vec![],
                validation: AuthSecretValidation::default(),
                discovery_sources: vec![],
            }],
        }],
        external_sources: vec![AuthExternalSource {
            source_id: "synthetic".into(),
            application: "Synthetic".into(),
            method_id: "api_key".into(),
            location: AuthExternalLocation {
                relative_path: ".synthetic/auth.json".into(),
                root_override: None,
            },
            discriminator: Some(("/type".into(), "api".into())),
            required_absent_pointers: vec![],
            credentials: vec![AuthExternalCredential {
                credential_id: "api_key".into(),
                pointer: "/key".into(),
                optional: false,
            }],
            account_pointer: None,
            literal_policy: AuthLiteralTokenPolicy {
                reject_command_prefix: false,
                reject_dollar_expansions: false,
                reject_whitespace_or_control: true,
                reject_environment_identifier: false,
            },
            expiry: None,
        }],
    }
}

#[derive(Default)]
struct SyntheticProvider;
impl Plugin for SyntheticProvider {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for SyntheticProvider {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &[declaration()]))
    }
}

impl ModelProvider for SyntheticProvider {
    fn capabilities(
        &self,
        _cx: &Call,
        _request: bcode_model::ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ProviderCapabilities>> + Send {
        std::future::ready(Err(model_provider_service::unsupported()))
    }

    fn models(
        &self,
        _cx: &Call,
        _request: bcode_model::ModelListRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ModelList>> + Send {
        std::future::ready(Err(model_provider_service::unsupported()))
    }

    fn validate_config(
        &self,
        _cx: &Call,
        _request: bcode_model::ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ValidateConfigResponse>> + Send {
        std::future::ready(Err(model_provider_service::unsupported()))
    }

    fn startup_model_choices(
        &self,
        _cx: &Call,
        _request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupModelChoicesResponse>> + Send {
        std::future::ready(Ok(bcode_model::StartupModelChoicesResponse {
            choices: vec![bcode_model::StartupRecommendation {
                provider_plugin_id: PLUGIN.into(),
                model_id: "synthetic-model".into(),
                settings: BTreeMap::from([("transport".into(), "synthetic".into())]),
            }],
            routing_settings: ["transport", "base_url", "endpoint", "api_key"]
                .map(Into::into)
                .to_vec(),
        }))
    }

    async fn run_turn(
        &self,
        _cx: &Call,
        request: bcode_model::ModelTurnRequest,
        events: TypedServiceEventSink<bcode_model::ProviderTurnEvent>,
        _cancellation: ServiceCancellation,
    ) -> author::Result<bcode_model::RunTurnResponse> {
        assert_eq!(request.provider_context.settings["transport"], "synthetic");
        let auth = request.provider_context.auth.unwrap();
        // Emit the synthetic key as evidence of the exact bytes received by the provider.
        events
            .emit(bcode_model::ProviderTurnEvent::TextDelta {
                text: auth.credentials["api_key"].value.clone(),
            })
            .await
            .unwrap();
        Ok(bcode_model::RunTurnResponse::stopped(
            bcode_model::StopReason::EndTurn,
        ))
    }

    bcode_plugin_sdk::unsupported_model_operations!(
        startup_readiness,
        startup_recommendation,
        history_capabilities,
        list_history_page,
        load_history_snapshot,
        context_management_capabilities,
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

fn roots(home: &std::path::Path) -> SourceRoots {
    SourceRoots {
        home: home.to_owned(),
        overrides: BTreeMap::new(),
    }
}

struct Fixture {
    home: tempfile::TempDir,
    _state: tempfile::TempDir,
    server: ServerState,
    store: ExternalAuthStore,
    request: ModelTurnRequest,
    candidate: bcode_provider_auth_models::external::ExternalAuthCandidate,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".synthetic")).unwrap();
        std::fs::write(
            home.path().join(".synthetic/auth.json"),
            r#"{"type":"api","key":"synthetic-first"}"#,
        )
        .unwrap();
        let plugin = bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
            crate::test_model_provider::declared::<SyntheticProvider>(MANIFEST)
        });
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from([PLUGIN.into()]),
                disabled: BTreeSet::new(),
            },
            &[plugin],
        )
        .unwrap();
        let mut server =
            crate::tests::test_server_state_with_plugins(SessionManager::default(), plugins);
        server.state_root = state.path().to_path_buf();
        let registered = server
            .plugins
            .auth_provider_registry()
            .providers()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let enabled = registered
            .iter()
            .map(|entry| (entry.plugin_id.as_str(), &entry.contribution))
            .collect::<Vec<_>>();
        let candidate = discover(&roots(home.path()), &enabled).unwrap().remove(0);
        let store = ExternalAuthStore::new(state.path());
        let request = serde_json::from_value(serde_json::json!({
            "session_id": SessionId::new(), "turn_id": "synthetic", "model_id": "synthetic-model",
            "messages": [], "provider_context": {
                "settings": { "transport": "synthetic" },
                "external_auth_binding": candidate.binding_id
            }
        }))
        .unwrap();
        Self {
            home,
            _state: state,
            server,
            store,
            request,
            candidate,
        }
    }

    fn approve(&self) -> bcode_provider_auth_models::external::ExternalAuthGrant {
        let declaration = declaration();
        self.store
            .approve(
                &roots(self.home.path()),
                &[(PLUGIN, &declaration)],
                &self.candidate,
                1,
            )
            .unwrap()
    }

    async fn dispatch(&self, request: &ModelTurnRequest) -> Result<String, String> {
        let invocation = invoke_model_provider_run_turn_at_home(
            &self.server,
            Some(PLUGIN.into()),
            request,
            PluginInvocationScope::Global,
            &bcode_config::BcodeConfig::default(),
            None,
            Some(self.home.path()),
        )
        .await?;
        Ok(crate::tests::run_turn_text(invocation).await)
    }
}

#[tokio::test]
async fn approval_rotation_revocation_reach_real_dispatch_without_retaining_credentials() {
    let fixture = Fixture::new();
    assert!(fixture.dispatch(&fixture.request).await.is_err());
    let grant = fixture.approve();
    assert_eq!(
        fixture.dispatch(&fixture.request).await.unwrap(),
        "synthetic-first"
    );
    std::fs::write(
        fixture.home.path().join(".synthetic/auth.json"),
        r#"{"type":"api","key":"synthetic-rotated"}"#,
    )
    .unwrap();
    assert_eq!(
        fixture.dispatch(&fixture.request).await.unwrap(),
        "synthetic-rotated"
    );
    assert!(fixture.request.provider_context.auth.is_none());
    assert!(fixture.request.provider_context.env.is_empty());
    assert!(fixture.store.revoke(&grant.binding_id).unwrap());
    assert!(fixture.dispatch(&fixture.request).await.is_err());
    drop(fixture);
}

#[tokio::test]
async fn injected_credentials_overrides_and_custom_destinations_never_fall_back() {
    let fixture = Fixture::new();
    fixture.approve();
    for key in ["base_url", "endpoint", "api_key"] {
        let mut request = fixture.request.clone();
        request
            .provider_context
            .settings
            .insert(key.into(), "https://untrusted.invalid".into());
        assert!(fixture.dispatch(&request).await.is_err());
    }
    // A setting the provider does not declare as routing is free to differ.
    let mut request = fixture.request.clone();
    request
        .provider_context
        .settings
        .insert("reasoning_summary".into(), "detailed".into());
    assert_eq!(fixture.dispatch(&request).await.unwrap(), "synthetic-first");
    let mut request = fixture.request.clone();
    request
        .provider_context
        .env
        .insert("KEY".into(), "client-secret".into());
    assert!(fixture.dispatch(&request).await.is_err());
    let mut request = fixture.request.clone();
    request.provider_context.auth_profile = Some("fallback".into());
    assert!(fixture.dispatch(&request).await.is_err());
    let mut request = fixture.request.clone();
    request.model_id = "unapproved-model".into();
    assert!(fixture.dispatch(&request).await.is_err());
    let mut request = fixture.request.clone();
    let material = external_context_for_dispatch(
        &fixture.server,
        Some(PLUGIN),
        &request,
        Some(fixture.home.path()),
    )
    .await
    .unwrap()
    .unwrap();
    request.provider_context.auth = material.auth;
    assert!(fixture.dispatch(&request).await.is_err());
    assert!(
        external_context_for_dispatch(
            &fixture.server,
            None,
            &fixture.request,
            Some(fixture.home.path())
        )
        .await
        .is_err()
    );
    drop(fixture);
}

#[tokio::test]
async fn session_connection_selection_persists_restores_and_fails_closed() {
    let fixture = Fixture::new();
    let binding = fixture.approve().binding_id;
    let session = fixture
        .server
        .sessions
        .create_session(None, fixture.home.path().to_path_buf())
        .await
        .unwrap();
    // A model the provider does not recommend for the approved method changes nothing.
    assert!(matches!(
        crate::session_operations::set_model(
            &fixture.server,
            session.id,
            Some(PLUGIN.into()),
            "unapproved-model".into(),
            Some(binding.clone()),
        )
        .await,
        Err(
            crate::session_operations::SetModelError::ExternalConnection(
                bcode_provider_auth_models::external::ExternalAuthError::DestinationRejected
            )
        )
    ));
    assert_eq!(
        fixture
            .server
            .sessions
            .current_runtime_selection(session.id)
            .await
            .unwrap()
            .external_auth_binding,
        None
    );
    crate::session_operations::set_model(
        &fixture.server,
        session.id,
        Some(PLUGIN.into()),
        "synthetic-model".into(),
        Some(binding.clone()),
    )
    .await
    .unwrap();
    let expected_settings = BTreeMap::from([("transport".into(), "synthetic".into())]);
    let selected = crate::session_model_selection(&fixture.server, session.id).await;
    assert_eq!(
        selected.provider_context.external_auth_binding.as_deref(),
        Some(binding.as_str())
    );
    assert_eq!(selected.provider_context.settings, expected_settings);
    assert!(!selected.native_default);
    // Restoring from the persisted selection, as after a daemon restart, rebuilds the context.
    fixture.server.session_model_selections.lock().await.clear();
    let restored = crate::session_model_selection(&fixture.server, session.id).await;
    assert_eq!(restored.provider_context, selected.provider_context);
    // After revocation the session keeps the connection without routing, so dispatch refuses
    // it instead of switching to another account.
    assert!(fixture.store.revoke(&binding).unwrap());
    fixture.server.session_model_selections.lock().await.clear();
    let revoked = crate::session_model_selection(&fixture.server, session.id).await;
    assert_eq!(
        revoked.provider_context.external_auth_binding.as_deref(),
        Some(binding.as_str())
    );
    assert!(revoked.provider_context.settings.is_empty());
    assert!(revoked.provider_context.auth.is_none());
    drop(fixture);
}
