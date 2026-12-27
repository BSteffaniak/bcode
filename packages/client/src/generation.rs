//! Tool-free structured generation through ordinary session admission.
use super::{BcodeClient, ClientError};
use bcode_ipc::{Request, ResponsePayload};
use bcode_plugin_sdk::generation::{
    MAX_GENERATION_TIMEOUT_MS, PluginStructuredGenerationControl,
    PluginStructuredGenerationFailure, PluginStructuredGenerationFailureKind,
    PluginStructuredGenerationRequest, PluginStructuredGenerationResult,
    PluginStructuredGenerationUsage,
};
use bcode_session_models::SessionId;

#[derive(Default)]
struct GenerationAssistantOutput {
    turn_id: Option<String>,
    legacy: Option<String>,
    segment: Option<(u32, String)>,
    usage: Option<PluginStructuredGenerationUsage>,
}

impl GenerationAssistantOutput {
    fn observe(&mut self, event: &bcode_session_models::SessionEventKind) {
        use bcode_session_models::SessionEventKind;
        match event {
            SessionEventKind::ModelTurnStarted { turn_id, .. } => {
                self.turn_id = Some(turn_id.clone());
                self.legacy = None;
                self.segment = None;
                self.usage = None;
            }
            SessionEventKind::ModelUsage { usage, .. } => {
                if let Some(request) = &usage.request {
                    self.usage = Some(PluginStructuredGenerationUsage {
                        provider_plugin_id: request.provider_plugin_id.clone(),
                        model_id: request.effective_model_id.clone(),
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        // The daemon prices recorded use outside the history read here.
                        cost: None,
                    });
                }
            }
            SessionEventKind::AssistantMessage { text } => self.legacy = Some(text.clone()),
            SessionEventKind::AssistantResponseSegment {
                turn_id,
                segment_order,
                text,
                ..
            }
            | SessionEventKind::PositionedAssistantResponseSegment {
                turn_id,
                segment_order,
                text,
                ..
            } if self.turn_id.as_ref() == Some(turn_id)
                && self
                    .segment
                    .as_ref()
                    .is_none_or(|(order, _)| segment_order >= order) =>
            {
                // Complete responses, not deltas: use the latest finalization segment.
                self.segment = Some((*segment_order, text.clone()));
            }
            _ => {}
        }
    }

    fn for_turn(&self, turn_id: &str) -> Option<&str> {
        if self.turn_id.as_deref() != Some(turn_id) {
            return None;
        }
        self.segment
            .as_ref()
            .map(|(_, text)| text.as_str())
            .or(self.legacy.as_deref())
    }
}

fn validate_generation_admission(
    admission: &bcode_session_models::TurnAdmission,
) -> Result<(), ClientError> {
    match admission {
        bcode_session_models::TurnAdmission::Accepted(_)
        | bcode_session_models::TurnAdmission::Existing(_)
        | bcode_session_models::TurnAdmission::Deferred(_) => Ok(()),
        _ => Err(ClientError::Protocol(format!(
            "structured generation admission: {admission:?}"
        ))),
    }
}

async fn prepare_observable_generation(
    client: &BcodeClient,
    request: &PluginStructuredGenerationRequest,
    control: &bcode_plugin_sdk::generation::PluginStructuredGenerationControl,
) -> Result<
    (
        SessionId,
        Option<bcode_session_models::PreparedContextGeneration>,
    ),
    ClientError,
> {
    if request.timeout_ms == 0 {
        return Err(ClientError::Protocol(
            "structured generation timeout must be positive".into(),
        ));
    }
    let prepared = prepare_generation_session(client, request).await?;
    control.set_session_id(prepared.0);
    if control.is_cancelled() {
        return Err(ClientError::Protocol(
            "generation cancelled before submission".into(),
        ));
    }
    Ok(prepared)
}

async fn prepare_generation_session(
    client: &BcodeClient,
    request: &PluginStructuredGenerationRequest,
) -> Result<
    (
        SessionId,
        Option<bcode_session_models::PreparedContextGeneration>,
    ),
    ClientError,
> {
    if let Some(source_session_id) = request.source_session_id {
        let prepared = client
            .prepare_context_generation(bcode_session_models::PrepareContextGeneration {
                version: 1,
                source_session_id,
                name: request.session_name.clone(),
            })
            .await
            .map_err(|error| ClientError::Protocol(error.to_string()))?;
        Ok((prepared.session_id, Some(prepared)))
    } else {
        let session = client
            .create_session(Some(request.session_name.clone()))
            .await
            .map_err(|error| ClientError::Protocol(error.to_string()))?;
        Ok((session.id, None))
    }
}

// The portable control is an atomic flag, not a runtime-specific notification.
// Poll only the flag while retaining (not restarting) the in-flight IPC future.
async fn generation_cancelled(control: &PluginStructuredGenerationControl) {
    while !control.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn observe_generation(
    client: &BcodeClient,
    session_id: SessionId,
    prepared: Option<bcode_session_models::PreparedContextGeneration>,
    terminal_observed: &mut bool,
) -> Result<PluginStructuredGenerationResult, ClientError> {
    let mut cursor = None;
    let mut assistant = GenerationAssistantOutput::default();
    loop {
        let page = client
            .session_history_page(
                session_id,
                bcode_session_models::SessionHistoryQuery {
                    cursor,
                    limit: 100,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                },
            )
            .await?;
        for event in page.events {
            cursor = Some(bcode_session_models::SessionHistoryCursor {
                sequence: event.sequence,
            });
            assistant.observe(&event.kind);
            if let bcode_session_models::SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome,
                message,
                ..
            } = event.kind
            {
                *terminal_observed = true;
                if outcome != bcode_session_models::ModelTurnOutcome::Completed {
                    return Err(ClientError::Protocol(format!(
                        "structured generation ended with {outcome:?}: {}",
                        message.unwrap_or_default()
                    )));
                }
                let text = assistant.for_turn(&turn_id).ok_or_else(|| {
                    ClientError::Protocol(
                        "structured generation returned no assistant payload".into(),
                    )
                })?;
                let output = serde_json::from_str(text).map_err(|error| {
                    ClientError::Protocol(format!(
                        "structured generation returned invalid JSON: {error}"
                    ))
                })?;
                return Ok(PluginStructuredGenerationResult {
                    output,
                    source: prepared.map(|prepared| prepared.source),
                    usage: assistant.usage,
                });
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

impl BcodeClient {
    /// Generate schema-validated output using an isolated session and ordinary permissions.
    ///
    /// A request that names a model or limits the output is answered without a turn, by that
    /// model or by none.
    ///
    /// # Errors
    /// Returns admission, provider, cancellation, timeout, or invalid-output errors. A request
    /// that names a model or limits the output fails with [`ClientError::StructuredGeneration`],
    /// except when the daemon cannot be asked.
    pub async fn generate_structured_output(
        &self,
        request: PluginStructuredGenerationRequest,
        control: PluginStructuredGenerationControl,
    ) -> Result<PluginStructuredGenerationResult, ClientError> {
        if !request.options().is_empty() {
            return self.generate_with_options(request, control).await;
        }
        if request.timeout_ms == 0 {
            return Err(ClientError::Protocol(
                "structured generation timeout must be positive".into(),
            ));
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_millis(request.timeout_ms))
            .ok_or_else(|| {
                ClientError::Protocol("structured generation deadline overflow".into())
            })?;
        let client = self.clone();
        let mut submitted_session = None;
        let mut terminal_observed = false;
        let operation = async {
            let (session_id, prepared) =
                prepare_observable_generation(&client, &request, &control).await?;
            let prompt = format!("{}\n\n{}", request.system_prompt, request.prompt);
            // Admission may commit even if its response is lost. Never retry it.
            submitted_session = Some(session_id);
            let admission = client
                .submit_turn(
                    session_id,
                    prompt,
                    bcode_session_models::TurnAdmissionMetadata {
                        execution: bcode_session_models::TurnExecutionOptions {
                            request_context_id: prepared
                                .as_ref()
                                .map(|prepared| prepared.context_id.clone()),
                            tools: bcode_session_models::TurnToolPolicy::Disabled,
                            structured_output: Some(
                                bcode_session_models::TurnStructuredOutputRequest {
                                    name: request.output_name,
                                    schema: request.output_schema,
                                    strict: true,
                                    max_corrections: 0,
                                },
                            ),
                            ..bcode_session_models::TurnExecutionOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| ClientError::Protocol(error.to_string()))?;
            validate_generation_admission(&admission)?;
            observe_generation(&client, session_id, prepared, &mut terminal_observed).await
        };
        let result = tokio::select! {
            biased;
            () = generation_cancelled(&control) => Err(ClientError::Protocol(
                "structured generation cancellation requested".into(),
            )),
            () = tokio::time::sleep_until(deadline) => Err(ClientError::Protocol(
                "structured generation timed out".into(),
            )),
            result = operation => result,
        };
        // A cancellation arriving with a ready response must not produce a goal.
        let result = if control.is_cancelled() {
            Err(ClientError::Protocol(
                "structured generation cancellation requested".into(),
            ))
        } else if tokio::time::Instant::now() >= deadline {
            Err(ClientError::Protocol(
                "structured generation timed out".into(),
            ))
        } else {
            result
        };
        match (result, submitted_session) {
            (Err(error), Some(session_id)) if !terminal_observed => {
                // Separate bounded cleanup allowance; neither an RPC response nor false
                // (no active turn yet) proves an ambiguously admitted turn has stopped.
                let cleanup = tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    client.cancel_session_turn(session_id),
                )
                .await;
                let status = match cleanup {
                    Ok(Ok(true)) => {
                        "cancellation request accepted; terminal acknowledgement unobserved"
                    }
                    Ok(Ok(false)) => {
                        "no active turn reported; admission/terminal outcome unresolved"
                    }
                    Ok(Err(_)) => "cancellation request failed; turn outcome unresolved",
                    Err(_) => "cancellation request timed out; turn outcome unresolved",
                };
                Err(ClientError::Protocol(format!("{error}; {status}")))
            }
            (Err(error), None) => Err(ClientError::Protocol(format!(
                "{error}; no submission attempted; preparation outcome may be unresolved"
            ))),
            (result, _) => result,
        }
    }

    /// Ask the daemon for one answer without a turn. Leaving the request closes its connection,
    /// which is what cancels it there.
    async fn generate_with_options(
        &self,
        mut request: PluginStructuredGenerationRequest,
        control: PluginStructuredGenerationControl,
    ) -> Result<PluginStructuredGenerationResult, ClientError> {
        use PluginStructuredGenerationFailureKind as Kind;
        let failure = |kind, message: &str| {
            ClientError::StructuredGeneration(PluginStructuredGenerationFailure::new(kind, message))
        };
        // Refused here too, because the session is made before the daemon sees the request.
        if request.source_session_id.is_some()
            || !(1..=MAX_GENERATION_TIMEOUT_MS).contains(&request.timeout_ms)
        {
            return Err(failure(
                Kind::InvalidRequest,
                &format!(
                    "a generation that names a model or limits the output takes no source session \
                     and 1 to {MAX_GENERATION_TIMEOUT_MS} ms"
                ),
            ));
        }
        let allowed = std::time::Duration::from_millis(request.timeout_ms);
        let deadline = tokio::time::Instant::now() + allowed;
        let operation = async {
            let session = self
                .create_session(Some(request.session_name.clone()))
                .await?;
            control.set_session_id(session.id);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            request.timeout_ms = u64::try_from(remaining.as_millis())
                .unwrap_or(request.timeout_ms)
                .max(1);
            let request_json = serde_json::to_string(&request)
                .map_err(|error| ClientError::Protocol(error.to_string()))?;
            match self
                .send_request_with_timeout(
                    Request::GenerateStructuredOutput {
                        session_id: session.id,
                        request_json,
                    },
                    allowed + super::LONG_POLL_TRANSPORT_GRACE,
                )
                .await?
            {
                ResponsePayload::StructuredOutputGenerated { result_json } => {
                    serde_json::from_str::<
                        Result<PluginStructuredGenerationResult, PluginStructuredGenerationFailure>,
                    >(&result_json)
                    .map_err(|_| ClientError::UnexpectedResponse)?
                    .map_err(ClientError::StructuredGeneration)
                }
                _ => Err(ClientError::UnexpectedResponse),
            }
        };
        let result = tokio::select! {
            biased;
            () = generation_cancelled(&control) => None,
            result = tokio::time::timeout_at(deadline, operation) => Some(result),
        };
        // A cancellation arriving with a ready response must not produce an answer.
        match result {
            Some(Ok(result)) if !control.is_cancelled() => result,
            Some(Err(_)) if !control.is_cancelled() => Err(failure(
                Kind::TimedOut,
                "the structured generation timed out",
            )),
            _ => Err(failure(
                Kind::Cancelled,
                "the structured generation was cancelled",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn generation_reads_positioned_clarification_and_prefers_final_segment() {
        use bcode_session_models::SessionEventKind as Event;
        let mut output = super::GenerationAssistantOutput::default();
        output.observe(&Event::ModelTurnStarted {
            turn_id: "generation".into(),
        });
        output.observe(&Event::AssistantMessage {
            text: "preliminary prose".into(),
        });
        let json = r#"{"outcome":"clarification_required","clarification":"Which capability?","implementation_prompt":"Not ready","stop_condition":"Not ready"}"#;
        output.observe(&Event::PositionedAssistantResponseSegment {
            turn_id: "generation".into(),
            output_position: bcode_session_models::TurnOutputPosition::new(0),
            segment_id: "segment-0".into(),
            segment_order: 1,
            text: json.into(),
        });
        output.observe(&Event::AssistantResponseSegment {
            turn_id: "generation".into(),
            segment_id: "older".into(),
            segment_order: 0,
            text: "older".into(),
        });
        output.observe(&Event::AssistantResponseSegment {
            turn_id: "other".into(),
            segment_id: "foreign".into(),
            segment_order: 2,
            text: "foreign".into(),
        });
        assert_eq!(output.for_turn("generation"), Some(json));
        let parsed: serde_json::Value =
            serde_json::from_str(output.for_turn("generation").unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "clarification_required");
        assert!(output.for_turn("other").is_none());
        output.observe(&Event::ModelTurnStarted {
            turn_id: "next".into(),
        });
        assert!(output.for_turn("next").is_none());
        output.observe(&Event::AssistantMessage {
            text: "legacy response".into(),
        });
        assert_eq!(output.for_turn("next"), Some("legacy response"));
        output.observe(&Event::AssistantResponseSegment {
            turn_id: "next".into(),
            segment_id: "final".into(),
            segment_order: 0,
            text: "canonical response".into(),
        });
        assert_eq!(output.for_turn("next"), Some("canonical response"));
    }
}
