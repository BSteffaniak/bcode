use bcode::{
    CancellationToken, MessageRole, ModelContentBlock, ModelMessage, ModelProviderInvoker,
    ProviderTurnEventSink, RuntimeFuture,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse, StopReason};

#[derive(Debug)]
struct HistoryAwareProvider;

impl ModelProviderInvoker for HistoryAwareProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        _cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        let message_count = request.messages.len();
        let metadata_topic = request
            .metadata
            .get("topic")
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        events.emit(ProviderTurnEvent::TextDelta {
            text: format!(
                "saw {message_count} prior messages about {metadata_topic}; prompt: {}",
                last_user_text(request)
            ),
        });
        events.emit(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        Box::pin(async {
            Ok(RunTurnResponse {
                stop_reason: Some(StopReason::EndTurn),
            })
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> bcode::Result<()> {
    let messages = vec![
        text_message(MessageRole::User, "What is bcode?"),
        text_message(
            MessageRole::Assistant,
            "Bcode is a Rust-native coding agent.",
        ),
    ];

    let agent = bcode::Agent::builder()
        .system("Answer using the prior conversation when useful.")
        .model("history-demo")
        .metadata("topic", "SDK history")
        .timeout(std::time::Duration::from_secs(30))
        .build();

    let mut provider = HistoryAwareProvider;
    let response = agent
        .generate_text_with_provider_and_messages(
            &mut provider,
            "Summarize the conversation.",
            messages.clone(),
        )
        .await?;
    println!("{}", response.text);
    println!("latency={}ms", response.runtime.latency_ms);

    let mut helper_provider = HistoryAwareProvider;
    let helper_response = bcode::generate_text_with_messages(
        &mut helper_provider,
        messages,
        "Summarize with the top-level helper.",
    )
    .await?;
    println!("{}", helper_response.text);

    Ok(())
}

fn text_message(role: MessageRole, text: impl Into<String>) -> ModelMessage {
    ModelMessage {
        role,
        content: vec![ModelContentBlock::Text { text: text.into() }],
    }
}

fn last_user_text(request: &ModelTurnRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .and_then(|message| {
            message.content.iter().find_map(|block| match block {
                ModelContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}
