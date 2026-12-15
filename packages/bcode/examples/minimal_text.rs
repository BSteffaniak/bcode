use bcode::{Agent, AgentEvent, ScopedAgentStreamItem, ScopedTurnEvent};
use bcode_agent_runtime::{
    CancellationToken, ModelProviderInvoker, ProviderTurnEventSink, RuntimeFuture,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse, StopReason};
use std::collections::VecDeque;

struct ExampleProvider {
    events: VecDeque<ProviderTurnEvent>,
}

impl ExampleProvider {
    fn new() -> Self {
        Self {
            events: VecDeque::from([
                ProviderTurnEvent::TextDelta {
                    text: "hello".to_string(),
                },
                ProviderTurnEvent::TextDelta {
                    text: " from Bcode".to_string(),
                },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                },
            ]),
        }
    }
}

impl ModelProviderInvoker for ExampleProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        _cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        Box::pin(async move {
            for event in self.events.drain(..) {
                events.emit(event);
            }
            Ok(RunTurnResponse {
                stop_reason: Some(StopReason::EndTurn),
            })
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> bcode::Result<()> {
    let agent = Agent::builder()
        .name("example")
        .model("example-model")
        .build();

    let mut provider = ExampleProvider::new();
    let response = agent.run(&mut provider, "Say hello").await?;
    println!("{}", response.text);

    let mut stream = agent.stream(ExampleProvider::new(), "Say hello again");
    while let Some(item) = stream.next().await {
        match item {
            ScopedAgentStreamItem::Event(ScopedTurnEvent::Runtime(AgentEvent::TextDelta(text))) => {
                print!("{text}");
            }
            ScopedAgentStreamItem::Finished(response) => {
                println!("\nfinished: {:?}", response.runtime.stop_reason);
                break;
            }
            ScopedAgentStreamItem::Error(error) => return Err(error),
            ScopedAgentStreamItem::Event(_) => {}
        }
    }

    Ok(())
}
