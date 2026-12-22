use bcode::{ModelProviderInvoker, RuntimeFuture, generate_text};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, StopReason};

#[derive(Debug, Default)]
struct StatelessProvider {
    requests: Vec<ModelTurnRequest>,
    events: Vec<ProviderTurnEvent>,
    next_turn: usize,
}

impl ModelProviderInvoker for StatelessProvider {
    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        assert!(provider_plugin_id.is_none());
        self.requests.push(request.clone());
        self.next_turn += 1;
        self.events = vec![
            ProviderTurnEvent::TextDelta {
                text: format!("response {}", self.next_turn),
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
async fn generation_helper_has_no_hidden_transcript_or_session_state() {
    let mut provider = StatelessProvider::default();

    let first = generate_text(&mut provider, "first prompt")
        .await
        .expect("first stateless request");
    let second = generate_text(&mut provider, "second prompt")
        .await
        .expect("second stateless request");

    assert_eq!(first.text, "response 1");
    assert_eq!(second.text, "response 2");
    assert_eq!(provider.requests.len(), 2);
    assert_eq!(provider.requests[0].messages.len(), 1);
    assert_eq!(provider.requests[1].messages.len(), 1);
    assert!(matches!(
        &provider.requests[0].messages[0].content[..],
        [bcode::ModelContentBlock::Text { text }] if text == "first prompt"
    ));
    assert!(matches!(
        &provider.requests[1].messages[0].content[..],
        [bcode::ModelContentBlock::Text { text }] if text == "second prompt"
    ));
}
