//! Model execution through the admitted, caller-bound public host service only.
use base64::Engine as _;
use bcode_model::host_operation::contract::client;
use bcode_model::{
    ContentBlock, MessageRole, ModelMessage, ProviderTurnEvent, host_operation as wire,
};
use bcode_plugin_sdk::{
    ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation,
};
use bcode_recap::{
    analysis_contracts::analysis_response_schema,
    model::{
        AnalysisFuture, AnalysisRequest, AnalysisResponse, ModelError, ModelExecutor, ModelFuture,
        ModelRequest, ModelResponse,
    },
    process::Cancellation,
};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Time for one model request, counted by the host as well.
pub const REQUEST_SECONDS: u64 = 120;

static NEXT_CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub struct HostExecutor {
    pub bridge: ServiceBridge,
    pub invocation_id: String,
    pub cancellation: ServiceCancellation,
    /// Reason of the host for refusing the latest failed call.
    pub refusal: std::sync::Mutex<Option<String>>,
}
impl HostExecutor {
    pub fn check_admission(&self) -> Result<(), ModelError> {
        self.call::<client::AdmissionEndpoint>(&())?;
        Ok(())
    }
    /// Reason of the host for refusing the latest failed call, a machine-readable code.
    pub fn refusal(&self) -> Option<String> {
        self.refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    /// Release a turn whose outcome is settled. A failure here does not replace the reason why the
    /// turn itself failed.
    fn clean_up<E: wire::TypedServiceEndpoint>(&self, request: &E::Request) {
        let refusal = self.refusal();
        let _ = self.call::<E>(request);
        *self
            .refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = refusal;
    }
    /// Call `E` over the bridge with its generated request frame.
    fn call<E: wire::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ModelError> {
        let (operation, payload) =
            wire::bridge_call::<E>(request).map_err(|_| ModelError::ExecutionFailed)?;
        let response = self
            .bridge
            .request(&ServiceBridgeRequest::InvokeService(
                ToolInvocationServiceRequest {
                    invocation_id: self.invocation_id.clone(),
                    request_id: format!("{}-{operation}", self.invocation_id),
                    route_id: None,
                    interface_id: wire::contract::INTERFACE_ID_STR.into(),
                    operation,
                    payload,
                },
            ))
            .map_err(|_| ModelError::ExecutionFailed)?;
        match response {
            ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
                payload,
            }) => serde_json::from_value(payload).map_err(|_| ModelError::InvalidResponse),
            ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Cancelled) => {
                Err(ModelError::Cancelled)
            }
            ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Failed {
                code,
                ..
            }) => {
                let category = match code.as_str() {
                    "model_host_not_admitted" => "admission_denied",
                    "invalid_request" => "request_invalid",
                    "structured_decode_rejected" => "structured_decode_rejected",
                    "structured_validation_rejected" => "structured_validation_rejected",
                    "start_envelope_rejected" => "start_envelope_rejected",
                    "request_conflict" => "request_conflict",
                    "cursor_evicted" => "event_cursor_evicted",
                    "cleanup_pending" => "cleanup_pending",
                    "model_unavailable" => "model_unavailable",
                    _ => "host_operation_failed",
                };
                eprintln!("recap_model_host: {category}");
                *self
                    .refusal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
                Err(ModelError::Unavailable)
            }
            ServiceBridgeResponse::Service(_) => Err(ModelError::Unavailable),
        }
    }
}
impl ModelExecutor for HostExecutor {
    fn recovery_identity(&self) -> Option<String> {
        let identity = self.call::<client::RecoveryIdentityEndpoint>(&()).ok()?;
        (identity.version == 1 && !identity.identity.is_empty()).then(|| {
            // Older hosts do not have the parts, which only explain a refusal.
            self.call::<client::RecoveryIdentityPartsEndpoint>(&())
                .map_or_else(
                    |_| identity.identity.clone(),
                    |answer| {
                        bcode_recap::generation::identity_with_parts(
                            &identity.identity,
                            &answer.parts,
                        )
                    },
                )
        })
    }

    fn execute<'a>(&'a self, request: ModelRequest, cancel: &'a Cancellation) -> ModelFuture<'a> {
        Box::pin(async move {
            let max_bytes = request.max_response_bytes;
            let input = structured_request(request)?;
            let text = self.execute_structured(input, max_bytes, cancel).await?;
            ModelResponse::from_json(text.as_bytes(), max_bytes)
        })
    }

    fn execute_analysis<'a>(
        &'a self,
        request: AnalysisRequest,
        cancel: &'a Cancellation,
    ) -> AnalysisFuture<'a> {
        Box::pin(async move {
            let stage = request.stage;
            let max_bytes = request.max_response_bytes;
            let input = structured_analysis_request(request)?;
            let text = self.execute_structured(input, max_bytes, cancel).await?;
            AnalysisResponse::from_json_slice(stage, text.as_bytes(), max_bytes)
        })
    }
}

impl HostExecutor {
    async fn execute_structured(
        &self,
        input: wire::StructuredStartRequest,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> Result<String, ModelError> {
        if cancel.is_cancelled() || self.cancellation.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        report_size(&input)?;
        let scope_id = input.scope_id.clone();
        let expires_at = input.expires_at;
        let expired = || unix_seconds().is_none_or(|now| now >= expires_at);
        input.validate_public().map_err(|reason| {
            eprintln!("recap_model_request_rejected: {reason}");
            ModelError::ExecutionFailed
        })?;
        let started = self.call::<client::StartStructuredTurnEndpoint>(
            &client::StartStructuredTurnRequest { request: input },
        )?;
        let turn = wire::TurnRequest {
            scope_id: scope_id.clone(),
            turn_id: started.turn_id.clone(),
        };
        let call_id = NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        cancel.activity(bcode_recap::activity::Activity::Started {
            id: call_id,
            label: "Structured recap model request".into(),
        });
        let mut cursor = 0;
        let mut text = String::new();
        let cancelled = || cancel.is_cancelled() || self.cancellation.is_cancelled();
        let result = loop {
            if cancelled() {
                break Err(ModelError::Cancelled);
            }
            if expired() {
                break Err(ModelError::TimedOut);
            }
            let page =
                match self.call::<client::PollTurnEventsEndpoint>(&client::PollTurnEventsRequest {
                    request: wire::PollRequest {
                        scope_id: scope_id.clone(),
                        turn_id: started.turn_id.clone(),
                        after_sequence: cursor,
                    },
                }) {
                    Ok(page) => page,
                    Err(error) => break Err(error),
                };
            let mut failed = false;
            for event in page.events {
                match event.event {
                    ProviderTurnEvent::TextDelta { text: delta }
                    | ProviderTurnEvent::Output {
                        event: bcode_model::ProviderOutputEvent::TextDelta { text: delta },
                        ..
                    } => {
                        cancel.activity(bcode_recap::activity::Activity::Text {
                            id: call_id,
                            text: delta.clone(),
                        });
                        text.push_str(&delta);
                    }
                    ProviderTurnEvent::Error { .. } | ProviderTurnEvent::Cancelled => {
                        failed = true;
                    }
                    _ => {}
                }
            }
            if failed || text.len() > max_bytes {
                break Err(ModelError::ExecutionFailed);
            }
            cursor = page.next_sequence;
            if page.terminal {
                break Ok(text);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        // The host stops and forgets a turn at the same deadline, which looks like a failure.
        let result = result.map_err(|error| {
            if error != ModelError::Cancelled && expired() {
                ModelError::TimedOut
            } else {
                error
            }
        });
        // Finish is explicit and never triggers retry of an uncertain model operation.
        self.clean_up::<client::CancelTurnEndpoint>(&client::CancelTurnRequest {
            request: turn.clone(),
        });
        self.clean_up::<client::FinishTurnEndpoint>(&client::FinishTurnRequest { request: turn });
        cancel.activity(bcode_recap::activity::Activity::Finished {
            id: call_id,
            succeeded: result.is_ok(),
        });
        result
    }
}

/// Print the size of a request, for diagnosis of limits.
fn report_size(input: &wire::StructuredStartRequest) -> Result<(), ModelError> {
    let request_bytes = serde_json::to_vec(input)
        .map_err(|_| ModelError::ExecutionFailed)?
        .len();
    eprintln!(
        "recap_model_request: serialized_bytes={request_bytes} image_count={}",
        input
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count()
    );
    Ok(())
}

fn unix_seconds() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_secs())
}

fn structured_analysis_request(
    request: AnalysisRequest,
) -> Result<wire::StructuredStartRequest, ModelError> {
    let schema = analysis_response_schema(request.stage);
    structured_request_with_schema(
        ModelRequest {
            instructions: request.instructions,
            input_text: serde_json::to_string(&request.input)
                .map_err(|_| ModelError::InvalidResponse)?,
            images: request.images,
            max_response_bytes: request.max_response_bytes,
        },
        schema,
    )
}

fn structured_request(request: ModelRequest) -> Result<wire::StructuredStartRequest, ModelError> {
    structured_request_with_schema(request, bcode_recap::model::response_schema())
}

fn structured_request_with_schema(
    request: ModelRequest,
    schema: serde_json::Value,
) -> Result<wire::StructuredStartRequest, ModelError> {
    let mut content = vec![ContentBlock::Text {
        text: request.input_text,
    }];
    for image in request.images {
        content.push(ContentBlock::Text {
            text: format!("Source asset: {}", image.asset_id),
        });
        content.push(ContentBlock::Image {
            image: bcode_model::ImageContent {
                mime_type: image.mime_type,
                data_base64: base64::engine::general_purpose::STANDARD.encode(image.bytes),
                metadata: bcode_model::ImageMetadata::default(),
            },
        });
    }
    let scope_id = format!(
        "recap-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| ModelError::ExecutionFailed)?
            .as_nanos()
    );
    let input = wire::StructuredStartRequest {
        scope_id: scope_id.clone(),
        request_id: scope_id,
        expires_at: unix_seconds().ok_or(ModelError::ExecutionFailed)? + REQUEST_SECONDS,
        messages: vec![
            ModelMessage {
                role: MessageRole::System,
                content: vec![ContentBlock::Text {
                    text: request.instructions,
                }],
            },
            ModelMessage {
                role: MessageRole::User,
                content,
            },
        ],
        output: bcode_model::StructuredOutputRequest {
            name: "recap".into(),
            schema,
            strict: true,
        },
        max_output_tokens: Some(8192),
    };

    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_recap::model::AnalysisStage;

    #[test]
    fn analysis_requests_preserve_stage_schema_source_channels_and_token_compatibility() {
        for stage in [
            AnalysisStage::ExtractionInventory,
            AnalysisStage::Outline,
            AnalysisStage::ChapterComposition,
            AnalysisStage::SourceAudit,
            AnalysisStage::SourceRepair,
            AnalysisStage::VisualInspection,
        ] {
            let input = structured_analysis_request(AnalysisRequest {
                stage,
                instructions: "trusted analysis policy".into(),
                input: serde_json::json!({"source": "untrusted caption"}),
                images: vec![bcode_recap::model::ImageAsset {
                    asset_id: "frame-1".into(),
                    mime_type: "image/jpeg".into(),
                    bytes: vec![1, 2, 3],
                }],
                max_response_bytes: 1024,
            })
            .unwrap();
            input.validate_public().unwrap();
            assert_eq!(input.output.schema, analysis_response_schema(stage));
            assert_eq!(input.max_output_tokens, Some(8192));
            assert_eq!(input.messages[0].role, MessageRole::System);
            assert_eq!(
                input.messages[0].content,
                vec![ContentBlock::Text {
                    text: "trusted analysis policy".into()
                }]
            );
            assert_eq!(input.messages[1].role, MessageRole::User);
            assert!(
                matches!(&input.messages[1].content[0], ContentBlock::Text { text } if text.contains("untrusted caption"))
            );
            assert!(
                matches!(&input.messages[1].content[2], ContentBlock::Image { image } if image.data_base64 == "AQID")
            );
            let standard = br#"{"title":"not analysis","sections":[],"image_choices":[]}"#;
            assert_eq!(
                AnalysisResponse::from_json_slice(stage, standard, 1024),
                Err(ModelError::InvalidResponse)
            );
        }
    }

    #[tokio::test]
    async fn cancelled_analysis_never_requires_a_host_bridge() {
        let executor = HostExecutor {
            bridge: ServiceBridge::default(),
            invocation_id: "cancelled-test".into(),
            cancellation: ServiceCancellation::default(),
            refusal: std::sync::Mutex::default(),
        };
        let cancel = Cancellation::default();
        cancel.cancel();
        let result = executor
            .execute_analysis(
                AnalysisRequest {
                    stage: AnalysisStage::Outline,
                    instructions: "policy".into(),
                    input: serde_json::json!({}),
                    images: vec![],
                    max_response_bytes: 1024,
                },
                &cancel,
            )
            .await;
        assert_eq!(result, Err(ModelError::Cancelled));
    }

    /// Host that starts a turn, fails it, and then cannot finish it.
    #[derive(Debug, Default)]
    struct FailingHost {
        /// Hold back the first failure until this UNIX second.
        fails_at: Option<u64>,
        polls: std::sync::atomic::AtomicUsize,
    }
    impl bcode_plugin_sdk::ProductHostBridge for FailingHost {
        fn request(
            &self,
            request: &ServiceBridgeRequest,
        ) -> Result<ServiceBridgeResponse, bcode_plugin_sdk::ServiceBridgeError> {
            let ServiceBridgeRequest::InvokeService(request) = request;
            let failed = |code: &str| ToolInvocationServiceResolution::Failed {
                code: code.into(),
                message: String::new(),
            };
            let operation = request.operation.as_str();
            let resolution = if operation == wire::contract::OP_START_STRUCTURED_TURN.as_str() {
                ToolInvocationServiceResolution::Responded {
                    payload: serde_json::json!({"turn_id": "turn"}),
                }
            } else if operation == wire::contract::OP_POLL_TURN_EVENTS.as_str() {
                self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                while self
                    .fails_at
                    .is_some_and(|time| unix_seconds().unwrap() < time)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                failed("start_failed_no_retry")
            } else {
                failed("cleanup_pending")
            };
            Ok(ServiceBridgeResponse::Service(resolution))
        }
    }

    #[tokio::test]
    async fn a_failed_clean_up_does_not_hide_why_the_turn_failed() {
        let executor = failing_executor();
        let result = executor
            .execute(empty_request(), &Cancellation::default())
            .await;
        assert_eq!(result, Err(ModelError::Unavailable));
        assert_eq!(executor.refusal().as_deref(), Some("start_failed_no_retry"));
    }

    #[tokio::test]
    async fn a_passed_deadline_is_a_timeout_and_not_a_cancellation() {
        let executor = failing_executor();
        let mut input = structured_request(empty_request()).unwrap();
        input.expires_at = unix_seconds().unwrap();
        let expired = |cancel: Cancellation| {
            let (executor, input) = (&executor, input.clone());
            async move { executor.execute_structured(input, 1024, &cancel).await }
        };
        assert_eq!(
            expired(Cancellation::default()).await,
            Err(ModelError::TimedOut)
        );
        let cancel = Cancellation::default();
        cancel.cancel();
        assert_eq!(expired(cancel).await, Err(ModelError::Cancelled));
    }

    #[tokio::test]
    async fn a_turn_that_the_host_ends_at_the_deadline_is_a_timeout() {
        // Two seconds, so that the deadline has not passed yet when the turn is polled.
        let deadline = unix_seconds().unwrap() + 2;
        let host = std::sync::Arc::new(FailingHost {
            fails_at: Some(deadline),
            ..FailingHost::default()
        });
        let executor = executor_of(host.clone());
        let mut input = structured_request(empty_request()).unwrap();
        input.expires_at = deadline;
        let result = executor
            .execute_structured(input, 1024, &Cancellation::default())
            .await;
        assert_eq!(result, Err(ModelError::TimedOut));
        assert_eq!(host.polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(executor.refusal().as_deref(), Some("start_failed_no_retry"));
    }

    fn failing_executor() -> HostExecutor {
        executor_of(std::sync::Arc::new(FailingHost::default()))
    }

    fn executor_of(host: std::sync::Arc<FailingHost>) -> HostExecutor {
        HostExecutor {
            bridge: ServiceBridge::from_owned(host, ServiceCancellation::default()),
            invocation_id: "failing-test".into(),
            cancellation: ServiceCancellation::default(),
            refusal: std::sync::Mutex::default(),
        }
    }

    fn empty_request() -> ModelRequest {
        ModelRequest {
            instructions: "policy".into(),
            input_text: "{}".into(),
            images: vec![],
            max_response_bytes: 1024,
        }
    }

    #[test]
    fn generated_multimodal_request_round_trips_host_contract_without_losing_frames() {
        let request = bcode_recap::model::ModelRequest {
            instructions: "Compose only grounded editorial content".into(),
            input_text: serde_json::to_string(&serde_json::json!({"transcript": (0..919).map(|i| serde_json::json!({"id":format!("cue-{i}"),"text":"actual source evidence".repeat(8)})).collect::<Vec<_>>()})).unwrap(),
            images: (0..12).map(|i| bcode_recap::model::ImageAsset { asset_id: format!("frame-{i}"), mime_type: "image/jpeg".into(), bytes: vec![0; 4096] }).collect(),
            max_response_bytes: 1024 * 1024,
        };
        let input = super::structured_request(request).unwrap();
        input.validate_public().unwrap();
        let encoded = serde_json::to_vec(&input).unwrap();
        assert!(encoded.len() > 196_608 && encoded.len() < 900_000);
        let host: bcode_model::host_operation::StructuredStartRequest =
            serde_json::from_slice(&encoded).unwrap();
        host.validate_public().unwrap();
        assert_eq!(host, input);
        assert_eq!(
            host.messages
                .iter()
                .flat_map(|message| &message.content)
                .filter(|block| matches!(block, bcode_model::ContentBlock::Image { .. }))
                .count(),
            12
        );
    }
}
