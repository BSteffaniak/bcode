use bcode::{
    Agent, AgentLoopStopContext, AgentLoopTerminationReason, BcodeError, ModelProviderInvoker,
    RuntimeError, RuntimeFuture, ToolCall, ToolDefinition, ToolInvocationResponse,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, StopReason};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Debug)]
struct RepeatingProvider {
    malformed: bool,
    round: usize,
    events: Vec<ProviderTurnEvent>,
}

impl RepeatingProvider {
    fn new(malformed: bool) -> Self {
        Self {
            malformed,
            round: 0,
            events: Vec::new(),
        }
    }
}

impl ModelProviderInvoker for RepeatingProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        self.round += 1;
        self.events = vec![
            ProviderTurnEvent::ToolCallFinished {
                call: ToolCall {
                    id: format!("call-{}", self.round),
                    name: if self.malformed {
                        String::new()
                    } else {
                        "echo".to_string()
                    },
                    arguments: serde_json::json!({"value": "same"}),
                },
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::ToolCall,
            },
        ];
        Box::pin(async move {
            loop {
                let batch: Vec<bcode::ProviderTurnEvent> = std::mem::take(&mut self.events);
                if batch.is_empty() {
                    cancellation.cancelled().await;
                    return Ok(bcode::RunTurnResponse::stopped(
                        bcode::StopReason::Cancelled,
                    ));
                }
                for event in batch {
                    let stop_reason = match &event {
                        bcode::ProviderTurnEvent::TurnFinished { stop_reason } => {
                            Some(*stop_reason)
                        }
                        _ => None,
                    };
                    events.emit(event);
                    if stop_reason.is_some() {
                        return Ok(bcode::RunTurnResponse {
                            stop_reason,
                            ..bcode::RunTurnResponse::default()
                        });
                    }
                }
            }
        })
    }
}

fn echo_definition() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        description: "Echo input".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

fn response() -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: "same".to_string(),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

#[tokio::test]
async fn application_stop_condition_stops_before_tool_execution() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&invocations);
    let agent = Agent::builder()
        .stop_when(|context: AgentLoopStopContext<'_>| {
            context.provider_round == 0 && !context.tool_calls.is_empty()
        })
        .inline_tool(echo_definition(), move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(response())
        })
        .build();
    let mut provider = RepeatingProvider::new(false);

    let result = agent
        .generate_text_with_provider(&mut provider, "stop after planning")
        .await
        .expect("stop condition should finish successfully");

    assert_eq!(
        result.runtime.termination_reason,
        AgentLoopTerminationReason::StopCondition
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn malformed_provider_tool_call_is_rejected_before_invocation() {
    let agent = Agent::builder()
        .inline_tool(echo_definition(), |_| Ok(response()))
        .build();
    let mut provider = RepeatingProvider::new(true);

    let error = agent
        .generate_text_with_provider(&mut provider, "malformed")
        .await
        .expect_err("empty tool name must fail");

    assert!(matches!(
        error,
        BcodeError::Runtime(RuntimeError::MalformedProviderToolCall { index: 0, .. })
    ));
}

#[tokio::test]
async fn repeated_semantic_tool_batch_is_bounded_even_when_provider_changes_ids() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&invocations);
    let agent = Agent::builder()
        .max_tool_rounds(8)
        .max_repeated_tool_batches(1)
        .inline_tool(echo_definition(), move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(response())
        })
        .build();
    let mut provider = RepeatingProvider::new(false);

    let error = agent
        .generate_text_with_provider(&mut provider, "repeat")
        .await
        .expect_err("second identical semantic batch must fail");

    assert!(matches!(
        error,
        BcodeError::Runtime(RuntimeError::RepeatedToolCallBatch {
            repeats: 2,
            limit: 1
        })
    ));
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
}
