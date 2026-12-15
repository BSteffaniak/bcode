use bcode::{
    Agent, BcodeError, CancellationToken, ModelProviderInvoker, PermissionDecision,
    PermissionPolicy, ProviderTurnEventSink, RuntimeFuture, RuntimePermissionRequest, StopReason,
    ToolCall, ToolDefinition, ToolInvocationDescriptor, ToolInvocationResponse,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse};

fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        description: "Echo text".to_string(),
        input_schema: serde_json::json!({"type":"object"}),
    }
}

fn echo(request: ToolInvocationDescriptor) -> Result<ToolInvocationResponse, String> {
    Ok(ToolInvocationResponse {
        output: request.arguments.to_string(),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: None,
    })
}

#[derive(Debug, Default)]
struct ToolThenTextProvider {
    round: u32,
    repeat_tools: bool,
}

impl ToolThenTextProvider {
    fn repeating() -> Self {
        Self {
            repeat_tools: true,
            ..Self::default()
        }
    }
}

impl ModelProviderInvoker for ToolThenTextProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        _cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        self.round += 1;
        let request_tool = self.round == 1 || self.repeat_tools;
        let (turn_events, stop_reason) = if request_tool {
            (
                vec![ProviderTurnEvent::ToolCallFinished {
                    call: ToolCall {
                        id: format!("call-{}", self.round),
                        name: "echo".to_string(),
                        arguments: serde_json::json!({"round": self.round}),
                    },
                }],
                StopReason::ToolCall,
            )
        } else {
            (
                vec![ProviderTurnEvent::TextDelta {
                    text: "finished after tool".to_string(),
                }],
                StopReason::EndTurn,
            )
        };
        for event in turn_events {
            events.emit(event);
        }
        events.emit(ProviderTurnEvent::TurnFinished { stop_reason });
        Box::pin(async move {
            Ok(RunTurnResponse {
                stop_reason: Some(stop_reason),
            })
        })
    }
}

#[derive(Debug)]
struct Deny;

impl PermissionPolicy for Deny {
    fn evaluate_tool_call<'a>(
        &'a self,
        _request: &'a RuntimePermissionRequest,
    ) -> RuntimeFuture<'a, PermissionDecision> {
        Box::pin(async { Ok(PermissionDecision::Deny("example denial".to_string())) })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> bcode::Result<()> {
    let agent = Agent::builder().inline_tool(definition(), echo).build();
    let response = agent
        .run(&mut ToolThenTextProvider::default(), "run one tool")
        .await?;
    println!("{} ({} steps)", response.text, response.steps.len());

    let denied = Agent::builder()
        .inline_tool(definition(), echo)
        .custom_permission_policy(Deny)
        .build()
        .run(&mut ToolThenTextProvider::default(), "deny the tool")
        .await?;
    assert!(denied.steps.iter().any(|step| matches!(
        step,
        bcode::GenerationStep::ToolResult { result, .. }
            if result.is_error && result.output.contains("example denial")
    )));

    let limited = Agent::builder()
        .max_tool_rounds(1)
        .inline_tool(definition(), echo)
        .build()
        .run(&mut ToolThenTextProvider::repeating(), "hit the limit")
        .await;
    assert!(matches!(
        limited,
        Err(BcodeError::Runtime(bcode::RuntimeError::MaxToolRounds(1)))
    ));

    Ok(())
}
