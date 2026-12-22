use bcode::{ModelProviderInvoker, RuntimeFuture, StopReason, ToolChoice, generate_text_builder};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct PolicyProvider {
    policy: Arc<Mutex<Option<bcode_model::ToolCallRequestPolicy>>>,
}

impl ModelProviderInvoker for PolicyProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        *self.policy.lock().expect("policy lock should be available") =
            Some(request.tool_call_policy.clone());
        Box::pin(async move {
            loop {
                let batch: Vec<bcode::ProviderTurnEvent> = vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }];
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
async fn generation_builder_forwards_typed_tool_choice() {
    let policy = Arc::new(Mutex::new(None));
    let mut provider = PolicyProvider {
        policy: Arc::clone(&policy),
    };

    generate_text_builder()
        .prompt("use lookup")
        .tool_choice(ToolChoice::Tool {
            name: "lookup".to_string(),
        })
        .run(&mut provider)
        .await
        .expect("request should complete");

    assert_eq!(
        policy
            .lock()
            .expect("policy lock should be available")
            .as_ref()
            .map(|policy| &policy.choice),
        Some(&ToolChoice::Tool {
            name: "lookup".to_string()
        })
    );
}
