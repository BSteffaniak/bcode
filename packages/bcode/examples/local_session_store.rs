use bcode::{
    Agent, CancellationToken, LocalSessionStore, ModelProviderInvoker, ProviderTurnEventSink,
    RuntimeFuture,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse, StopReason};
use std::collections::VecDeque;
use std::path::PathBuf;

struct EchoProvider {
    turns: VecDeque<String>,
}

impl EchoProvider {
    fn new(turns: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            turns: turns.into_iter().map(Into::into).collect(),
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
            println!("provider received {} messages", request.messages.len());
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

fn store_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "bcode-local-session-example-{}.json",
        std::process::id()
    ))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> bcode::Result<()> {
    let path = store_path();
    let _ = std::fs::remove_file(&path);
    let store = LocalSessionStore::new(&path);

    let agent = Agent::builder().model("echo-provider").build();
    let mut session = agent.session_with_store(store.clone())?;
    let mut provider = EchoProvider::new(["stored response"]);
    session
        .generate_text_with_provider(&mut provider, "persist this turn")
        .await?;

    let reloaded = Agent::builder()
        .model("echo-provider")
        .build()
        .session_with_store(store)?;

    println!("reloaded messages: {}", reloaded.session().messages().len());
    let _ = std::fs::remove_file(path);
    Ok(())
}
