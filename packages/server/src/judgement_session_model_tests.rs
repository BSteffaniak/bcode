use bcode_model::ProviderTurnEvent;
use bcode_model::contract::client::RunTurnEndpoint;
use bcode_model::judgement::{
    Answer, Feature, OptionalOperationOutcome, OptionalRequest, OptionalResponse, OptionalRoute,
    Question, Request, State,
};
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation};
use bcode_session_models::{SessionEventKind, SessionId};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const PROVIDER: &str = "bcode.fake-provider";
const PROVIDER_MANIFEST: &str = "id='bcode.fake-provider'\nname='Session judgement fixture'\nversion='0.0.1'\n[[services]]\ninterface_id='model-provider/v1'\nname='Fixture model provider'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// Script that makes the fixture reject the auxiliary request instead of answering.
const PROVIDER_REJECTION: &str = "<provider rejection>";

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCRIPT: Mutex<String> = Mutex::new(String::new());
static CALLS: AtomicUsize = AtomicUsize::new(0);
static PROMPT_OK: AtomicBool = AtomicBool::new(false);

/// Delegates discovery to the fake provider; auxiliary turns emit the scripted answer text.
#[derive(Default)]
struct FixtureProvider;

impl bcode_plugin_sdk::RustPlugin for FixtureProvider {
    fn invoke_service(
        &mut self,
        context: bcode_plugin_sdk::NativeServiceContext,
    ) -> bcode_plugin_sdk::ServiceResponse {
        let auxiliary = (context.request.operation == bcode_model::contract::OP_RUN_TURN.as_str())
            .then(|| bcode_plugin_sdk::decode_endpoint_request::<RunTurnEndpoint>(&context.request))
            .and_then(Result::ok)
            .map(|run| run.request)
            .filter(|request| request.turn_id.contains("-auxiliary-"));
        let Some(request) = auxiliary else {
            return bcode_plugin_sdk::RustPlugin::invoke_service(
                &mut bcode_fake_provider_plugin::FakeProviderPlugin::default(),
                context,
            );
        };
        CALLS.fetch_add(1, Ordering::SeqCst);
        let system = request.system_prompt.clone().unwrap_or_default();
        let user = serde_json::to_string(&request.messages).unwrap();
        PROMPT_OK.store(
            request.tools.is_empty()
                && system.contains("untrusted")
                && user.contains("Did the turn finish the task?")
                && user.contains("remaining work")
                && request
                    .structured_output
                    .as_ref()
                    .is_none_or(|output| output.strict),
            Ordering::SeqCst,
        );
        let text = SCRIPT.lock().unwrap().clone();
        if text == PROVIDER_REJECTION {
            let event = ProviderTurnEvent::Error {
                error: bcode_model::ProviderError {
                    code: "http_400".into(),
                    category: bcode_model::ProviderErrorCategory::InvalidRequest,
                    message: "The model is not supported with this account.".into(),
                    retryable: false,
                    provider_message: Some("raw provider body".into()),
                    failure: None,
                    request_id: None,
                    diagnostic_context: BTreeMap::new(),
                    sources: Vec::new(),
                    retry: None,
                },
            };
            bcode_plugin_sdk::model_provider_service::TurnEvents::new(&context.events)
                .emit(&event)
                .unwrap();
            return bcode_plugin_sdk::endpoint_response::<RunTurnEndpoint>(
                &bcode_model::RunTurnResponse { stop_reason: None },
            );
        }
        for event in [
            ProviderTurnEvent::Usage {
                usage: bcode_model::TokenUsage {
                    input_tokens: Some(40),
                    output_tokens: Some(9),
                    ..bcode_model::TokenUsage::default()
                },
            },
            ProviderTurnEvent::TextDelta { text },
            ProviderTurnEvent::TurnFinished {
                stop_reason: bcode_model::StopReason::EndTurn,
            },
        ] {
            bcode_plugin_sdk::model_provider_service::TurnEvents::new(&context.events)
                .emit(&event)
                .unwrap();
        }
        bcode_plugin_sdk::endpoint_response::<RunTurnEndpoint>(&bcode_model::RunTurnResponse {
            stop_reason: Some(bcode_model::StopReason::EndTurn),
        })
    }
}

struct Fixture {
    state: crate::ServerState,
    session_id: SessionId,
    _root: tempfile::TempDir,
}

async fn fixture(script: &str) -> Fixture {
    *SCRIPT.lock().unwrap() = script.to_owned();
    CALLS.store(0, Ordering::SeqCst);
    PROMPT_OK.store(false, Ordering::SeqCst);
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
        &[bcode_plugin::StaticBundledPlugin::from_definition(
            PROVIDER_MANIFEST,
            || {
                bcode_plugin_sdk::definition::rust_plugin_definition_from_manifest::<
                    FixtureProvider,
                >(
                    PROVIDER_MANIFEST,
                    <FixtureProvider as bcode_plugin_sdk::RustPlugin>::component_registrations(),
                )
                .expect("fixture definition")
            },
        )],
    )
    .unwrap();
    state.selected_provider_plugin_id = Some(PROVIDER.into());
    state.selected_model_id = Some("fake-echo".into());
    Fixture {
        state,
        session_id,
        _root: root,
    }
}

fn request(route: OptionalRoute, feature: Feature) -> OptionalRequest {
    OptionalRequest {
        feature,
        selection: None,
        route,
        request: Request {
            model_id: "auto".into(),
            state: State::Structured(serde_json::json!({
                "final_response": "Done with step one; remaining work: step two.",
            })),
            questions: BTreeMap::from([
                (
                    "finished".into(),
                    Question::YesNo {
                        instructions: "Did the turn finish the task?".into(),
                    },
                ),
                (
                    "next".into(),
                    Question::Choice {
                        instructions: "What should happen next?".into(),
                        options: BTreeMap::from([
                            ("continue".into(), "Continue with remaining work".into()),
                            ("stop".into(), "Stop".into()),
                        ]),
                    },
                ),
                (
                    "progress".into(),
                    Question::Score {
                        instructions: "How much progress was made?".into(),
                        levels: vec!["none".into(), "some".into(), "all".into()],
                    },
                ),
            ]),
        },
    }
}

/// Send one optional-judge call through the settled-turn review bridge.
async fn review_bridge_judge(fixture: &Fixture, input: &OptionalRequest) -> OptionalResponse {
    let judgement = bcode_model::judgement::application_contract::INTERFACE_ID_STR;
    let call = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
        invocation_id: "review".into(),
        request_id: "judge-1".into(),
        route_id: Some(judgement.into()),
        interface_id: judgement.into(),
        operation: bcode_model::judgement::application_contract::OP_OPTIONAL_JUDGE
            .as_str()
            .into(),
        payload: bcode_model::judgement::optional_judge_payload(input.clone()).unwrap(),
    });
    let config = fixture.state.session_config(fixture.session_id).await;
    let deadline = tokio::time::sleep(Duration::from_secs(60));
    tokio::pin!(deadline);
    let (cancellation, interrupt, preempt) = (
        ServiceCancellation::default(),
        ServiceCancellation::default(),
        ServiceCancellation::default(),
    );
    let resolution = Box::pin(crate::settled_turn_observers::answer_judgement_call(
        &fixture.state,
        &config,
        fixture.session_id,
        call,
        &cancellation,
        &mut deadline,
        [&interrupt, &preempt],
    ))
    .await
    .expect("review not interrupted")
    .expect("judgement capability offered");
    let ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded { payload }) =
        resolution
    else {
        panic!("judgement call did not respond: {resolution:?}");
    };
    bcode_model::judgement::read_optional_response_payload(payload).unwrap()
}

async fn assert_no_conversational_history(fixture: &Fixture) {
    let events = fixture
        .state
        .sessions
        .model_context_events(fixture.session_id)
        .await
        .unwrap();
    assert!(
        !events.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::UserMessage { .. }
                | SessionEventKind::AssistantMessage { .. }
                | SessionEventKind::AssistantResponseSegment { .. }
                | SessionEventKind::PositionedAssistantResponseSegment { .. }
        )),
        "session-model judgement must not become conversational history"
    );
}

#[tokio::test]
async fn review_bridge_session_model_route_returns_validated_answers() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(
        r#"{"finished":{"probability":0.2},"next":{"selected":"continue","confidence":0.85},"progress":{"value":1}}"#,
    )
    .await;
    let result = review_bridge_judge(
        &fixture,
        &request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
    )
    .await;
    let response = result.response.expect("validated advice");
    assert_eq!(
        response.answers.get("finished"),
        Some(&Answer::YesNo { probability: 0.2 })
    );
    assert_eq!(
        response.answers.get("next"),
        Some(&Answer::Choice {
            selected: "continue".into(),
            probabilities: None,
            confidence: Some(0.85),
        })
    );
    assert_eq!(
        response.answers.get("progress"),
        Some(&Answer::Score {
            value: 1.0,
            probabilities: None,
            confidence: None,
        })
    );
    let observation = result.observation.unwrap();
    assert_eq!(observation.outcome, OptionalOperationOutcome::Advice);
    assert_eq!(observation.inference_invocations, 1);
    assert_eq!(observation.effective_provider.as_deref(), Some(PROVIDER));
    assert_eq!(observation.effective_model.as_deref(), Some("fake-echo"));
    assert_eq!(
        observation.inference_usage,
        Some(bcode_model::judgement::Usage {
            input_tokens: 40,
            output_tokens: 9,
        })
    );
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert!(PROMPT_OK.load(Ordering::SeqCst), "bounded tool-free prompt");
    assert_no_conversational_history(&fixture).await;
    drop(fixture);
    drop(guard);
}

#[tokio::test]
async fn malformed_or_invalid_session_model_answers_fail_closed() {
    let guard = TEST_LOCK.lock().await;
    for script in [
        "I think the turn should continue.",
        // Option outside the requested set.
        r#"{"finished":{"probability":0.2},"next":{"selected":"maybe","confidence":0.5},"progress":{"value":1}}"#,
        // Probability out of range.
        r#"{"finished":{"probability":1.5},"next":{"selected":"stop","confidence":0.5},"progress":{"value":1}}"#,
        // Score beyond the last rubric level.
        r#"{"finished":{"probability":0.5},"next":{"selected":"stop","confidence":0.5},"progress":{"value":3}}"#,
        // Missing question.
        r#"{"finished":{"probability":0.5},"next":{"selected":"stop","confidence":0.5}}"#,
    ] {
        let fixture = fixture(script).await;
        let result = review_bridge_judge(
            &fixture,
            &request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
        )
        .await;
        assert_eq!(result.response, None, "{script}");
        let observation = result.observation.unwrap();
        assert_eq!(
            observation.outcome,
            OptionalOperationOutcome::InferenceFailed,
            "{script}"
        );
        assert_eq!(observation.inference_invocations, 1);
        assert_eq!(observation.inference_usage, None);
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        drop(fixture);
    }
    drop(guard);
}

#[tokio::test]
async fn session_model_failures_explain_why_no_advice_was_given() {
    let guard = TEST_LOCK.lock().await;
    for (script, expected) in [
        (PROVIDER_REJECTION, "http_400: The model is not supported"),
        (
            "I think the turn should continue.",
            "not the requested JSON object",
        ),
    ] {
        let fixture = fixture(script).await;
        let result = review_bridge_judge(
            &fixture,
            &request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
        )
        .await;
        assert_eq!(result.response, None, "{script}");
        let observation = result.observation.unwrap();
        assert_eq!(
            observation.outcome,
            OptionalOperationOutcome::InferenceFailed
        );
        let failure = observation.failure.expect("failure explained");
        assert!(failure.contains(expected), "{script}: {failure}");
        assert!(!failure.contains("raw provider body"), "{failure}");
        drop(fixture);
    }
    drop(guard);
}

#[tokio::test]
async fn disabled_feature_makes_no_session_model_call() {
    let guard = TEST_LOCK.lock().await;
    let mut fixture = fixture(r#"{"finished":{"probability":0.2}}"#).await;
    fixture.state.startup_config.judgement.progress_monitoring = bcode_config::JudgementMode::Off;
    let result = review_bridge_judge(
        &fixture,
        &request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
    )
    .await;
    assert_eq!(result.response, None);
    let observation = result.observation.unwrap();
    assert_eq!(observation.outcome, OptionalOperationOutcome::Disabled);
    assert_eq!(observation.inference_invocations, 0);
    drop(fixture);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    drop(guard);
}

#[tokio::test]
async fn session_model_route_is_unavailable_outside_session_bound_reviews() {
    let guard = TEST_LOCK.lock().await;
    let fixture = fixture(
        r#"{"finished":{"probability":0.2},"next":{"selected":"continue","confidence":0.85},"progress":{"value":1}}"#,
    )
    .await;
    let config = fixture.state.session_config(fixture.session_id).await;
    let general = crate::plugin_operations::judge_correlated_optional(
        &fixture.state,
        &config,
        request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
        None,
    )
    .await;
    let application = fixture
        .state
        .optional_judgement
        .judge(
            &fixture.state,
            request(OptionalRoute::SessionModel, Feature::ProgressMonitoring),
        )
        .await;
    for result in [general, application] {
        assert_eq!(result.response, None);
        let observation = result.observation.unwrap();
        assert_eq!(observation.outcome, OptionalOperationOutcome::Unavailable);
        assert_eq!(observation.inference_invocations, 0);
        assert_eq!(observation.discovery_invocations, 0);
    }
    drop(fixture);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    drop(guard);
}
