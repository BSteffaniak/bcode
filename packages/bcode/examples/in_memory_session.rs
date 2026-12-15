use bcode::{
    Agent, CancellationToken, MessageRole, ModelContentBlock, ModelMessage, ModelProviderInvoker,
    ProviderTurnEventSink, RuntimeFuture,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse, StopReason};
use std::collections::VecDeque;

struct EchoProvider {
    turns: VecDeque<String>,
}

impl EchoProvider {
    fn new() -> Self {
        Self {
            turns: VecDeque::from([
                "first response".to_string(),
                "second response".to_string(),
                "branched response".to_string(),
                "regenerated response".to_string(),
            ]),
        }
    }
}

impl ModelProviderInvoker for EchoProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        _cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        Box::pin(async move {
            println!(
                "provider received {} prior messages",
                request.messages.len() - 1
            );
            let text = self.turns.pop_front().unwrap_or_default();
            events.emit(ProviderTurnEvent::TextDelta { text });
            events.emit(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            });
            Ok(RunTurnResponse {
                stop_reason: Some(StopReason::EndTurn),
            })
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> bcode::Result<()> {
    let agent = Agent::builder().model("echo-provider").build();
    let mut session = agent.session();
    let mut provider = EchoProvider::new();

    let first = session
        .generate_text_with_provider(&mut provider, "remember apples")
        .await?;
    let second = session
        .generate_text_with_provider(&mut provider, "what did I ask you to remember?")
        .await?;

    let mut branch = session.branch();
    branch.append_message(text_message(
        MessageRole::User,
        "branch this conversation toward pears",
    ));
    let branched = branch.regenerate_last_with_provider(&mut provider).await?;

    let regenerated = session.regenerate_last_with_provider(&mut provider).await?;
    let exported = session.clone().into_messages();
    let imported = Agent::builder()
        .model("echo-provider")
        .build()
        .session_from_messages(exported);

    println!("first: {}", first.text);
    println!("second: {}", second.text);
    println!("branched: {}", branched.text);
    println!("regenerated: {}", regenerated.text);
    println!(
        "persistable messages: {} imported messages: {}",
        session.session().messages().len(),
        imported.session().messages().len()
    );
    Ok(())
}

fn text_message(role: MessageRole, text: impl Into<String>) -> ModelMessage {
    ModelMessage {
        role,
        content: vec![ModelContentBlock::Text { text: text.into() }],
    }
}
