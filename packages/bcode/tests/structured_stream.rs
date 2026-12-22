use bcode::{
    AgentEvent, BcodeError, ModelProviderInvoker, ObjectStreamItem, RuntimeFuture, StopReason,
    StructuredOutputOptions, ToolCall, ToolDefinition, ToolInvocationResponse,
    stream_object_builder,
};
use bcode_model::{ModelTurnRequest, ProviderTurnEvent};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn explicit_structured_output_name_is_normalized_for_providers() {
    let options = StructuredOutputOptions::json_schema(
        "crate::Result/v1",
        serde_json::json!({"type": "object"}),
    );
    assert_eq!(options.name, "crate__Result_v1");
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq, Eq)]
struct Output {
    name: String,
    count: u32,
}

#[derive(Debug)]
struct ScriptedProvider {
    events: VecDeque<ProviderTurnEvent>,
    starts: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct MultiRoundStructuredProvider {
    rounds: VecDeque<VecDeque<ProviderTurnEvent>>,
    active: VecDeque<ProviderTurnEvent>,
    starts: Arc<AtomicUsize>,
}

impl MultiRoundStructuredProvider {
    fn new(
        rounds: impl IntoIterator<Item = Vec<ProviderTurnEvent>>,
        starts: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            rounds: rounds.into_iter().map(VecDeque::from).collect(),
            active: VecDeque::new(),
            starts,
        }
    }
}

impl ScriptedProvider {
    fn new(chunks: &[&str], starts: Arc<AtomicUsize>) -> Self {
        let mut events = chunks
            .iter()
            .map(|text| ProviderTurnEvent::TextDelta {
                text: (*text).to_string(),
            })
            .collect::<VecDeque<_>>();
        events.push_back(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        Self { events, starts }
    }
}

impl ModelProviderInvoker for ScriptedProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            loop {
                let batch: Vec<bcode::ProviderTurnEvent> = self.events.drain(..).collect();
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

impl ModelProviderInvoker for MultiRoundStructuredProvider {
    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        _request: &'a ModelTurnRequest,
        events: bcode::ProviderTurnEventSink,
        cancellation: bcode::CancellationToken,
    ) -> RuntimeFuture<'a, bcode::RunTurnResponse> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.active = self.rounds.pop_front().expect("configured provider round");
        Box::pin(async move {
            loop {
                let batch: Vec<bcode::ProviderTurnEvent> = self.active.drain(..).collect();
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

fn tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "lookup".to_string(),
        description: "look up data".to_string(),
        input_schema: serde_json::json!({ "type": "object" }),
    }
}

fn tool_response() -> ToolInvocationResponse {
    ToolInvocationResponse {
        output: "found".to_string(),
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

#[tokio::test]
async fn tool_free_finalization_stream_exposes_only_final_structured_deltas() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = MultiRoundStructuredProvider::new(
        [
            vec![
                ProviderTurnEvent::ToolCallFinished {
                    call: ToolCall {
                        id: "call-1".to_string(),
                        name: "lookup".to_string(),
                        arguments: serde_json::json!({}),
                    },
                },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::ToolCall,
                },
            ],
            vec![
                ProviderTurnEvent::TextDelta {
                    text: "work phase prose".to_string(),
                },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                },
            ],
            vec![
                ProviderTurnEvent::TextDelta {
                    text: r#"{"name":"Alice","count":2}"#.to_string(),
                },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                },
            ],
        ],
        Arc::clone(&starts),
    );
    let mut stream = stream_object_builder::<Output>()
        .configure_agent(|agent| {
            agent
                .structured_output_execution(
                    bcode_model::CapabilityExecution::ToolFreeProviderRound,
                )
                .inline_tool(tool_definition(), |_| Ok(tool_response()))
        })
        .prompt("produce output")
        .run(provider);
    let mut raw = Vec::new();
    let mut saw_finalization = false;
    let mut finished = None;

    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::RawDelta(delta) => raw.push(delta),
            ObjectStreamItem::Event(AgentEvent::StructuredOutputFinalizationStarted) => {
                saw_finalization = true;
            }
            ObjectStreamItem::Finished { object, .. } => finished = Some(object),
            ObjectStreamItem::Error(error) => panic!("stream failed: {error}"),
            _ => {}
        }
    }

    assert!(saw_finalization);
    assert_eq!(raw, [r#"{"name":"Alice","count":2}"#]);
    assert_eq!(
        finished,
        Some(Output {
            name: "Alice".to_string(),
            count: 2,
        })
    );
    assert_eq!(starts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn structured_stream_emits_changed_partial_and_validated_states() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(
        &[r#"{"name":"Al"#, r#"ice","count":"#, "2}"],
        Arc::clone(&starts),
    );
    let mut stream = stream_object_builder::<Output>()
        .prompt("produce output")
        .run(provider);
    let mut raw = Vec::new();
    let mut partials = Vec::new();
    let mut validated = Vec::new();
    let mut finished = None;

    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::RawDelta(delta) => raw.push(delta),
            ObjectStreamItem::Partial(value) => partials.push(value),
            ObjectStreamItem::ValidatedPartial(value) => validated.push(value),
            ObjectStreamItem::Finished { object, .. } => finished = Some(object),
            ObjectStreamItem::Error(error) => panic!("stream failed: {error}"),
            ObjectStreamItem::Event(_) | ObjectStreamItem::ScopedEvent(_) => {}
        }
    }

    assert_eq!(raw.len(), 3);
    assert!(
        partials.len() >= 2,
        "incomplete prefixes should produce useful partials"
    );
    assert_eq!(
        validated.last(),
        Some(&serde_json::json!({"name": "Alice", "count": 2}))
    );
    assert_eq!(
        finished,
        Some(Output {
            name: "Alice".to_string(),
            count: 2,
        })
    );
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn structured_stream_suppresses_unchanged_partial_states() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(&[r#"{"name":"Alice","count":2}"#, "   "], starts);
    let mut stream = stream_object_builder::<Output>()
        .prompt("produce output")
        .run(provider);
    let mut partial_count = 0;
    let mut validated_count = 0;

    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::Partial(_) => partial_count += 1,
            ObjectStreamItem::ValidatedPartial(_) => validated_count += 1,
            ObjectStreamItem::Error(error) => panic!("stream failed: {error}"),
            _ => {}
        }
    }

    assert_eq!(partial_count, 1);
    assert_eq!(validated_count, 1);
}

#[tokio::test]
async fn syntactically_invalid_prefix_is_not_repaired_into_partial_state() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(&["{name:"], starts);
    let mut stream = stream_object_builder::<Output>()
        .prompt("produce output")
        .run(provider);
    let mut saw_partial = false;
    let mut terminal_error = None;

    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::Partial(_) | ObjectStreamItem::ValidatedPartial(_) => {
                saw_partial = true;
            }
            ObjectStreamItem::Error(error) => terminal_error = Some(error),
            _ => {}
        }
    }

    assert!(!saw_partial);
    assert!(matches!(
        terminal_error,
        Some(BcodeError::StructuredInvalidJson(_))
    ));
}

#[tokio::test]
async fn unsatisfiable_stream_schema_never_emits_validated_partial_and_fails_final_value() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(&[r#"{"name":"Alice","count":2}"#], starts);
    let options =
        StructuredOutputOptions::json_schema("Impossible", serde_json::json!({"not": {}}));
    let mut stream = stream_object_builder::<Output>()
        .prompt("produce output")
        .run_with_options(provider, options);
    let mut saw_partial = false;
    let mut saw_validated = false;
    let mut terminal_error = None;

    while let Some(item) = stream.next().await {
        match item {
            ObjectStreamItem::Partial(_) => saw_partial = true,
            ObjectStreamItem::ValidatedPartial(_) => saw_validated = true,
            ObjectStreamItem::Error(error) => terminal_error = Some(error),
            _ => {}
        }
    }

    assert!(saw_partial);
    assert!(!saw_validated);
    assert!(matches!(
        terminal_error,
        Some(BcodeError::StructuredSchemaValidation(_))
    ));
}

#[tokio::test]
async fn streaming_repairs_are_rejected_before_provider_invocation() {
    let starts = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(&[r#"{"name":"Alice","count":2}"#], Arc::clone(&starts));
    let options = StructuredOutputOptions::for_type::<Output>().with_max_repairs(1);
    let mut stream = stream_object_builder::<Output>()
        .prompt("produce output")
        .run_with_options(provider, options);

    assert!(matches!(
        stream.next().await,
        Some(ObjectStreamItem::Error(
            BcodeError::StructuredStreamingRepairsUnsupported { max_repairs: 1 }
        ))
    ));
    assert!(stream.next().await.is_none());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
}
