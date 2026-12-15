use bcode_fake_provider_plugin::FakeProviderPlugin;
use bcode_model_provider_runtime::{
    BlockingModelProviderInvoker, ProviderConformanceError, ProviderConformanceOptions,
    ProviderConformanceOutcome, run_provider_conformance_suite, run_turn_in_process,
};
use bcode_plugin_sdk::{
    ConcurrentRustPlugin, NativeServiceContext, PluginConfigContext, ServiceBridge,
    ServiceCancellation, ServiceEventEmitter, ServiceRequest,
};
use std::time::Duration;

#[cfg(feature = "image-fixtures")]
#[test]
fn panel_model_reads_real_pngs_through_public_provider_operations() {
    use bcode_model_provider_runtime::{
        image_fixtures::generate_image_fixture,
        image_verification::{
            ImageVerificationOptions, ImageVerificationOutcome, ImageVerificationSource,
            run_image_verification,
        },
    };
    for source in [
        ImageVerificationSource::User,
        ImageVerificationSource::ToolResult,
    ] {
        let mut invoker = FakePluginInvoker::default();
        let models: bcode_model::ModelList = invoker
            .invoke_json(
                None,
                bcode_model::OP_MODELS,
                &bcode_model::ModelListRequest::default(),
            )
            .expect("models");
        let model = models
            .models
            .into_iter()
            .find(|model| model.model_id == "fake-vision-panels")
            .expect("panel model");
        let fixture = generate_image_fixture(726).expect("fixture");
        let options = ImageVerificationOptions {
            provider_plugin_id: None,
            provider_context: bcode_model::ProviderRequestContext::default(),
            model,
            images: fixture.images,
            source,
            question: fixture.question,
            expected_answer: fixture.expected_answer,
            allow_conversation_storage: false,
            timeout: Duration::from_secs(5),
        };
        let report = run_image_verification(&mut invoker, &options).expect("probe");
        assert!(!report.has_failures(), "{report:?}");
        assert_eq!(report.cases[2].context, ImageVerificationOutcome::Passed);
        assert_eq!(report.cases[4].context, ImageVerificationOutcome::Blocked);
        let mut reversed = options;
        reversed.images.reverse();
        let report = run_image_verification(&mut invoker, &reversed).expect("reversed probe");
        assert!(
            report.has_failures(),
            "reordering pixels must change the answer"
        );
    }
}

/// How the test invoker distorts the fake provider's event stream.
#[derive(Debug, Clone, Copy, Default)]
enum StreamBehavior {
    #[default]
    Normal,
    /// Deliver nothing and hold the call open until it is cancelled.
    Hang,
    OmitTurnStarted,
}

#[derive(Default)]
struct FakePluginInvoker {
    plugin: FakeProviderPlugin,
    stream_behavior: StreamBehavior,
    cancelled_calls: usize,
}

impl FakePluginInvoker {
    fn with_stream_behavior(stream_behavior: StreamBehavior) -> Self {
        Self {
            stream_behavior,
            ..Self::default()
        }
    }
}

impl BlockingModelProviderInvoker for FakePluginInvoker {
    fn run_turn(
        &mut self,
        _provider_plugin_id: Option<&str>,
        request: &bcode_model::ModelTurnRequest,
        cancellation: &ServiceCancellation,
        on_event: &mut (dyn FnMut(bcode_model::ProviderTurnEvent) + Send),
    ) -> Result<bcode_model::RunTurnResponse, String> {
        let behavior = self.stream_behavior;
        let response = if matches!(behavior, StreamBehavior::Hang) {
            while !cancellation.wait_cancelled(Duration::from_millis(1)) {}
            Ok(bcode_model::RunTurnResponse { stop_reason: None })
        } else {
            let mut forward = |event: bcode_model::ProviderTurnEvent| {
                if matches!(behavior, StreamBehavior::OmitTurnStarted)
                    && matches!(event, bcode_model::ProviderTurnEvent::TurnStarted)
                {
                    return;
                }
                on_event(event);
            };
            run_turn_in_process(
                "bcode.fake-provider",
                request,
                cancellation,
                &mut forward,
                |context| self.plugin.invoke_service_concurrent(context),
            )
        };
        if cancellation.is_cancelled() {
            self.cancelled_calls += 1;
        }
        response
    }

    fn invoke_json<Q, R>(
        &mut self,
        _provider_plugin_id: Option<&str>,
        operation: &'static str,
        request: &Q,
    ) -> Result<R, String>
    where
        Q: serde::Serialize,
        R: serde::de::DeserializeOwned,
    {
        let response = self.plugin.invoke_service_concurrent(NativeServiceContext {
            plugin_id: "bcode.fake-provider".to_string(),
            request: ServiceRequest {
                interface_id: bcode_model::MODEL_PROVIDER_INTERFACE_ID.to_string(),
                operation: operation.to_string(),
                payload: serde_json::to_vec(request).map_err(|error| error.to_string())?,
            },
            config: PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        });
        if let Some(error) = response.error {
            return Err(format!("{}: {}", error.code, error.message));
        }
        serde_json::from_slice(&response.payload).map_err(|error| error.to_string())
    }
}

#[test]
fn bundled_fake_provider_passes_reusable_public_conformance_suite() {
    let report = run_provider_conformance_suite(
        &mut FakePluginInvoker::default(),
        &ProviderConformanceOptions::default(),
    )
    .expect("fake provider should satisfy the public provider contract");

    assert_eq!(report.provider.provider_id, "bcode.fake-provider");
    assert_eq!(report.model.model_id, "fake-echo");
    assert!(report.cases.iter().all(|case| {
        case.outcome == ProviderConformanceOutcome::Passed
            || matches!(case.outcome, ProviderConformanceOutcome::Skipped { .. })
    }));
    for required_case in [
        "baseline turn",
        "tool calling",
        "parallel tool calling",
        "structured output",
        "cancellation",
    ] {
        assert!(report.cases.iter().any(|case| {
            case.name == required_case && case.outcome == ProviderConformanceOutcome::Passed
        }));
    }
}

#[test]
fn bundled_fake_cache_models_pass_public_conformance_including_prompt_caching() {
    for model_id in ["fake-cache-explicit", "fake-cache-prefix"] {
        let report = run_provider_conformance_suite(
            &mut FakePluginInvoker::default(),
            &ProviderConformanceOptions {
                model_id: Some(model_id.to_string()),
                ..ProviderConformanceOptions::default()
            },
        )
        .unwrap_or_else(|error| panic!("{model_id} should satisfy the provider contract: {error}"));

        assert_eq!(report.model.model_id, model_id);
        assert!(
            report.cases.iter().all(|case| {
                case.outcome == ProviderConformanceOutcome::Passed
                    || matches!(case.outcome, ProviderConformanceOutcome::Skipped { .. })
            }),
            "{model_id}: {:#?}",
            report.cases
        );
        assert!(
            report.cases.iter().any(|case| {
                case.name == "prompt caching" && case.outcome == ProviderConformanceOutcome::Passed
            }),
            "{model_id} must exercise the prompt caching case: {:#?}",
            report.cases
        );
    }
}

#[test]
fn suite_reports_actionable_case_and_cancels_the_call_after_event_violation() {
    let mut invoker = FakePluginInvoker::with_stream_behavior(StreamBehavior::OmitTurnStarted);
    let error =
        run_provider_conformance_suite(&mut invoker, &ProviderConformanceOptions::default())
            .expect_err("missing TurnStarted must violate the contract");

    assert!(matches!(
        error,
        ProviderConformanceError::Violation {
            case: "baseline turn",
            ref message,
        } if message.contains("TurnStarted must be the first event")
    ));
    assert_eq!(invoker.cancelled_calls, 1);
}

#[test]
fn suite_times_out_actionably_by_cancelling_the_streaming_call() {
    let mut invoker = FakePluginInvoker::with_stream_behavior(StreamBehavior::Hang);
    let options = ProviderConformanceOptions {
        turn_timeout: Duration::from_millis(5),
        ..ProviderConformanceOptions::default()
    };
    let error = run_provider_conformance_suite(&mut invoker, &options)
        .expect_err("a provider call that never terminates must time out");

    assert_eq!(
        error,
        ProviderConformanceError::Timeout {
            case: "baseline turn"
        }
    );
    assert_eq!(invoker.cancelled_calls, 1);
}
