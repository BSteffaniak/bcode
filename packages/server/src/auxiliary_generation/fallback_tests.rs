//! A configured auxiliary model the provider rejects falls back to the session's own binding.

use crate::test_model_provider::{TurnEvents, TurnFixture, bundled};
use bcode_fake_provider_plugin::FakeProviderPlugin;
use bcode_model::contract::v1::ModelProvider as _;
use bcode_model::{
    ModelAvailabilityObservation, ModelCatalogSupportHint, ModelCheckReason, ModelCheckScope,
    ModelCheckStatus, ProviderError, ProviderErrorCategory, ProviderTurnEvent,
};
use bcode_model::{ModelTurnRequest, RunTurnResponse};
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::auxiliary_generation::AuxiliaryGenerationRequest;
use bcode_session_models::SessionId;
use bmux_plugin_sdk::author::{self, Call};
use std::collections::BTreeSet;
use std::sync::Mutex;

const PROVIDER: &str = "bcode.fake-provider";
const PROVIDER_MANIFEST: &str = "id='bcode.fake-provider'\nname='Auxiliary fallback fixture'\nversion='0.0.1'\n[[services]]\ninterface_id='model-provider/v1'\nname='Fixture model provider'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
// The fake provider advertises exactly these models; a request for another ID is refused.
/// Served normally.
const WORKING_MODEL: &str = "fake-echo";
/// Rejected with a definitive unsupported-surface classification.
const UNSUPPORTED_MODEL: &str = "fake-cache-prefix";
/// Fails with a transport error that says nothing about the model.
const OFFLINE_MODEL: &str = "fake-cache-explicit";
const PROFILE: &str = "auxiliary-small";

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Model IDs of the auxiliary attempts the fixture received, in order.
static ATTEMPTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The requests of the same attempts.
static REQUESTS: Mutex<Vec<ModelTurnRequest>> = Mutex::new(Vec::new());

/// Delegates discovery to the fake provider and scripts auxiliary turns by model ID.
#[derive(Default)]
struct FixtureProvider;

fn provider_error(code: &str, category: ProviderErrorCategory, message: &str) -> ProviderError {
    ProviderError {
        code: code.into(),
        category,
        message: message.into(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: std::collections::BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

fn scripted_events(model_id: &str) -> Vec<ProviderTurnEvent> {
    match model_id {
        UNSUPPORTED_MODEL => vec![
            ProviderTurnEvent::ModelAvailability {
                observation: ModelAvailabilityObservation {
                    model_id: model_id.to_owned(),
                    status: ModelCheckStatus::Unsupported,
                    reason: ModelCheckReason::ProviderSurfaceUnsupported,
                    scope: ModelCheckScope {
                        target: ModelCatalogSupportHint {
                            provider: "fixture".into(),
                            auth_mode: "subscription".into(),
                            api_surface: "fixture".into(),
                            integration: Some("bcode".into()),
                        },
                        profile: None,
                        endpoint_fingerprint: "endpoint".into(),
                        account_fingerprint: "account".into(),
                    },
                    attempt_started_at_ms: 1,
                    attempt_ordinal: 1,
                    observed_at_ms: 2,
                },
            },
            ProviderTurnEvent::Error {
                error: provider_error(
                    "http_400",
                    ProviderErrorCategory::InvalidRequest,
                    "The model is not supported with this account.",
                ),
            },
        ],
        OFFLINE_MODEL => vec![ProviderTurnEvent::Error {
            error: provider_error(
                "connect_failed",
                ProviderErrorCategory::Network,
                "connection refused",
            ),
        }],
        _ => vec![
            ProviderTurnEvent::TextDelta {
                text: format!("answer from {model_id}"),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: bcode_model::StopReason::EndTurn,
            },
        ],
    }
}

impl TurnFixture for FixtureProvider {
    const MANIFEST: &'static str = PROVIDER_MANIFEST;

    async fn run_turn(
        &self,
        fake: &FakeProviderPlugin,
        cx: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        if !request.turn_id.contains("-auxiliary-") {
            return fake.run_turn(cx, request, events, cancellation).await;
        }
        ATTEMPTS.lock().unwrap().push(request.model_id.clone());
        REQUESTS.lock().unwrap().push(request.clone());
        for event in scripted_events(&request.model_id) {
            events.emit(event).await.unwrap();
        }
        Ok(RunTurnResponse::stopped(bcode_model::StopReason::EndTurn))
    }
}

struct Fixture {
    state: crate::ServerState,
    session_id: SessionId,
    _root: tempfile::TempDir,
}

/// A session on `session_model` whose configured auxiliary profile selects `profile_model`.
async fn fixture(profile_model: &str, session_model: &str) -> Fixture {
    ATTEMPTS.lock().unwrap().clear();
    REQUESTS.lock().unwrap().clear();
    let root = tempfile::tempdir().unwrap();
    let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
    let session_id = sessions
        .create_session(None, root.path().to_path_buf())
        .await
        .unwrap()
        .id;
    let mut state = crate::tests::test_server_state(sessions);
    state.plugins = crate::tests::load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from([PROVIDER.into()]),
            disabled: BTreeSet::new(),
        },
        &[bundled::<FixtureProvider>()],
    )
    .unwrap();
    state.selected_provider_plugin_id = Some(PROVIDER.into());
    state.selected_model_id = Some(session_model.into());
    state.startup_config.model.profiles.insert(
        PROFILE.into(),
        bcode_config::ModelProfileConfig {
            provider_plugin_id: PROVIDER.into(),
            model_id: Some(profile_model.into()),
            ..bcode_config::ModelProfileConfig::default()
        },
    );
    Fixture {
        state,
        session_id,
        _root: root,
    }
}

async fn generate(fixture: &Fixture) -> Result<super::AuxiliaryGenerationResult, String> {
    Box::pin(super::generate(
        &fixture.state,
        AuxiliaryGenerationRequest {
            session_id: fixture.session_id,
            model_profile: PROFILE.into(),
            system_prompt: "Summarize the session.".into(),
            prompt: "The user asked for a summary.".into(),
            max_input_tokens: 4_000,
            max_output_tokens: 300,
            timeout_ms: 20_000,
        },
        ServiceCancellation::default(),
    ))
    .await
}

fn attempts() -> Vec<String> {
    ATTEMPTS.lock().unwrap().clone()
}

#[tokio::test]
async fn rejected_configured_model_falls_back_to_the_session_binding() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(UNSUPPORTED_MODEL, WORKING_MODEL).await;
    let result = generate(&fixture).await.expect("session model answers");
    assert_eq!(result.model_id, WORKING_MODEL);
    assert_eq!(result.provider_plugin_id, PROVIDER);
    assert_eq!(result.text, format!("answer from {WORKING_MODEL}"));
    assert_eq!(attempts(), [UNSUPPORTED_MODEL, WORKING_MODEL]);
    drop(fixture);
    drop(guard);
}

#[tokio::test]
async fn working_configured_model_wins_over_the_session_binding() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(WORKING_MODEL, OFFLINE_MODEL).await;
    let result = generate(&fixture).await.expect("configured model answers");
    assert_eq!(result.model_id, WORKING_MODEL);
    assert_eq!(attempts(), [WORKING_MODEL]);
    drop(fixture);
    drop(guard);
}

#[tokio::test]
async fn auxiliary_requests_carry_the_configured_cache_mode() {
    let guard = TEST_LOCK.lock().await;
    for mode in [
        bcode_model::PromptCacheMode::Auto,
        bcode_model::PromptCacheMode::Off,
    ] {
        // The model declares explicit cache points; the fixture fails its turn after recording it.
        let mut fixture = fixture(OFFLINE_MODEL, WORKING_MODEL).await;
        fixture.state.startup_config.model.prompt_cache.mode = mode;
        generate(&fixture).await.expect_err("transport failure");
        let requests = std::mem::take(&mut *REQUESTS.lock().unwrap());
        assert_eq!(requests.len(), 1);
        if mode.is_enabled() {
            assert_eq!(
                requests[0].prompt_cache,
                bcode_model::PromptCacheHints::default()
            );
        } else {
            crate::test_model_provider::assert_caching_is_off(&requests[0]);
        }
    }
    drop(guard);
}

#[tokio::test]
async fn a_picker_keeps_configured_selected_and_session_models_of_its_provider() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture("configured", "selected").await;
    for (provider, model) in [
        (None, "session-default-provider"),
        (Some(PROVIDER), "session"),
        (Some("other.provider"), "other"),
    ] {
        fixture.state.session_model_selections.lock().await.insert(
            SessionId::new(),
            crate::SessionModelSelection {
                provider_plugin_id: provider.map(str::to_owned),
                model_id: Some(model.to_owned()),
                ..crate::SessionModelSelection::default()
            },
        );
    }
    for provider in [None, Some(PROVIDER)] {
        assert_eq!(
            crate::models_in_use(&fixture.state, provider, None, None).await,
            [
                "configured",
                "selected",
                "session",
                "session-default-provider"
            ]
            .map(str::to_owned)
            .into()
        );
    }
    assert_eq!(
        crate::models_in_use(&fixture.state, Some("other.provider"), None, None).await,
        ["other".to_owned()].into()
    );
    drop(guard);
}

#[tokio::test]
async fn failures_unrelated_to_the_model_do_not_fall_back() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(OFFLINE_MODEL, WORKING_MODEL).await;
    let error = generate(&fixture).await.expect_err("transport failure");
    assert!(error.contains("connection refused"), "{error}");
    assert_eq!(attempts(), [OFFLINE_MODEL]);
    drop(fixture);
    drop(guard);
}

#[tokio::test]
async fn an_identical_session_binding_is_not_retried() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(UNSUPPORTED_MODEL, UNSUPPORTED_MODEL).await;
    let error = generate(&fixture).await.expect_err("no usable model");
    assert!(error.contains("not supported"), "{error}");
    assert_eq!(attempts(), [UNSUPPORTED_MODEL]);
    drop(fixture);
    drop(guard);
}

#[tokio::test]
async fn a_failed_fallback_reports_both_causes() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(UNSUPPORTED_MODEL, OFFLINE_MODEL).await;
    let error = generate(&fixture).await.expect_err("no usable model");
    assert!(error.contains("not supported"), "{error}");
    assert!(error.contains("connection refused"), "{error}");
    assert_eq!(attempts(), [UNSUPPORTED_MODEL, OFFLINE_MODEL]);
    drop(fixture);
    drop(guard);
}
