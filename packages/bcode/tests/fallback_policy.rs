use bcode::{
    FallbackPolicy, ModelProviderInvoker, ProviderError, ProviderErrorCategory, RuntimeFuture,
    StopReason, generate_text_builder,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent};

#[derive(Debug, Default)]
struct RoutedProvider {
    starts: Vec<(Option<String>, String)>,
    events: Vec<ProviderTurnEvent>,
}

impl ModelProviderInvoker for RoutedProvider {
    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        self.starts.push((
            provider_plugin_id.map(str::to_string),
            request.model_id.clone(),
        ));
        Box::pin(async move {
            if provider_plugin_id == Some("primary") {
                Err(bcode::RuntimeError::ProviderInvocation(
                    "primary unavailable".to_string(),
                ))
            } else {
                self.events = vec![
                    ProviderTurnEvent::TextDelta {
                        text: "fallback response".to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ];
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
            }
        })
    }
}

#[derive(Debug)]
struct TypedRoutedProvider {
    category: ProviderErrorCategory,
    starts: Vec<Option<String>>,
    events: Vec<ProviderTurnEvent>,
}

impl ModelProviderInvoker for TypedRoutedProvider {
    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        self.starts.push(provider_plugin_id.map(str::to_string));
        let category = self.category;
        Box::pin(async move {
            if provider_plugin_id == Some("primary") {
                Err(bcode::RuntimeError::Provider {
                    code: "typed".to_string(),
                    message: "typed failure".to_string(),
                    error: Box::new(ProviderError {
                        code: "typed".to_string(),
                        category,
                        message: "typed failure".to_string(),
                        retryable: false,
                        provider_message: None,
                        failure: None,
                        request_id: None,
                        diagnostic_context: Default::default(),
                        sources: Default::default(),
                        retry: None,
                    }),
                })
            } else {
                self.events = vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }];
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
            }
        })
    }
}

#[tokio::test]
async fn fallback_uses_typed_category_even_when_same_provider_retry_is_false() {
    let mut provider = TypedRoutedProvider {
        category: ProviderErrorCategory::ModelNotFound,
        starts: Vec::new(),
        events: Vec::new(),
    };
    generate_text_builder()
        .model("primary:model")
        .prompt("fallback")
        .fallback_policy(FallbackPolicy::new().fallback("secondary:model"))
        .run(&mut provider)
        .await
        .expect("model-not-found should switch provider/model");
    assert_eq!(provider.starts.len(), 2);
}

#[tokio::test]
async fn fallback_never_routes_auth_or_invalid_request_failures() {
    for category in [
        ProviderErrorCategory::Auth,
        ProviderErrorCategory::InvalidRequest,
    ] {
        let mut provider = TypedRoutedProvider {
            category,
            starts: Vec::new(),
            events: Vec::new(),
        };
        generate_text_builder()
            .model("primary:model")
            .prompt("terminal")
            .fallback_policy(FallbackPolicy::new().fallback("secondary:model"))
            .run(&mut provider)
            .await
            .expect_err("caller-correctable failures should not fallback");
        assert_eq!(provider.starts.len(), 1);
    }
}

#[tokio::test]
async fn fallback_policy_switches_provider_and_model_in_order() {
    let mut provider = RoutedProvider::default();

    let response = generate_text_builder()
        .model("primary:primary-model")
        .prompt("route")
        .fallback_policy(FallbackPolicy::new().fallback("secondary:fallback-model"))
        .run(&mut provider)
        .await
        .expect("configured fallback should recover");

    assert_eq!(
        provider.starts,
        [
            (Some("primary".to_string()), "primary-model".to_string()),
            (Some("secondary".to_string()), "fallback-model".to_string())
        ]
    );
    assert_eq!(response.text, "fallback response");
}
