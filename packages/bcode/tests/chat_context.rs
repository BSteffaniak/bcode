use bcode::{
    Agent, MessageRole, ModelContentBlock, ModelMessage, ModelProviderInvoker, RuntimeFuture,
    SessionContextProvider,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, StopReason};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct MemoryContext;

impl SessionContextProvider for MemoryContext {
    fn context_messages(
        &self,
        _session: &bcode::InMemorySession,
    ) -> bcode::Result<Vec<ModelMessage>> {
        Ok(vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ModelContentBlock::Text {
                text: "remembered profile".to_string(),
            }],
        }])
    }
}

#[derive(Debug)]
struct RecordingProvider {
    messages: Arc<Mutex<Vec<ModelMessage>>>,
    events: Vec<ProviderTurnEvent>,
}

impl ModelProviderInvoker for RecordingProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        *self
            .messages
            .lock()
            .expect("message lock should be available") = request.messages.clone();
        self.events = vec![
            ProviderTurnEvent::TextDelta {
                text: "assistant response".to_string(),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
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

#[tokio::test]
async fn chat_injects_memory_context_without_persisting_it() {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let mut provider = RecordingProvider {
        messages: Arc::clone(&messages),
        events: Vec::new(),
    };
    let mut chat = Agent::builder()
        .model("chat-model")
        .build()
        .chat()
        .with_context_provider(MemoryContext);

    let response = chat
        .send(&mut provider, "hello")
        .await
        .expect("chat turn should succeed");

    assert_eq!(response.text, "assistant response");
    let request_messages = messages.lock().expect("message lock should be available");
    assert_eq!(request_messages.len(), 2);
    assert_eq!(chat.session().messages().len(), 2);
    assert!(chat.session().messages().iter().all(|message| {
        !message.content.iter().any(|content| {
            matches!(content, ModelContentBlock::Text { text } if text == "remembered profile")
        })
    }));
}
