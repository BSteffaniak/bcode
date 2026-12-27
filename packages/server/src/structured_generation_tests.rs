//! Named generations over real IPC, against a provider that is scripted by model.

// Each test's fixture owns the daemon and its socket for the whole test on purpose.
#![allow(clippy::significant_drop_tightening)]

use super::*;
use crate::test_model_provider::{TurnEvents, TurnFixture, bundled};
use bcode_client::{BcodeClient, ClientError};
use bcode_fake_provider_plugin::FakeProviderPlugin;
use bcode_model::{
    ModelTurnRequest, ProviderError, ProviderErrorCategory, ProviderTurnEvent, RunTurnResponse,
    StopReason, TokenUsage,
};
use bcode_plugin_sdk::generation::PluginStructuredGenerationControl;
use bmux_plugin_sdk::author::{self, Call};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

const PROVIDER: &str = "bcode.fake-provider";
const MANIFEST: &str = "id='bcode.fake-provider'\nname='Structured generation fixture'\nversion='0.0.1'\n[[services]]\ninterface_id='model-provider/v1'\nname='Fixture model provider'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
/// The configured model, which must never answer for a named one.
const CONFIGURED: &str = "fake-echo";
const SMALL: &str = "vendor/small";
const MODELS: [&str; 10] = [
    SMALL,
    "denied",
    "signed-out",
    "used-up",
    "slow",
    "wordy",
    "unstructured",
    "unheard",
    "unlimited",
    "cut-off",
];

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The requests that reached the provider, in order.
static REQUESTS: Mutex<Vec<ModelTurnRequest>> = Mutex::new(Vec::new());

#[derive(Default)]
struct FixtureProvider;

fn refusal(code: &str, category: ProviderErrorCategory) -> ProviderTurnEvent {
    ProviderTurnEvent::Error {
        error: ProviderError {
            code: code.into(),
            category,
            message: format!("the provider says {code}"),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        },
    }
}

fn denial(model_id: &str) -> ProviderTurnEvent {
    ProviderTurnEvent::ModelAvailability {
        observation: bcode_model::ModelAvailabilityObservation {
            model_id: model_id.to_owned(),
            status: bcode_model::ModelCheckStatus::AccountDenied,
            reason: bcode_model::ModelCheckReason::ProviderSurfaceUnsupported,
            scope: bcode_model::ModelCheckScope {
                target: bcode_model::ModelCatalogSupportHint {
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
    }
}

fn answer(text: String) -> Vec<ProviderTurnEvent> {
    vec![
        ProviderTurnEvent::Usage {
            usage: TokenUsage {
                input_tokens: Some(1_000),
                output_tokens: Some(100),
                total_tokens: Some(1_100),
                ..TokenUsage::default()
            },
        },
        ProviderTurnEvent::TextDelta { text },
        ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        },
    ]
}

/// The provider of the catalog that the fixture's models are looked up in.
const CATALOG: &str = "opencode-go";

/// A model that the catalog lists without saying that it gives structured output.
fn undeclared() -> String {
    let catalog = bcode_model_catalog::ModelCatalog::load_bundled().unwrap();
    let mut models = catalog.provider(CATALOG).unwrap().models.iter();
    let model = models.find(|(_, model)| !model.capabilities.structured_outputs);
    model.expect("a model without the claim").0.clone()
}

impl TurnFixture for FixtureProvider {
    const MANIFEST: &'static str = MANIFEST;

    fn adjust_models(list: &mut bcode_model::ModelList) {
        for id in MODELS {
            let mut model = list.models[0].clone();
            id.clone_into(&mut model.model_id);
            model.is_default = false;
            let unsupported = || bcode_model::CapabilitySupport::Unsupported {
                source: bcode_model::CapabilitySource::BundledCatalog,
                reason: "not here".into(),
            };
            match id {
                "unstructured" => {
                    model.feature_support.structured_output.strict_json_schema = unsupported();
                }
                "unheard" => model.feature_support = bcode_model::ModelFeatureSupport::default(),
                "unlimited" => model.feature_support.parameters.max_output_tokens = unsupported(),
                _ => {}
            }
            if id == SMALL {
                model.pricing = serde_json::from_value(serde_json::json!({
                    "currency": "USD",
                    "unit": "per_million_tokens",
                    "input": {"micros": 1_000_000},
                    "output": {"micros": 5_000_000},
                    "source": "provider_api",
                }))
                .expect("pricing");
            }
            list.models.push(model);
        }
        let mut listed = list.models[0].clone();
        listed.model_id = undeclared();
        listed.is_default = false;
        listed.feature_support = bcode_model::ModelFeatureSupport::default();
        list.models.push(listed);
        list.catalog.policy = bcode_model::ModelCatalogPolicy::EnrichOnly {
            provider_id: CATALOG.into(),
            target: None,
            authority: bcode_model::ModelListAuthority::Authoritative,
        };
    }

    async fn run_turn(
        &self,
        _: &FakeProviderPlugin,
        _: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        REQUESTS.lock().unwrap().push(request.clone());
        let script = match request.model_id.as_str() {
            "denied" => vec![
                denial("denied"),
                refusal("http_403", ProviderErrorCategory::InvalidRequest),
            ],
            "signed-out" => vec![refusal("no_credentials", ProviderErrorCategory::Auth)],
            "used-up" => vec![refusal("usage_limit", ProviderErrorCategory::RateLimit)],
            "slow" => {
                let usage = answer(String::new()).swap_remove(0);
                events.emit(usage).await.unwrap();
                let waiter = cancellation.waiter();
                std::future::poll_fn(|cx| waiter.poll_cancelled(cx)).await;
                // The host may have closed the stream along with the call.
                let _ = events.emit(ProviderTurnEvent::Cancelled).await;
                vec![]
            }
            "wordy" => answer(r#"{"place": 7}"#.to_owned()),
            "cut-off" => {
                let mut script = answer(r#"{"place": "#.to_owned());
                script.pop();
                script.push(ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::MaxTokens,
                });
                script
            }
            model => answer(serde_json::json!({"place": model}).to_string()),
        };
        for event in script {
            events.emit(event).await.unwrap();
        }
        Ok(RunTurnResponse::stopped(StopReason::EndTurn))
    }
}

struct Fixture {
    client: BcodeClient,
    state: Arc<ServerState>,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
    _root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        REQUESTS.lock().unwrap().clear();
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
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
        state.selected_model_id = Some(CONFIGURED.into());
        let model = &mut state.startup_config.model;
        model.aliases.insert(
            "haiku".into(),
            serde_json::from_value(serde_json::json!({
                "model_id": SMALL,
                "request": {"style": "short"},
            }))
            .unwrap(),
        );
        model.profiles.insert(
            "cheap".into(),
            bcode_config::ModelProfileConfig {
                provider_plugin_id: PROVIDER.into(),
                model_id: Some("haiku".into()),
                settings: BTreeMap::from([("region".into(), "here".into())]),
                ..bcode_config::ModelProfileConfig::default()
            },
        );
        model.profiles.insert(
            "elsewhere".into(),
            bcode_config::ModelProfileConfig {
                provider_plugin_id: "bcode.disabled".into(),
                model_id: Some(SMALL.into()),
                ..bcode_config::ModelProfileConfig::default()
            },
        );
        let state = Arc::new(state);
        let directory = crate::tests::test_socket_dir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.path().join("server.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(crate::tests::serve_runtime_test_clients(
            listener,
            Arc::clone(&state),
            stopped,
        ));
        Self {
            client: BcodeClient::new(endpoint),
            state,
            stop,
            server,
            _directory: directory,
            _root: root,
        }
    }

    async fn ask(
        &self,
        request: PluginStructuredGenerationRequest,
    ) -> Result<PluginStructuredGenerationResult, ClientError> {
        self.client
            .generate_structured_output(request, PluginStructuredGenerationControl::default())
            .await
    }

    async fn failure(&self, request: PluginStructuredGenerationRequest) -> Failure {
        match self.ask(request).await.expect_err("no answer") {
            ClientError::StructuredGeneration(failure) => failure,
            error => panic!("untyped failure: {error}"),
        }
    }

    /// The use that accounting has for a session: model, and tokens read and written.
    async fn recorded(&self, session_id: SessionId) -> Vec<(String, Option<u32>, Option<u32>)> {
        self.state
            .sessions
            .session_usage_page(
                session_id,
                bcode_session_models::SessionUsageQuery {
                    range: bcode_session_models::SessionCostRange {
                        from_timestamp_ms: 0,
                        to_timestamp_ms: i64::MAX.unsigned_abs(),
                    },
                    after: None,
                    limit: 16,
                    generation: None,
                },
            )
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| {
                (
                    entry.usage.request.unwrap().effective_model_id,
                    entry.usage.input_tokens,
                    entry.usage.output_tokens,
                )
            })
            .collect()
    }

    async fn close(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(10), self.server)
            .await
            .expect("the server stops")
            .unwrap();
    }
}

fn request(model: Option<&str>) -> PluginStructuredGenerationRequest {
    PluginStructuredGenerationRequest {
        source_session_id: None,
        session_name: "judge".into(),
        system_prompt: "Choose a place.".into(),
        prompt: "Which place?".into(),
        output_name: "choice".into(),
        output_schema: serde_json::json!({
            "type": "object",
            "properties": {"place": {"type": "string"}},
            "required": ["place"],
            "additionalProperties": false,
        }),
        timeout_ms: 20_000,
        model: model.map(str::to_owned),
        max_output_tokens: None,
    }
}

fn requests() -> Vec<ModelTurnRequest> {
    std::mem::take(&mut *REQUESTS.lock().unwrap())
}

#[tokio::test]
async fn a_named_model_answers_however_the_user_writes_it() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    for name in [SMALL, "haiku", "cheap", "bcode.fake-provider/vendor/small"] {
        let control = PluginStructuredGenerationControl::default();
        let result = fixture
            .client
            .generate_structured_output(
                PluginStructuredGenerationRequest {
                    max_output_tokens: Some(200),
                    ..request(Some(name))
                },
                control.clone(),
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(result.output, serde_json::json!({"place": SMALL}), "{name}");
        assert_eq!(
            result.usage,
            Some(PluginStructuredGenerationUsage {
                provider_plugin_id: PROVIDER.into(),
                model_id: SMALL.into(),
                input_tokens: Some(1_000),
                output_tokens: Some(100),
                cost: Some(PluginStructuredGenerationCost {
                    currency: "USD".into(),
                    micros: 1_500,
                }),
            })
        );
        assert_eq!(
            fixture.recorded(control.session_id().unwrap()).await,
            [(SMALL.to_owned(), Some(1_000), Some(100))]
        );
        let [sent] = requests().try_into().expect("one request");
        assert_eq!(sent.tools, [] as [bcode_model::ToolDefinition; 0]);
        assert!(sent.structured_output.is_some_and(|output| output.strict));
        assert_eq!(sent.parameters.max_output_tokens, Some(200));
        // An alias brings its request options, and a profile its settings.
        assert_eq!(
            sent.provider_context.request.contains_key("style"),
            matches!(name, "haiku" | "cheap"),
            "{name}"
        );
        assert_eq!(
            sent.provider_context.settings.contains_key("region"),
            name == "cheap"
        );
    }
    fixture.close().await;
    drop(guard);
}

#[tokio::test]
async fn the_configured_model_answers_a_request_that_names_none() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    let limited = PluginStructuredGenerationRequest {
        max_output_tokens: Some(50),
        ..request(None)
    };
    for (request, limit) in [(request(None), None), (limited, Some(50))] {
        let result = fixture.ask(request).await.unwrap();
        assert_eq!(result.output, serde_json::json!({"place": CONFIGURED}));
        let usage = result.usage.expect("the answer tells its model");
        assert_eq!(usage.model_id, CONFIGURED);
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(1_000), Some(100))
        );
        let [sent] = requests().try_into().expect("one request");
        // Without options it is the ordinary turn that it always was.
        assert_eq!(sent.turn_id.contains("-auxiliary-"), limit.is_some());
        if limit.is_some() {
            assert_eq!(sent.parameters.max_output_tokens, limit);
        }
    }
    fixture.close().await;
    drop(guard);
}

#[tokio::test]
async fn a_model_that_cannot_answer_says_why_and_no_other_is_asked() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    let undeclared = undeclared();
    for (name, kind, asked) in [
        (
            undeclared.as_str(),
            FailureKind::StructuredOutputUnsupported,
            false,
        ),
        ("nowhere", FailureKind::ModelUnavailable, false),
        ("bcode.disabled/small", FailureKind::ModelUnavailable, false),
        ("elsewhere", FailureKind::ModelUnavailable, false),
        (
            "unstructured",
            FailureKind::StructuredOutputUnsupported,
            false,
        ),
        ("unheard", FailureKind::ModelUnavailable, false),
        ("denied", FailureKind::Refused, true),
        ("signed-out", FailureKind::NotSignedIn, true),
        ("used-up", FailureKind::OutOfUsage, true),
        ("wordy", FailureKind::InvalidOutput, true),
        ("cut-off", FailureKind::InvalidOutput, true),
    ] {
        let failure = fixture.failure(request(Some(name))).await;
        assert_eq!(failure.kind, kind, "{name}: {failure}");
        assert_ne!(failure.message, "");
        let asked: &[&str] = if asked { &[name] } else { &[] };
        let models: Vec<_> = requests().into_iter().map(|sent| sent.model_id).collect();
        assert_eq!(models, asked);
    }
    fixture.close().await;
    drop(guard);
}

#[tokio::test]
async fn a_slow_or_cancelled_generation_ends_and_its_use_still_counts() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    for (cancel, kind) in [
        (false, FailureKind::TimedOut),
        (true, FailureKind::Cancelled),
    ] {
        let mut timeout_ms = if cancel { 60_000 } else { 1_500 };
        let control = loop {
            let control = PluginStructuredGenerationControl::default();
            let generation = fixture.client.generate_structured_output(
                PluginStructuredGenerationRequest {
                    timeout_ms,
                    ..request(Some("slow"))
                },
                control.clone(),
            );
            let stop = async {
                while cancel && REQUESTS.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if cancel {
                    control.cancel();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(90), async {
                tokio::join!(generation, stop)
            })
            .await
            .expect("the generation ends");
            let Err(ClientError::StructuredGeneration(failure)) = result else {
                panic!("unexpected {result:?}");
            };
            assert_eq!(failure.kind, kind);
            // On a busy machine the time may run out before the model is asked, and nothing was
            // used then.
            if cancel || !REQUESTS.lock().unwrap().is_empty() {
                break control;
            }
            timeout_ms *= 3;
            assert!(timeout_ms < 60_000, "the model was never asked");
        };
        // The daemon hears of it from the closed connection, and settles the provider call.
        let session_id = control.session_id().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.recorded(session_id).await
                != [("slow".to_owned(), Some(1_000), Some(100))]
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the use is recorded");
        assert_eq!(requests().len(), 1);
    }
    fixture.close().await;
    drop(guard);
}

#[tokio::test]
async fn an_unacceptable_request_is_refused_before_any_model_is_asked() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    let named = || request(Some(SMALL));
    for unacceptable in [
        request(Some("  ")),
        PluginStructuredGenerationRequest {
            max_output_tokens: Some(0),
            ..named()
        },
        // The limit would be dropped on the way to this model.
        PluginStructuredGenerationRequest {
            max_output_tokens: Some(200),
            ..request(Some("unlimited"))
        },
        PluginStructuredGenerationRequest {
            timeout_ms: MAX_GENERATION_TIMEOUT_MS + 1,
            ..named()
        },
        PluginStructuredGenerationRequest {
            output_schema: serde_json::json!({"type": "no such type"}),
            ..named()
        },
    ] {
        let failure = fixture.failure(unacceptable).await;
        assert_eq!(failure.kind, FailureKind::InvalidRequest, "{failure}");
    }
    assert_eq!(requests(), [] as [ModelTurnRequest; 0]);
    fixture.ask(request(Some("unlimited"))).await.unwrap();
    assert_eq!(requests().len(), 1);
    fixture.close().await;
    drop(guard);
}

#[tokio::test]
async fn an_unreadable_client_configuration_is_not_replaced_by_another() {
    let guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new();
    let runtime = crate::ClientRuntimeContext {
        effective_config_toml: Some(Box::new("[broken".into())),
        ..crate::ClientRuntimeContext::default()
    };
    let failure = generate(
        &fixture.state,
        Some(runtime),
        SessionId::new(),
        request(Some("haiku")),
        ServiceCancellation::default(),
    )
    .await
    .expect_err("no answer");
    assert_eq!(failure.kind, FailureKind::Failed, "{failure}");
    assert_eq!(requests(), [] as [ModelTurnRequest; 0]);
    fixture.close().await;
    drop(guard);
}
