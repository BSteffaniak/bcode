//! Every option of every request builder takes effect.
//!
//! Options that the provider sees are checked on the captured provider request. Options that
//! steer the loop around the provider are checked on the turn request or by their effect.
#![cfg(feature = "testing")]

use bcode::{
    AgentLoopStopContext, AgentTurnRequest, BcodeError, CancellationToken, FallbackPolicy,
    InMemoryModelResponseCache, MessageRole, ModelContentBlock, ModelMessage, ModelMiddleware,
    ModelResponseCacheStatus, ModelSelector, ObjectStreamItem, ProviderError,
    ProviderErrorCategory, ProviderTurnEvent, RetryPolicy, StopReason, StructuredOutputOptions,
    TextStreamItem, ToolCall, ToolChoice, ToolDefinition, ToolFailurePolicy,
    ToolInvocationResponse, TypedTool, generate_object_builder, generate_text_builder,
    stream_object_builder, stream_text_builder,
    testing::{CapturedProviderRequest, ScriptedProvider, ScriptedProviderTurn},
};
use bcode_model::ModelParameters;
use schemars::JsonSchema;
use serde::Deserialize;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ANSWER: &str = r#"{"value":"done"}"#;

#[derive(Debug, Deserialize, JsonSchema)]
struct Output {
    value: String,
}

fn definition(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: format!("test tool {name}"),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

fn message(role: MessageRole, text: &str) -> ModelMessage {
    ModelMessage {
        role,
        content: vec![ModelContentBlock::Text {
            text: text.to_owned(),
        }],
    }
}

fn parameters() -> ModelParameters {
    ModelParameters {
        temperature: Some(0.25),
        max_output_tokens: Some(77),
        stop_sequences: vec!["stop".to_owned()],
        ..ModelParameters::default()
    }
}

fn failure() -> ProviderError {
    ProviderError {
        code: "overloaded".to_owned(),
        category: ProviderErrorCategory::Overloaded,
        message: "overloaded".to_owned(),
        retryable: true,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: std::collections::BTreeMap::default(),
        sources: Vec::default(),
        retry: None,
    }
}

fn failing_then_answering() -> ScriptedProvider {
    ScriptedProvider::new([
        ScriptedProviderTurn::provider_error(failure()),
        ScriptedProviderTurn::complete_text(ANSWER),
    ])
}

fn calling(tool: &str) -> ScriptedProviderTurn {
    ScriptedProviderTurn::new().events([
        ProviderTurnEvent::TurnStarted,
        ProviderTurnEvent::ToolCallFinished {
            call: ToolCall {
                id: "call".to_owned(),
                name: tool.to_owned(),
                arguments: serde_json::json!({}),
            },
        },
        ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::ToolCall,
        },
    ])
}

/// Middleware that keeps each turn request it sees.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<AgentTurnRequest>>>);

impl Capture {
    fn only(&self) -> AgentTurnRequest {
        let requests = self.0.lock().expect("captured requests");
        assert_eq!(requests.len(), 1, "middleware sees the request once");
        requests[0].clone()
    }
}

impl ModelMiddleware for Capture {
    fn before_request(&self, request: AgentTurnRequest) -> bcode::Result<AgentTurnRequest> {
        self.0
            .lock()
            .expect("captured requests")
            .push(request.clone());
        Ok(request)
    }
}

/// Set every option that all four builders have.
macro_rules! shared_options {
    ($builder:expr, $capture:expr, $cancellation:expr) => {
        $builder
            .model("plugin:chosen-model")
            .system("chosen system")
            .messages(vec![message(MessageRole::User, "first")])
            .message(message(MessageRole::Assistant, "second"))
            .parameters(parameters())
            .metadata("trace", "chosen")
            .timeout(Duration::from_secs(41))
            .cancellation($cancellation.clone())
            .middleware_layer($capture.clone())
            .configure_agent(|agent| agent.cache_routing_identity("chosen-routing"))
            .prompt("chosen prompt")
    };
}

/// Set every further option that both text builders have, apart from failure routing.
macro_rules! text_options {
    ($builder:expr) => {
        $builder
            .tool_choice(ToolChoice::Required)
            .max_tool_rounds(5)
            .max_repeated_tool_batches(6)
            .stop_when(|_: AgentLoopStopContext<'_>| false)
            .typed_tool(
                TypedTool::<Output, String>::new("typed", "typed tool"),
                |_| Ok("typed".to_owned()),
            )
            .inline_tool(definition("inline"), |_| Err("unused".to_owned()))
            .plugin_tool(definition("plugin"), "tool-plugin")
    };
}

fn assert_shared_options(
    captured: &CapturedProviderRequest,
    turn: &AgentTurnRequest,
    cancellation: &CancellationToken,
) {
    let request = &captured.request;
    assert_eq!(captured.provider_plugin_id.as_deref(), Some("plugin"));
    assert_eq!(request.model_id, "chosen-model");
    assert_eq!(request.system_prompt.as_deref(), Some("chosen system"));
    assert_eq!(request.parameters, parameters());
    assert_eq!(
        request.metadata.get("trace").map(String::as_str),
        Some("chosen")
    );
    assert_eq!(request.messages.len(), 3);
    assert_eq!(request.messages[0], message(MessageRole::User, "first"));
    assert_eq!(
        request.messages[1],
        message(MessageRole::Assistant, "second")
    );
    let prompt = &request.messages[2];
    assert_eq!(prompt.role, MessageRole::User);
    assert!(matches!(
        &prompt.content[0],
        ModelContentBlock::Text { text } if text.contains("chosen prompt")
    ));

    assert_eq!(turn.timeout, Duration::from_secs(41));
    assert_eq!(
        turn.cache_routing_identity.as_deref(),
        Some("chosen-routing")
    );
    assert!(!turn.cancellation.is_cancelled());
    cancellation.cancel();
    assert!(turn.cancellation.is_cancelled());
}

fn assert_text_options(captured: &CapturedProviderRequest, turn: &AgentTurnRequest) {
    let request = &captured.request;
    assert_eq!(request.tool_call_policy.choice, ToolChoice::Required);
    let tools: Vec<_> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(tools, ["inline", "plugin", "typed"]);
    assert_eq!(turn.max_tool_rounds, 5);
    assert_eq!(turn.max_repeated_tool_batches, 6);
    assert!(turn.stop_condition.is_some());
}

fn custom_schema() -> StructuredOutputOptions {
    StructuredOutputOptions::json_schema(
        "chosen_schema",
        serde_json::json!({
            "type": "object",
            "properties": {"value": {"type": "string", "description": "chosen"}},
            "required": ["value"],
        }),
    )
    .with_strict(false)
}

fn assert_structured_options(captured: &CapturedProviderRequest) {
    let structured = captured
        .request
        .structured_output
        .as_ref()
        .expect("structured output request");
    let expected = custom_schema();
    assert_eq!(structured.name, expected.name);
    assert_eq!(structured.schema, expected.schema);
    assert_eq!(structured.strict, expected.strict);
}

async fn finish_text(mut stream: bcode::TextStream) -> bcode::Result<String> {
    while let Some(item) = stream.next().await {
        match item {
            TextStreamItem::Finished(response) => return Ok(response.text),
            TextStreamItem::Error(error) => return Err(error),
            TextStreamItem::Event(_) | TextStreamItem::ScopedEvent(_) => {}
        }
    }
    panic!("text stream ended without a terminal item")
}

async fn finish_object(mut stream: bcode::ObjectStream<Output>) -> bcode::Result<Output> {
    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::Finished { object, .. } => return Ok(object),
            ObjectStreamItem::Error(error) => return Err(error),
            _ => {}
        }
    }
    panic!("object stream ended without a terminal item")
}

#[tokio::test]
async fn every_text_option_reaches_the_request() {
    for streaming in [false, true] {
        let provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text(ANSWER)]);
        let probe = provider.probe();
        let capture = Capture::default();
        let cancellation = CancellationToken::new();
        let text = if streaming {
            let builder = shared_options!(stream_text_builder(), capture, cancellation);
            finish_text(text_options!(builder).run(provider))
                .await
                .expect("text stream")
        } else {
            let builder = shared_options!(generate_text_builder(), capture, cancellation);
            text_options!(builder)
                .run(&mut provider.clone())
                .await
                .expect("text generation")
                .text
        };
        assert_eq!(text, ANSWER);
        let requests = probe.requests();
        assert_eq!(requests.len(), 1);
        assert_shared_options(&requests[0], &capture.only(), &cancellation);
        assert_text_options(&requests[0], &capture.only());
        assert!(requests[0].request.structured_output.is_none());
    }
}

#[tokio::test]
async fn every_object_option_reaches_the_request() {
    for streaming in [false, true] {
        let provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text(ANSWER)]);
        let probe = provider.probe();
        let capture = Capture::default();
        let cancellation = CancellationToken::new();
        let output: Output = if streaming {
            let builder = shared_options!(stream_object_builder(), capture, cancellation);
            finish_object(builder.options(custom_schema()).run(provider))
                .await
                .expect("object stream")
        } else {
            shared_options!(generate_object_builder(), capture, cancellation)
                .options(custom_schema())
                .run(&mut provider.clone())
                .await
                .expect("object generation")
        };
        assert_eq!(output.value, "done");
        let requests = probe.requests();
        assert_eq!(requests.len(), 1);
        assert_shared_options(&requests[0], &capture.only(), &cancellation);
        assert_structured_options(&requests[0]);
    }
}

#[tokio::test]
async fn explicit_run_options_replace_the_builder_options() {
    for streaming in [false, true] {
        let provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text(ANSWER)]);
        let probe = provider.probe();
        let replaced = StructuredOutputOptions::for_type::<Output>().with_max_repairs(3);
        if streaming {
            let builder = stream_object_builder::<Output>().options(replaced);
            finish_object(builder.run_with_options(provider, custom_schema()))
                .await
                .expect("object stream");
        } else {
            let _: Output = generate_object_builder()
                .options(replaced)
                .run_with_options(&mut provider.clone(), custom_schema())
                .await
                .expect("object generation");
        }
        assert_structured_options(&probe.requests()[0]);
    }
}

#[tokio::test]
async fn max_repairs_repairs_plain_objects_and_is_refused_by_streams() {
    let mut provider = ScriptedProvider::new([
        ScriptedProviderTurn::complete_text("not json"),
        ScriptedProviderTurn::complete_text(ANSWER),
    ]);
    let probe = provider.probe();
    let output: Output = generate_object_builder()
        .options(custom_schema().with_max_repairs(1))
        .run(&mut provider)
        .await
        .expect("repaired object");
    assert_eq!(output.value, "done");
    assert_eq!(probe.requests().len(), 2);

    let provider = ScriptedProvider::new([]);
    let probe = provider.probe();
    let stream = stream_object_builder()
        .options(custom_schema().with_max_repairs(1))
        .run(provider);
    assert!(matches!(
        finish_object(stream).await,
        Err(BcodeError::StructuredStreamingRepairsUnsupported { max_repairs: 1 })
    ));
    assert!(probe.requests().is_empty());
}

#[tokio::test]
async fn retry_policy_sends_the_request_again() {
    let policy = RetryPolicy::new(1, Duration::ZERO);

    let provider = failing_then_answering();
    let probe = provider.probe();
    generate_text_builder()
        .retry_policy(policy)
        .run(&mut provider.clone())
        .await
        .expect("retried text");
    assert_eq!(probe.requests().len(), 2);

    let provider = failing_then_answering();
    let probe = provider.probe();
    let stream = stream_text_builder().retry_policy(policy).run(provider);
    finish_text(stream).await.expect("retried stream");
    assert_eq!(probe.requests().len(), 2);

    let provider = failing_then_answering();
    let probe = provider.probe();
    let _: Output = generate_object_builder()
        .retry_policy(policy)
        .run(&mut provider.clone())
        .await
        .expect("retried object");
    assert_eq!(probe.requests().len(), 2);
}

#[tokio::test]
async fn fallback_policy_sends_the_request_to_the_next_model() {
    let policy = || FallbackPolicy::new().fallback(ModelSelector::new("second-model"));
    let assert_fell_back = |requests: Vec<CapturedProviderRequest>| {
        let models: Vec<_> = requests
            .iter()
            .map(|captured| captured.request.model_id.as_str())
            .collect();
        assert_eq!(models, ["first-model", "second-model"]);
    };

    let provider = failing_then_answering();
    let probe = provider.probe();
    generate_text_builder()
        .model("first-model")
        .fallback_policy(policy())
        .run(&mut provider.clone())
        .await
        .expect("fallback text");
    assert_fell_back(probe.requests());

    let provider = failing_then_answering();
    let probe = provider.probe();
    let stream = stream_text_builder()
        .model("first-model")
        .fallback_policy(policy())
        .run(provider);
    finish_text(stream).await.expect("fallback stream");
    assert_fell_back(probe.requests());

    let provider = failing_then_answering();
    let probe = provider.probe();
    let _: Output = generate_object_builder()
        .model("first-model")
        .fallback_policy(policy())
        .run(&mut provider.clone())
        .await
        .expect("fallback object");
    assert_fell_back(probe.requests());
}

#[tokio::test]
async fn tool_failure_policy_decides_what_the_model_sees() {
    for streaming in [false, true] {
        for policy in [
            ToolFailurePolicy::ReturnToModel,
            ToolFailurePolicy::FailTurn,
        ] {
            let provider = ScriptedProvider::new([
                calling("inline"),
                ScriptedProviderTurn::complete_text(ANSWER),
            ]);
            let probe = provider.probe();
            let fail =
                |_| -> Result<ToolInvocationResponse, String> { Err("handler failed".to_owned()) };
            if streaming {
                let stream = stream_text_builder()
                    .inline_tool(definition("inline"), fail)
                    .tool_failure_policy(policy)
                    .run(provider);
                finish_text(stream).await.expect("text stream");
            } else {
                generate_text_builder()
                    .inline_tool(definition("inline"), fail)
                    .tool_failure_policy(policy)
                    .run(&mut provider.clone())
                    .await
                    .expect("text generation");
            }
            let requests = probe.requests();
            let seen = requests[1]
                .request
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|block| match block {
                    ModelContentBlock::ToolResult { result } => Some(result.output.as_str()),
                    _ => None,
                })
                .expect("tool result");
            assert!(seen.contains("handler failed"));
            // Only the returned handler message reaches the model without the runtime's error.
            assert_eq!(
                seen == "handler failed",
                policy == ToolFailurePolicy::ReturnToModel,
                "{policy:?}, streaming: {streaming}: {seen}"
            );
        }
    }
}

#[tokio::test]
async fn response_cache_answers_the_second_plain_call() {
    let cache = Arc::new(InMemoryModelResponseCache::new(
        Duration::from_secs(60),
        NonZeroUsize::new(4).expect("positive capacity"),
    ));
    let mut provider = ScriptedProvider::new([
        ScriptedProviderTurn::complete_text(ANSWER),
        ScriptedProviderTurn::complete_text(ANSWER),
    ]);
    let probe = provider.probe();
    for _ in 0..2 {
        let _: Output = generate_object_builder()
            .prompt("object")
            .response_cache(cache.clone())
            .run(&mut provider)
            .await
            .expect("object generation");
    }
    assert_eq!(probe.requests().len(), 1);
    for cached in [false, true] {
        let response = generate_text_builder()
            .prompt("text")
            .response_cache(cache.clone())
            .run(&mut provider)
            .await
            .expect("text generation");
        assert_eq!(
            matches!(response.cache_status, ModelResponseCacheStatus::Hit { .. }),
            cached
        );
    }
    assert_eq!(probe.requests().len(), 2);
}
