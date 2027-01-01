#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared turn lifecycle support for native model provider plugins.

pub mod diagnostics;
mod in_process;
pub mod sign_ins;
mod turn_stream;
pub use diagnostics::ProviderDiagnostics;
pub use in_process::InProcessProvider;
pub use retained_runtime::RetainedRuntime;
pub use turn_stream::forward_turn;

/// Shared recovery decision for a normalized provider failure before output commitment.
/// Caller must prove no partial output/tool effects and relinquished provider ownership.
///
/// `attempt` counts retries from 1. Returns the delay before that retry, or `None` when the
/// failure must not be retried or the provider's hint exceeds `max_delay`. Backoff from `base` is
/// capped at `max_delay` instead.
#[must_use]
pub fn normalized_retry_delay(
    error: &bcode_model::ProviderError,
    attempt: u32,
    max_retries: u32,
    base: std::time::Duration,
    max_delay: std::time::Duration,
    now: std::time::SystemTime,
) -> Option<std::time::Duration> {
    use bcode_model::ProviderErrorCategory as Category;
    if attempt == 0
        || attempt > max_retries
        || !error.retryable
        || !matches!(
            error.category,
            Category::RateLimit
                | Category::Network
                | Category::Timeout
                | Category::ProviderInternal
                | Category::Overloaded
        )
    {
        return None;
    }
    let backoff = base
        .checked_mul(1_u32 << attempt.saturating_sub(1).min(31))
        .unwrap_or(max_delay)
        .min(max_delay);
    let hinted = error
        .retry
        .as_ref()
        .map_or(std::time::Duration::ZERO, |hint| {
            let relative = hint.retry_after_ms.map(std::time::Duration::from_millis);
            let absolute = hint.retry_at_unix.map(|time| {
                std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(time))
                    .and_then(|instant| instant.duration_since(now).ok())
                    .unwrap_or(std::time::Duration::ZERO)
            });
            relative
                .into_iter()
                .chain(absolute)
                .max()
                .unwrap_or(std::time::Duration::ZERO)
        });
    // Never retry earlier than a provider's hint, or sleep beyond admitted policy.
    let delay = backoff.max(hinted);
    (delay <= max_delay).then_some(delay)
}

mod usage_receiver;
pub use usage_receiver::receive_original_usage;

mod usage_service;
pub use usage_service::normalize_usage_service;

mod usage_recorder;
pub use usage_recorder::{
    ScopedUsageRecorder, UsageObservation, UsageRecorder, normalize_registered_usage,
};

mod usage_capture;
use usage_capture::append_usage_capture;

pub mod image_verification;
mod retained_runtime;

#[cfg(feature = "image-fixtures")]
pub mod image_fixtures;

mod conformance;
mod structured_output;
pub use conformance::{
    ProviderConformanceCase, ProviderConformanceError, ProviderConformanceOptions,
    ProviderConformanceOutcome, ProviderConformanceReport, ProviderEventSummary,
    ProviderEventValidator, run_provider_conformance_suite,
};
pub use structured_output::{
    MAX_STRUCTURED_OUTPUT_WIRE_BYTES, STRUCTURED_OUTPUT_WIRE_INSTRUCTION, StructuredOutputCapture,
    StructuredOutputWireEncoding,
};
mod tool_schema;
pub use tool_schema::{ToolCallDecoder, ToolWireSchema, ToolWireSchemas};
mod tool_name;
pub use tool_name::wire_tool_name;

use bcode_model::{
    ProviderError, ProviderErrorCategory, ProviderOutputEvent, ProviderRetryHint,
    ProviderTurnEvent, StructuredOutputRequest, ToolCall, ToolDefinition, TurnOutputPosition,
};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot};

/// Provider-local helper for enforcing one structured result through a synthetic tool.
///
/// The synthetic tool is never a host tool: adapters construct it only for the provider request
/// and intercept its completed call before emitting normalized provider events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticStructuredOutput {
    tool_name: String,
    output_name: String,
    schema: serde_json::Value,
}

impl SyntheticStructuredOutput {
    /// Construct a provider-local structured-output constraint.
    ///
    /// # Errors
    ///
    /// Returns an error when real tools are present, because forcing the synthetic tool would
    /// suppress or compete with authorized host tool execution.
    pub fn new(
        request: &StructuredOutputRequest,
        has_real_tools: bool,
    ) -> Result<Self, ProviderError> {
        if has_real_tools {
            return Err(simple_provider_error(
                "structured_output_emulation_requires_tool_free_round",
                ProviderErrorCategory::UnsupportedFeature,
                "structured-output emulation requires a tool-free provider round",
            ));
        }
        Ok(Self {
            tool_name: format!("bcode_structured_{}", request.name),
            output_name: request.name.clone(),
            schema: request.schema.clone(),
        })
    }

    /// Return whether a provider tool name identifies this synthetic result tool.
    #[must_use]
    pub fn matches_tool_name(&self, name: &str) -> bool {
        name == self.tool_name
    }

    /// Return the provider-facing synthetic tool definition.
    #[must_use]
    pub fn tool(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.tool_name.clone(),
            description: format!("Return the final {} value", self.output_name),
            input_schema: self.schema.clone(),
        }
    }

    /// Convert the intercepted synthetic call into portable assistant JSON text.
    ///
    /// `null`s standing for omitted optional properties (as strict tool dialects produce) are
    /// removed against the constraint schema.
    ///
    /// # Errors
    ///
    /// Returns an error when the call targets another tool or its arguments cannot be serialized.
    pub fn completed_text(&self, call: &ToolCall) -> Result<String, ProviderError> {
        if call.name != self.tool_name {
            return Err(simple_provider_error(
                "unexpected_structured_output_tool",
                ProviderErrorCategory::InvalidRequest,
                format!(
                    "expected synthetic tool '{}', got '{}'",
                    self.tool_name, call.name
                ),
            ));
        }
        let value =
            bcode_model_schema::omit_null_optional_properties(&self.schema, call.arguments.clone());
        serde_json::to_string(&value).map_err(|error| {
            simple_provider_error(
                "invalid_structured_output_arguments",
                ProviderErrorCategory::InvalidRequest,
                error.to_string(),
            )
        })
    }
}

fn simple_provider_error(
    code: &str,
    category: ProviderErrorCategory,
    message: impl Into<String>,
) -> ProviderError {
    ProviderError {
        code: code.to_string(),
        category,
        message: message.into(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

const MAX_STRUCTURED_CANDIDATE_INPUT_BYTES: usize = 1024 * 1024;
const MAX_STRUCTURED_CANDIDATES: usize = 128;
const MAX_STRUCTURED_CANDIDATE_BYTES: usize = 256 * 1024;

/// Syntactic envelope in which a structured JSON candidate was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StructuredCandidateEnvelope {
    /// The complete trimmed model output was one JSON value.
    Exact,
    /// One complete `json` Markdown fence contained the value.
    JsonFence,
    /// One complete unlabeled Markdown fence contained the value.
    UnlabeledFence,
    /// A JSON object or array was embedded in model prose.
    Embedded,
}

/// One bounded parseable object or array discovered in model output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredJsonCandidate {
    /// Byte range in the original model output.
    pub range: std::ops::Range<usize>,
    /// Parsed JSON value.
    pub value: serde_json::Value,
    /// Canonical compact JSON used to deduplicate equivalent candidates.
    pub canonical_json: String,
    /// Syntactic envelope used to discover the value.
    pub envelope: StructuredCandidateEnvelope,
}

/// Catalog every bounded parseable JSON object or array in model output.
///
/// The cataloger never chooses a value and never interprets surrounding prose. It parses only
/// complete objects and arrays, bounds both work and memory, and records containment ranges so the
/// application can prefer maximal candidates after canonical schema validation.
///
/// Values over 256 KiB, and embedded values in a code fence labeled other than `json`, are skipped
/// without an error.
///
/// # Errors
///
/// Returns an error when the response exceeds 1 MiB, candidate enumeration exceeds 128, or a
/// parsed candidate cannot be canonically encoded.
pub fn catalog_structured_json_candidates(
    text: &str,
) -> Result<Vec<StructuredJsonCandidate>, String> {
    if text.len() > MAX_STRUCTURED_CANDIDATE_INPUT_BYTES {
        return Err(format!(
            "structured output exceeds {MAX_STRUCTURED_CANDIDATE_INPUT_BYTES} bytes"
        ));
    }
    let mut candidates = Vec::new();
    let trimmed_start = text.len().saturating_sub(text.trim_start().len());
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && matches!(
            value,
            serde_json::Value::Object(_) | serde_json::Value::Array(_)
        )
    {
        push_structured_candidate(
            &mut candidates,
            trimmed_start..trimmed_start + trimmed.len(),
            value,
            StructuredCandidateEnvelope::Exact,
        )?;
    }
    catalog_fenced_candidates(text, &mut candidates)?;
    for (start, character) in text.char_indices() {
        if !matches!(character, '{' | '[') {
            continue;
        }
        if candidates.len() >= MAX_STRUCTURED_CANDIDATES {
            return Err(format!(
                "structured output exceeds {MAX_STRUCTURED_CANDIDATES} candidate starts"
            ));
        }
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter();
        let Ok(Some(value)) = stream.next().transpose() else {
            continue;
        };
        let consumed = stream.byte_offset();
        if consumed == 0 || consumed > MAX_STRUCTURED_CANDIDATE_BYTES {
            continue;
        }
        if !matches!(
            value,
            serde_json::Value::Object(_) | serde_json::Value::Array(_)
        ) {
            continue;
        }
        if inside_non_json_fence(text, start) {
            continue;
        }
        push_structured_candidate(
            &mut candidates,
            start..start + consumed,
            value,
            StructuredCandidateEnvelope::Embedded,
        )?;
    }
    candidates.sort_by_key(|candidate| (candidate.range.start, candidate.range.end));
    candidates.dedup_by(|left, right| {
        left.range == right.range && left.canonical_json == right.canonical_json
    });
    Ok(candidates)
}

/// Select the uniquely strongest valid structured candidate.
///
/// Selection prefers an exact whole response, then a complete JSON/unlabeled fence, then a maximal
/// embedded value. Equivalent canonical values are deduplicated. Distinct equally strong values
/// fail closed rather than using prose, position, provider identity, or renderer metadata as a
/// semantic tie-breaker.
///
/// # Errors
///
/// Returns an error when no candidate satisfies `is_valid` or multiple distinct strongest values
/// remain after deterministic structural ranking and deduplication.
pub fn select_structured_json_candidate(
    candidates: &[StructuredJsonCandidate],
    mut is_valid: impl FnMut(&serde_json::Value) -> bool,
) -> Result<serde_json::Value, String> {
    let valid = candidates
        .iter()
        .filter(|candidate| is_valid(&candidate.value))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return Err("structured output contains no schema-valid JSON candidate".to_string());
    }
    let maximal = valid
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.envelope != StructuredCandidateEnvelope::Embedded
                || !valid.iter().any(|other| {
                    other.envelope == StructuredCandidateEnvelope::Embedded
                        && other.range.start <= candidate.range.start
                        && other.range.end >= candidate.range.end
                        && other.range != candidate.range
                })
        })
        .collect::<Vec<_>>();
    let Some(best_rank) = maximal
        .iter()
        .map(|candidate| structured_candidate_rank(candidate.envelope))
        .max()
    else {
        return Err("structured output contains no maximal schema-valid candidate".to_string());
    };
    let mut best = maximal
        .into_iter()
        .filter(|candidate| structured_candidate_rank(candidate.envelope) == best_rank)
        .collect::<Vec<_>>();
    best.sort_by(|left, right| left.canonical_json.cmp(&right.canonical_json));
    best.dedup_by(|left, right| left.canonical_json == right.canonical_json);
    if best.len() != 1 {
        return Err(format!(
            "structured output is ambiguous: {} distinct strongest candidates match the schema",
            best.len()
        ));
    }
    Ok(best[0].value.clone())
}

/// Catalog and select one structured candidate with deterministic ambiguity handling.
///
/// When the entire trimmed text is one JSON value that satisfies `is_valid`, it is accepted
/// regardless of shape, so exact primitive contracts (a bare number, string, or boolean) work
/// when the provider returns exactly that value. Primitive JSON contracts are intentionally
/// unsupported for *embedded* scanning because arbitrary prose contains too many ambiguous
/// primitive tokens; only objects and arrays are cataloged from fences and surrounding text.
///
/// # Errors
///
/// Returns cataloging errors and the selection errors documented by
/// [`select_structured_json_candidate`].
pub fn extract_structured_json_candidate(
    text: &str,
    mut is_valid: impl FnMut(&serde_json::Value) -> bool,
) -> Result<serde_json::Value, String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim())
        && is_valid(&value)
    {
        return Ok(value);
    }
    let candidates = catalog_structured_json_candidates(text)?;
    select_structured_json_candidate(&candidates, is_valid)
}

const fn structured_candidate_rank(envelope: StructuredCandidateEnvelope) -> u8 {
    match envelope {
        StructuredCandidateEnvelope::Exact => 3,
        StructuredCandidateEnvelope::JsonFence | StructuredCandidateEnvelope::UnlabeledFence => 2,
        StructuredCandidateEnvelope::Embedded => 1,
    }
}

fn push_structured_candidate(
    candidates: &mut Vec<StructuredJsonCandidate>,
    range: std::ops::Range<usize>,
    value: serde_json::Value,
    envelope: StructuredCandidateEnvelope,
) -> Result<(), String> {
    if range.len() > MAX_STRUCTURED_CANDIDATE_BYTES {
        return Ok(());
    }
    let canonical_json = serde_json::to_string(&value)
        .map_err(|error| format!("failed to canonicalize structured candidate: {error}"))?;
    candidates.push(StructuredJsonCandidate {
        range,
        value,
        canonical_json,
        envelope,
    });
    Ok(())
}

fn inside_non_json_fence(text: &str, candidate_start: usize) -> bool {
    let prefix = &text[..candidate_start];
    let Some(open) = prefix.rfind("```") else {
        return false;
    };
    if prefix[open + 3..].contains("```") {
        return false;
    }
    let Some(newline) = text[open + 3..].find('\n') else {
        return false;
    };
    let language = text[open + 3..open + 3 + newline].trim();
    !language.is_empty() && !language.eq_ignore_ascii_case("json")
}

fn catalog_fenced_candidates(
    text: &str,
    candidates: &mut Vec<StructuredJsonCandidate>,
) -> Result<(), String> {
    let mut offset = 0;
    while let Some(relative_open) = text[offset..].find("```") {
        let open = offset + relative_open;
        let after_marker = open + 3;
        let Some(relative_newline) = text[after_marker..].find('\n') else {
            break;
        };
        let newline = after_marker + relative_newline;
        let language = text[after_marker..newline].trim();
        let body_start = newline + 1;
        let Some(relative_close) = text[body_start..].find("```") else {
            break;
        };
        let close = body_start + relative_close;
        if (language.is_empty() || language.eq_ignore_ascii_case("json"))
            && let Ok(value) =
                serde_json::from_str::<serde_json::Value>(text[body_start..close].trim())
            && matches!(
                value,
                serde_json::Value::Object(_) | serde_json::Value::Array(_)
            )
        {
            push_structured_candidate(
                candidates,
                body_start..close,
                value,
                if language.is_empty() {
                    StructuredCandidateEnvelope::UnlabeledFence
                } else {
                    StructuredCandidateEnvelope::JsonFence
                },
            )?;
        }
        offset = close + 3;
    }
    Ok(())
}

/// Outcome from a provider streaming turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamOutcome {
    /// The model finished with a normal assistant response.
    Finished,
    /// The model requested one or more tool calls.
    ToolCall,
    /// The model exhausted its output token budget before finishing.
    ///
    /// Distinct from [`Self::ToolCall`] because a truncated turn may have started a tool call
    /// without completing it, so no complete tool call is available to execute.
    MaxTokens,
    /// The provider declined the request without producing a normal answer.
    Refusal,
    /// The turn was cancelled by the host.
    Cancelled,
}

/// Allocates stable monotonic positions for flat semantic provider events.
///
/// A provider queues flat events internally and positions them with one allocator per
/// [`bcode_model::contract::OP_RUN_TURN`] stream as it forwards them to the host.
#[derive(Debug, Clone, Default)]
pub struct ProviderOutputPositionAllocator {
    next_position: u64,
    active_text_position: Option<TurnOutputPosition>,
    reasoning_positions: BTreeMap<String, TurnOutputPosition>,
    tool_positions: BTreeMap<String, TurnOutputPosition>,
}

impl ProviderOutputPositionAllocator {
    /// Convert a flat semantic event to a positioned output envelope.
    ///
    /// Already-positioned and non-semantic lifecycle events pass through unchanged, as does
    /// `ReasoningDelta`, which has no positioned form.
    #[must_use]
    pub fn position(&mut self, event: ProviderTurnEvent) -> ProviderTurnEvent {
        match event {
            ProviderTurnEvent::Output { position, event } => {
                self.next_position = self.next_position.max(position.saturating_add(1));
                self.remember_position(TurnOutputPosition::new(position), &event);
                ProviderTurnEvent::Output { position, event }
            }
            ProviderTurnEvent::TextDelta { text } => {
                let position = self
                    .active_text_position
                    .unwrap_or_else(|| self.allocate_text_position());
                ProviderTurnEvent::output(position, ProviderOutputEvent::TextDelta { text })
            }
            ProviderTurnEvent::ReasoningActivity { event } => {
                self.active_text_position = None;
                let activity_id = event.activity_id().to_owned();
                let position = self
                    .reasoning_positions
                    .get(&activity_id)
                    .copied()
                    .unwrap_or_else(|| {
                        let position = self.allocate();
                        self.reasoning_positions.insert(activity_id, position);
                        position
                    });
                ProviderTurnEvent::output(
                    position,
                    ProviderOutputEvent::ReasoningActivity { event },
                )
            }
            ProviderTurnEvent::ToolCallStarted { call_id, name } => {
                self.active_text_position = None;
                let position = self.tool_position(&call_id);
                ProviderTurnEvent::output(
                    position,
                    ProviderOutputEvent::ToolCallStarted { call_id, name },
                )
            }
            ProviderTurnEvent::ToolCallDelta { call_id, delta } => {
                self.active_text_position = None;
                let position = self.tool_position(&call_id);
                ProviderTurnEvent::output(
                    position,
                    ProviderOutputEvent::ToolCallDelta { call_id, delta },
                )
            }
            ProviderTurnEvent::ToolCallFinished { call } => {
                self.active_text_position = None;
                let position = self.tool_position(&call.id);
                ProviderTurnEvent::output(position, ProviderOutputEvent::ToolCallFinished { call })
            }
            event => event,
        }
    }

    const fn allocate_text_position(&mut self) -> TurnOutputPosition {
        let position = self.allocate();
        self.active_text_position = Some(position);
        position
    }

    fn tool_position(&mut self, call_id: &str) -> TurnOutputPosition {
        self.tool_positions
            .get(call_id)
            .copied()
            .unwrap_or_else(|| {
                let position = self.allocate();
                self.tool_positions.insert(call_id.to_owned(), position);
                position
            })
    }

    const fn allocate(&mut self) -> TurnOutputPosition {
        let position = TurnOutputPosition::new(self.next_position);
        self.next_position = self.next_position.saturating_add(1);
        position
    }

    fn remember_position(&mut self, position: TurnOutputPosition, event: &ProviderOutputEvent) {
        match event {
            ProviderOutputEvent::TextDelta { .. } => self.active_text_position = Some(position),
            ProviderOutputEvent::ReasoningActivity { event } => {
                self.active_text_position = None;
                self.reasoning_positions
                    .insert(event.activity_id().to_owned(), position);
            }
            ProviderOutputEvent::ToolCallStarted { call_id, .. }
            | ProviderOutputEvent::ToolCallDelta { call_id, .. } => {
                self.active_text_position = None;
                self.tool_positions.insert(call_id.clone(), position);
            }
            ProviderOutputEvent::ToolCallFinished { call } => {
                self.active_text_position = None;
                self.tool_positions.insert(call.id.clone(), position);
            }
        }
    }
}

#[cfg(test)]
mod attempt_timing_transport_tests {
    use super::*;

    #[test]
    fn timing_transport_requires_explicit_acceptance() {
        let state = TurnState::default();
        let event = ProviderTurnEvent::AttemptTiming {
            timing: bcode_model::ProviderAttemptTiming {
                attempt: 1,
                retry_wait_before_ms: 0,
                auth_ready_ms: None,
                http_send_ms: None,
                response_headers_ms: None,
                first_semantic_ms: None,
                first_output_ms: None,
                last_output_ms: None,
                first_output_bytes_ms: None,
                last_output_bytes_ms: None,
                output_event_count: None,
                output_delta_bytes: None,
                stream_chunk_count: None,
                stream_body_bytes: None,
                max_inter_chunk_gap_ms: None,
                stream_terminal_ms: None,
                terminal_ms: 0,
                outcome: bcode_model::ProviderAttemptOutcome::Cancelled,
            },
        };
        state.push(event.clone());
        assert_eq!(state.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
        state.enable_attempt_timing();
        state.push(event.clone());
        assert_eq!(state.drain(), vec![event]);
        state.push(ProviderTurnEvent::TurnFinished {
            stop_reason: bcode_model::StopReason::Cancelled,
        });
        assert_eq!(state.drain().len(), 1);
        state.push(ProviderTurnEvent::AttemptTiming {
            timing: bcode_model::ProviderAttemptTiming {
                attempt: 2,
                retry_wait_before_ms: 0,
                auth_ready_ms: None,
                http_send_ms: None,
                response_headers_ms: None,
                first_semantic_ms: None,
                first_output_ms: None,
                last_output_ms: None,
                first_output_bytes_ms: None,
                last_output_bytes_ms: None,
                output_event_count: None,
                output_delta_bytes: None,
                stream_chunk_count: None,
                stream_body_bytes: None,
                max_inter_chunk_gap_ms: None,
                stream_terminal_ms: None,
                terminal_ms: 0,
                outcome: bcode_model::ProviderAttemptOutcome::Cancelled,
            },
        });
        assert_eq!(state.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
    }
}

/// Queued event/cancellation state for one provider turn.
#[derive(Debug, Clone, Default)]
pub struct TurnState {
    events: Arc<Mutex<VecDeque<ProviderTurnEvent>>>,
    original_usage_enabled: Arc<AtomicBool>,
    attempt_timing_enabled: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    terminal: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    produced: Arc<Notify>,
    diagnostics: ProviderDiagnostics,
    structured_output: Arc<Mutex<Option<StructuredOutputCapture>>>,
    tool_calls: Arc<Mutex<Option<ToolCallDecoder>>>,
}

impl TurnState {
    /// Publish tool calls decoded through `schemas`.
    ///
    /// Install this before the provider streams output for a request whose tool schemas were
    /// replaced by `schemas`' wire schemas. See [`ToolCallDecoder`] for what is published.
    /// Installing schemas without adapted tools removes any earlier decoder.
    pub fn decode_tool_calls(&self, schemas: ToolWireSchemas) {
        if let Ok(mut decoder) = self.tool_calls.lock() {
            *decoder = schemas.is_adapted().then(|| ToolCallDecoder::new(schemas));
        }
    }

    /// Hold text deltas until the turn ends and publish them decoded through `encoding`.
    ///
    /// Install this before the provider streams output for a request whose structured-output
    /// schema was replaced by `encoding`'s wire schema. See [`StructuredOutputCapture::finish`]
    /// for what is published at each kind of turn end.
    pub fn capture_structured_output(&self, encoding: StructuredOutputWireEncoding) {
        if let Ok(mut capture) = self.structured_output.lock() {
            *capture = Some(StructuredOutputCapture::new(encoding));
        }
    }

    /// Route `event` through an installed structured-output capture.
    ///
    /// Returns the events to publish instead, or `None` when the event is unaffected.
    fn captured(&self, event: &ProviderTurnEvent) -> Option<Vec<ProviderTurnEvent>> {
        let mut capture = self.structured_output.lock().ok()?;
        match event {
            ProviderTurnEvent::TextDelta { text } => {
                capture.as_mut()?.absorb(text);
                Some(Vec::new())
            }
            event if StructuredOutputCapture::ends_with(event) => {
                Some(capture.take()?.finish(event.clone()))
            }
            _ => None,
        }
    }

    /// Bind the originating observer context before publishing any turn events.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: ProviderDiagnostics) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// Return observation-only hooks for adapted requests and raw protocol frames.
    #[must_use]
    pub const fn diagnostics(&self) -> &ProviderDiagnostics {
        &self.diagnostics
    }
    /// Queue a provider event for the turn's stream to forward to the host.
    ///
    /// Events published after `TurnFinished` are ignored, even after the terminal
    /// event has been drained. Terminal publication does not acknowledge worker release.
    /// `AttemptTiming` and `OriginalUsage` events are dropped unless enabled first.
    pub fn push(&self, event: ProviderTurnEvent) {
        if let Some(events) = self.captured(&event) {
            for event in events {
                self.push(event);
            }
            return;
        }
        let event = match self.tool_calls.lock().ok().as_deref_mut() {
            Some(Some(decoder)) => match decoder.filter(event) {
                Some(event) => event,
                None => return,
            },
            _ => event,
        };
        if matches!(event, ProviderTurnEvent::AttemptTiming { .. })
            && !self.attempt_timing_enabled.load(Ordering::Acquire)
        {
            return;
        }
        if matches!(event, ProviderTurnEvent::OriginalUsage { .. })
            && !self.original_usage_enabled.load(Ordering::Acquire)
        {
            return;
        }
        let Ok(mut events) = self.events.lock() else {
            return;
        };
        if self.terminal.load(Ordering::Acquire) {
            return;
        }
        if matches!(&event, ProviderTurnEvent::TurnFinished { .. }) {
            self.terminal.store(true, Ordering::Release);
        }
        self.diagnostics.event(&event);
        events.push_back(event);
        drop(events);
        self.produced.notify_one();
    }

    /// Whether this provider transport accepts private original evidence for its current host.
    #[must_use]
    pub fn original_usage_enabled(&self) -> bool {
        self.original_usage_enabled.load(Ordering::Acquire)
    }

    /// Opt in to private billing evidence on this provider turn.
    pub fn enable_original_usage(&self) {
        self.original_usage_enabled.store(true, Ordering::Release);
    }

    /// Accept version-1 attempt timing events after capability negotiation.
    /// Disabled by default; does not enable provider instrumentation by itself.
    pub fn enable_attempt_timing(&self) {
        self.attempt_timing_enabled.store(true, Ordering::Release);
    }

    /// Drain currently queued provider events.
    #[must_use]
    pub fn drain(&self) -> Vec<ProviderTurnEvent> {
        self.events
            .lock()
            .map_or_else(|_| Vec::new(), |mut events| events.drain(..).collect())
    }

    /// Wait until events are queued, and take them. One consumer waits at a time.
    pub async fn produced(&self) -> Vec<ProviderTurnEvent> {
        loop {
            let events = self.drain();
            if !events.is_empty() {
                return events;
            }
            // Keeps a permit, so an event queued since the drain still wakes this wait.
            self.produced.notified().await;
        }
    }

    /// Mark the turn as cancelled and wake stream workers.
    pub fn cancel(&self) {
        self.diagnostics.cancellation_requested();
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    /// Return true once the host has requested cancellation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Wait for cancellation, including cancellation requested before this wait began.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Notify fired when the host requests cancellation.
    ///
    /// Prefer [`Self::cancelled`] when waiting: raw notifications do not retain cancellation.
    #[must_use]
    pub fn cancel_notify(&self) -> Arc<Notify> {
        self.cancel_notify.clone()
    }
}

/// In-memory active-turn store of a provider plugin.
///
/// Dropping the store requests cancellation for retained turns. Execution owners must still
/// await worker termination before releasing the resources those workers use.
#[derive(Debug, Default)]
pub struct TurnStore {
    next_turn: u64,
    turns: BTreeMap<String, TurnState>,
}

impl Drop for TurnStore {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

impl TurnStore {
    /// Insert a new turn and return its provider turn id and state.
    ///
    /// The turn's `TurnStarted` event is already queued.
    ///
    /// # Panics
    ///
    /// Panics before modifying the store if the turn identity space is exhausted.
    pub fn insert_started(&mut self, id_prefix: &str) -> (String, TurnState) {
        self.insert_started_with_diagnostics(id_prefix, ProviderDiagnostics::current())
    }

    /// Insert a request with explicit originating capture, including at a plugin boundary.
    /// Request identity must already be present in the supplied capture correlation. This does
    /// not derive identity from metadata or enable observation implicitly. As with
    /// [`Self::insert_started`], `TurnStarted` is already queued.
    ///
    /// # Panics
    /// Panics before modifying the store if the turn identity space is exhausted.
    pub fn insert_started_for_request(
        &mut self,
        id_prefix: &str,
        request: &bcode_model::ModelTurnRequest,
        diagnostics: ProviderDiagnostics,
    ) -> (String, TurnState) {
        diagnostics.request(request);
        self.insert_started_with_diagnostics(id_prefix, diagnostics)
    }

    fn insert_started_with_diagnostics(
        &mut self,
        id_prefix: &str,
        diagnostics: ProviderDiagnostics,
    ) -> (String, TurnState) {
        self.next_turn = self
            .next_turn
            .checked_add(1)
            .expect("provider turn identity exhausted");
        let provider_turn_id = format!("{id_prefix}-{}", self.next_turn);
        let turn = TurnState::default().with_diagnostics(diagnostics);
        turn.push(ProviderTurnEvent::TurnStarted);
        self.turns.insert(provider_turn_id.clone(), turn.clone());
        (provider_turn_id, turn)
    }

    /// Drain queued events for a provider turn.
    #[must_use]
    pub fn drain(&self, provider_turn_id: &str) -> Vec<ProviderTurnEvent> {
        self.turns
            .get(provider_turn_id)
            .map_or_else(Vec::new, TurnState::drain)
    }

    /// Cancel a provider turn if it is active.
    pub fn cancel(&self, provider_turn_id: &str) {
        if let Some(turn) = self.turns.get(provider_turn_id) {
            turn.cancel();
        }
    }

    /// Request cancellation for every retained turn without releasing its store entry.
    ///
    /// Execution owners may use this before awaiting worker teardown. Entries remain available
    /// for reconciliation if teardown times out.
    pub fn cancel_all(&self) {
        for turn in self.turns.values() {
            turn.cancel();
        }
    }

    /// Cancel all retained turns and release their store entries without reusing turn IDs.
    ///
    /// External handles observe cancellation. This requests worker cancellation; it does not
    /// acknowledge worker termination, which remains the execution owner's responsibility.
    pub fn finish_all(&mut self) {
        self.cancel_all();
        self.turns.clear();
    }

    /// Cancel and remove a provider turn from the active store.
    pub fn finish(&mut self, provider_turn_id: &str) {
        if let Some(turn) = self.turns.remove(provider_turn_id) {
            turn.cancel();
        }
    }
}

const REDACTED_DIAGNOSTIC: &str = "[REDACTED]";
const MAX_PROVIDER_DIAGNOSTIC_CHARS: usize = 4_096;
/// Headers whose value is a scheme and its credentials.
const AUTHORIZATION_KEYS: &[&str] = &["authorization", "proxy-authorization"];
const SENSITIVE_DIAGNOSTIC_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "x-api-key",
    "access_token",
    "refresh_token",
    "client_secret",
    "password",
    "passwd",
    "secret",
    "secret_access_key",
    "aws_secret_access_key",
    "session_token",
    "aws_session_token",
];

/// Redact credential-shaped values from an upstream provider diagnostic and bound its size.
///
/// Adapters must apply this before copying an upstream message into `ProviderError::message`,
/// `provider_message`, or a preserved source. The sanitizer recognizes common header, JSON, form,
/// query-string, URL-userinfo, bearer/basic-token, AWS access-key, bare prefixed API-key/token,
/// and JWT shapes, redacting before truncation. An `Authorization` value is redacted whole,
/// whatever its scheme. It deliberately does not promise reversible or lossless diagnostics.
#[must_use]
pub fn sanitize_provider_diagnostic(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let mut spans = Vec::new();
    for key in SENSITIVE_DIAGNOSTIC_KEYS {
        collect_assignment_spans(message, &lower, key, assignment_value_span, &mut spans);
    }
    for key in AUTHORIZATION_KEYS {
        collect_assignment_spans(message, &lower, key, authorization_value_span, &mut spans);
    }
    for scheme in ["bearer ", "basic "] {
        collect_scheme_spans(message, &lower, scheme, &mut spans);
    }
    collect_url_userinfo_spans(message, &mut spans);
    collect_aws_access_key_spans(message, &mut spans);
    collect_prefixed_token_spans(message, &lower, &mut spans);
    collect_jwt_spans(message, &mut spans);
    let redacted = replace_spans(message, spans);
    truncate_diagnostic(&redacted)
}

fn collect_assignment_spans(
    message: &str,
    lower: &str,
    key: &str,
    value_span: fn(&[u8], usize) -> (usize, usize),
    spans: &mut Vec<(usize, usize)>,
) {
    let bytes = message.as_bytes();
    let mut search_from = 0;
    while let Some(relative) = lower[search_from..].find(key) {
        let start = search_from + relative;
        let key_end = start + key.len();
        search_from = key_end;
        if start > 0 && is_identifier_byte(bytes[start - 1]) {
            continue;
        }
        // The quotes of JSON inside a JSON text are escaped.
        let mut cursor = skip(bytes, key_end, |byte| byte == b'\\');
        if cursor < bytes.len() && matches!(bytes[cursor], b'\'' | b'"') {
            cursor += 1;
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || !matches!(bytes[cursor], b':' | b'=') {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            continue;
        }
        let (value_start, value_end) = value_span(bytes, cursor);
        if value_start < value_end {
            spans.push((value_start, value_end));
        }
    }
}

const fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// The first position from `cursor` on whose byte `skipped` does not hold for.
fn skip(bytes: &[u8], cursor: usize, skipped: impl Fn(u8) -> bool) -> usize {
    bytes[cursor..]
        .iter()
        .position(|byte| !skipped(*byte))
        .map_or(bytes.len(), |offset| cursor + offset)
}

const fn is_quote(byte: u8) -> bool {
    matches!(byte, b'\'' | b'"')
}

/// The inside of the quoted text at `cursor`, when there is one. Its closing quote has no more
/// backslashes before it than the opening one; without a closing quote it goes to the end.
fn quoted_span(bytes: &[u8], cursor: usize) -> Option<(usize, usize)> {
    let opening = skip(bytes, cursor, |byte| byte == b'\\');
    let quote = bytes.get(opening).copied().filter(|byte| is_quote(*byte))?;
    let escapes = opening - cursor;
    let start = opening + 1;
    let mut backslashes = 0;
    for (offset, byte) in bytes[start..].iter().enumerate() {
        if *byte == quote && backslashes <= escapes {
            return Some((start, start + offset - backslashes));
        }
        backslashes = if *byte == b'\\' { backslashes + 1 } else { 0 };
    }
    Some((start, bytes.len()))
}

fn assignment_value_span(bytes: &[u8], cursor: usize) -> (usize, usize) {
    quoted_span(bytes, cursor).unwrap_or_else(|| (cursor, unquoted_end(bytes, cursor)))
}

fn unquoted_end(bytes: &[u8], cursor: usize) -> usize {
    skip(bytes, cursor, |byte| {
        !byte.is_ascii_whitespace() && !matches!(byte, b'&' | b',' | b';' | b'}' | b']')
    })
}

/// The value of an `Authorization` header: a scheme and its credentials, which are one word or a
/// list of `name=value` parameters separated by commas.
fn authorization_value_span(bytes: &[u8], cursor: usize) -> (usize, usize) {
    if let Some(span) = quoted_span(bytes, cursor) {
        return span;
    }
    if let Some(span) = quoted_list_span(bytes, cursor) {
        return span;
    }
    let is_space = |byte| matches!(byte, b' ' | b'\t');
    let scheme_end = unquoted_end(bytes, cursor);
    let credentials = skip(bytes, scheme_end, is_space);
    if credentials == scheme_end {
        return (cursor, scheme_end);
    }
    let mut end = credential_end(bytes, credentials);
    loop {
        let comma = skip(bytes, end, is_space);
        if bytes.get(comma) != Some(&b',') {
            return (cursor, end);
        }
        let next = skip(bytes, comma + 1, is_space);
        let next_end = credential_end(bytes, next);
        if !bytes[next..next_end].contains(&b'=') {
            return (cursor, end);
        }
        end = next_end;
    }
}

/// From the first to the last value of the list of quoted texts at `cursor`, as `["a", "b"]`, without
/// the outer quotes. A list that does not end goes to the end.
fn quoted_list_span(bytes: &[u8], cursor: usize) -> Option<(usize, usize)> {
    if bytes.get(cursor) != Some(&b'[') {
        return None;
    }
    let separates = |byte: u8| byte.is_ascii_whitespace() || matches!(byte, b'[' | b',');
    let (start, mut end) = quoted_span(bytes, skip(bytes, cursor, separates))?;
    loop {
        let quote = skip(bytes, end, |byte| byte == b'\\');
        let next = skip(bytes, (quote + 1).min(bytes.len()), separates);
        match quoted_span(bytes, next) {
            Some((_, next_end)) => end = next_end,
            None => return Some((start, end)),
        }
    }
}

/// The end of the credential or `name=value` parameter at `cursor`, whose value can be quoted.
fn credential_end(bytes: &[u8], cursor: usize) -> usize {
    let mut end = cursor;
    while end < bytes.len() {
        let opens = end == cursor || bytes[end - 1] == b'=';
        if opens && let Some((_, closing)) = quoted_span(bytes, end) {
            // The closing quote, with the backslashes that escape it.
            let quote = skip(bytes, closing, |byte| byte == b'\\');
            end = (quote + 1).min(bytes.len());
        } else if bytes[end].is_ascii_whitespace()
            || is_quote(bytes[end])
            || matches!(bytes[end], b',' | b'}' | b']')
        {
            break;
        } else {
            end += 1;
        }
    }
    end
}

fn collect_scheme_spans(message: &str, lower: &str, scheme: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = message.as_bytes();
    let mut search_from = 0;
    while let Some(relative) = lower[search_from..].find(scheme) {
        let start = skip(bytes, search_from + relative + scheme.len(), |byte| {
            matches!(byte, b' ' | b'\t')
        });
        let end = skip(bytes, start, |byte| {
            !byte.is_ascii_whitespace() && !matches!(byte, b',' | b';' | b'"' | b'\'')
        });
        if start < end {
            spans.push((start, end));
        }
        search_from = end;
    }
}

/// Collect the whole userinfo of each URL. The user part is redacted as well, because access tokens
/// are commonly passed there, with or without a password.
fn collect_url_userinfo_spans(message: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = message.as_bytes();
    let mut search_from = 0;
    while let Some(relative) = message[search_from..].find("://") {
        let authority_start = search_from + relative + 3;
        let authority_end = bytes[authority_start..]
            .iter()
            .position(|byte| matches!(byte, b'/' | b'?' | b'#' | b' ' | b'\n' | b'\r'))
            .map_or(bytes.len(), |offset| authority_start + offset);
        if let Some(at_offset) = bytes[authority_start..authority_end]
            .iter()
            .rposition(|byte| *byte == b'@')
            && at_offset > 0
        {
            spans.push((authority_start, authority_start + at_offset));
        }
        search_from = authority_end;
    }
}

fn collect_aws_access_key_spans(message: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = message.as_bytes();
    for start in 0..bytes.len().saturating_sub(19) {
        if matches!(&bytes[start..start + 4], b"AKIA" | b"ASIA")
            && bytes[start + 4..start + 20]
                .iter()
                .all(u8::is_ascii_alphanumeric)
        {
            spans.push((start, start + 20));
        }
    }
}

const fn is_bare_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

fn bare_token_end(bytes: &[u8], start: usize) -> usize {
    let mut end = skip(bytes, start, is_bare_token_byte);
    while end > start && bytes[end - 1] == b'.' {
        end -= 1;
    }
    end
}

fn collect_prefixed_token_spans(message: &str, lower: &str, spans: &mut Vec<(usize, usize)>) {
    const CASE_INSENSITIVE_PREFIXES: &[(&str, usize)] = &[
        ("sk-", 4),
        ("sk_", 4),
        ("pk-", 4),
        ("pk_", 4),
        ("rk-", 4),
        ("rk_", 4),
        ("xai-", 4),
        ("ghp_", 4),
        ("gho_", 4),
        ("ghu_", 4),
        ("ghs_", 4),
        ("ghr_", 4),
        ("github_pat_", 4),
        ("glpat-", 4),
    ];
    let bytes = message.as_bytes();
    for &(prefix, min_body) in CASE_INSENSITIVE_PREFIXES {
        let mut search_from = 0;
        while let Some(relative) = lower[search_from..].find(prefix) {
            let start = search_from + relative;
            let body_start = start + prefix.len();
            // Skip only mid-word matches preceded by an alphanumeric letter/digit (e.g. `disk-`),
            // so separator-joined tokens such as `credential-sk-...` or `key_sk-...` are redacted.
            if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                search_from = body_start;
                continue;
            }
            let end = bare_token_end(bytes, body_start);
            if end.saturating_sub(body_start) >= min_body
                && bytes[body_start..end].iter().any(u8::is_ascii_alphanumeric)
            {
                spans.push((start, end));
                search_from = end;
            } else {
                search_from = body_start;
            }
        }
    }
    let mut search_from = 0;
    while let Some(relative) = message[search_from..].find("AIza") {
        let start = search_from + relative;
        let body_start = start + 4;
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            search_from = body_start;
            continue;
        }
        let end = bare_token_end(bytes, body_start);
        if end.saturating_sub(body_start) >= 12 {
            spans.push((start, end));
            search_from = end;
        } else {
            search_from = body_start;
        }
    }
}

fn collect_jwt_spans(message: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = message.as_bytes();
    let mut search_from = 0;
    while let Some(relative) = message[search_from..].find("eyJ") {
        let start = search_from + relative;
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            search_from = start + 3;
            continue;
        }
        let end = bare_token_end(bytes, start);
        let token = &message[start..end];
        let mut parts = token.split('.');
        if let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && header.len() >= 8
            && payload.starts_with("eyJ")
            && payload.len() >= 8
            && signature.len() >= 8
        {
            spans.push((start, end));
            search_from = end;
        } else {
            search_from = start + 3;
        }
    }
}

fn replace_spans(message: &str, mut spans: Vec<(usize, usize)>) -> String {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        if let Some((_, previous_end)) = merged.last_mut()
            && start <= *previous_end
        {
            *previous_end = (*previous_end).max(end);
        } else {
            merged.push((start, end));
        }
    }
    let mut output = String::with_capacity(message.len());
    let mut cursor = 0;
    for (start, end) in merged {
        if !message.is_char_boundary(start) || !message.is_char_boundary(end) || start < cursor {
            continue;
        }
        output.push_str(&message[cursor..start]);
        output.push_str(REDACTED_DIAGNOSTIC);
        cursor = end;
    }
    output.push_str(&message[cursor..]);
    output
}

fn truncate_diagnostic(message: &str) -> String {
    let mut chars = message.chars();
    let prefix = chars
        .by_ref()
        .take(MAX_PROVIDER_DIAGNOSTIC_CHARS)
        .collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…[TRUNCATED]")
    } else {
        prefix
    }
}

/// Build a normalized provider error.
///
/// It is marked retryable for the network, timeout, rate-limit, provider-internal and overloaded
/// categories. `message` is stored as given, without sanitizing.
#[must_use]
pub fn provider_error(
    code: impl Into<String>,
    category: ProviderErrorCategory,
    message: impl Into<String>,
) -> ProviderError {
    ProviderError {
        code: code.into(),
        category,
        message: message.into(),
        retryable: matches!(
            category,
            ProviderErrorCategory::Network
                | ProviderErrorCategory::Timeout
                | ProviderErrorCategory::RateLimit
                | ProviderErrorCategory::ProviderInternal
                | ProviderErrorCategory::Overloaded
        ),
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

/// Longest delay a retry hint may ask for. Provider quota windows reset within a month, so a later
/// time is a misread or bogus value and must not disable an account for longer.
const MAX_RETRY_DELAY_SECONDS: u64 = 31 * 24 * 60 * 60;

/// Numbers from here on are Unix times rather than delays: as a delay this is over 31 years, as a
/// Unix time it is in 2001.
const MIN_UNIX_SECONDS: u64 = 1_000_000_000;

/// Unix times from here on are in milliseconds: in seconds this is the year 5138, in milliseconds
/// it is in 1973.
const MIN_UNIX_MILLISECONDS: u64 = 100_000_000_000;

/// Extract retry timing metadata from provider HTTP headers and an optional body.
#[must_use]
pub fn retry_hint_from_response_parts(
    headers: &BTreeMap<String, String>,
    body: Option<&str>,
) -> Option<ProviderRetryHint> {
    retry_hint_from_headers(headers).or_else(|| body.and_then(retry_hint_from_body))
}

/// Extract retry timing metadata from provider HTTP headers.
#[must_use]
pub fn retry_hint_from_headers(headers: &BTreeMap<String, String>) -> Option<ProviderRetryHint> {
    let headers = normalized_headers(headers);
    headers
        .get("retry-after-ms")
        .and_then(|value| parse_millis_value(value))
        .map_or_else(
            || {
                headers
                    .get("retry-after")
                    .and_then(|value| reset_hint(value, "retry-after"))
                    .or_else(|| x_ratelimit_reset_hint_from_values(&headers))
                    .or_else(|| anthropic_ratelimit_reset_hint(&headers))
                    .or_else(|| codex_window_hint_from_values(&headers))
            },
            |milliseconds| {
                let milliseconds = milliseconds.min(MAX_RETRY_DELAY_SECONDS * 1_000);
                Some(ProviderRetryHint {
                    retry_after_ms: Some(milliseconds),
                    retry_at_unix: Some(
                        unix_timestamp().saturating_add(milliseconds.div_ceil(1_000)),
                    ),
                    source: Some("retry-after-ms".to_string()),
                })
            },
        )
}

fn normalized_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_string()))
        .collect()
}

/// Extract retry timing metadata from a JSON response body.
#[must_use]
pub fn retry_hint_from_body(body: &str) -> Option<ProviderRetryHint> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    retry_hint_from_json_value(&value)
}

/// Extract retry timing metadata from a JSON response/event value.
#[must_use]
pub fn retry_hint_from_json_value(value: &serde_json::Value) -> Option<ProviderRetryHint> {
    retry_hint_from_json_headers(value).or_else(|| {
        let now = unix_timestamp();
        find_json_reset_value(value, now)
            .map(|retry_at_unix| retry_hint_at(retry_at_unix, now, "body"))
    })
}

fn retry_hint_from_json_headers(value: &serde_json::Value) -> Option<ProviderRetryHint> {
    let headers = value.get("headers")?.as_object()?;
    let mut normalized = BTreeMap::new();
    for (key, value) in headers {
        if let Some(value) = header_json_value(value) {
            normalized.insert(key.to_ascii_lowercase(), value);
        }
    }
    retry_hint_from_headers(&normalized)
}

fn header_json_value(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .map(ToString::to_string)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
        .or_else(|| value.as_i64().map(|number| number.to_string()))
        .or_else(|| value.as_bool().map(|boolean| boolean.to_string()))
}

fn parse_millis_value(value: &str) -> Option<u64> {
    value.parse::<u64>().ok()
}

fn x_ratelimit_reset_hint_from_values(
    headers: &BTreeMap<String, String>,
) -> Option<ProviderRetryHint> {
    headers.iter().find_map(|(name, value)| {
        name.strip_prefix("x-ratelimit-reset-")
            .filter(|suffix| !suffix.is_empty())
            .map_or_else(
                || (name == "x-ratelimit-reset").then_some(name.as_str()),
                |_| Some(name.as_str()),
            )
            .and_then(|source| reset_hint(value, source))
    })
}

fn anthropic_ratelimit_reset_hint(headers: &BTreeMap<String, String>) -> Option<ProviderRetryHint> {
    headers.iter().find_map(|(name, value)| {
        (name.starts_with("anthropic-ratelimit-") && name.ends_with("-reset"))
            .then(|| reset_hint(value, name))
            .flatten()
    })
}

/// When the last used-up window of a Codex subscription resets. How long a window is says nothing
/// about that.
fn codex_window_hint_from_values(headers: &BTreeMap<String, String>) -> Option<ProviderRetryHint> {
    ["primary", "secondary"]
        .into_iter()
        .filter(|window| {
            headers
                .get(&format!("x-codex-{window}-used-percent"))
                .and_then(|value| value.parse::<f64>().ok())
                .is_some_and(|used| used >= 100.0)
        })
        .filter_map(|window| {
            ["reset-at", "reset-after-seconds"]
                .into_iter()
                .find_map(|field| {
                    let name = format!("x-codex-{window}-{field}");
                    reset_hint(headers.get(&name)?, &name)
                })
        })
        .max_by_key(|hint| hint.retry_at_unix)
}

fn reset_hint(value: &str, source: &str) -> Option<ProviderRetryHint> {
    let now = unix_timestamp();
    parse_reset_value(value, now).map(|retry_at_unix| retry_hint_at(retry_at_unix, now, source))
}

/// Build the hint for a reset time, limited to [`MAX_RETRY_DELAY_SECONDS`] from `now`.
fn retry_hint_at(retry_at_unix: u64, now: u64, source: &str) -> ProviderRetryHint {
    let retry_at_unix = retry_at_unix.min(now.saturating_add(MAX_RETRY_DELAY_SECONDS));
    ProviderRetryHint {
        retry_after_ms: Some(retry_at_unix.saturating_sub(now) * 1_000),
        retry_at_unix: Some(retry_at_unix),
        source: Some(source.to_string()),
    }
}

fn find_json_reset_value(value: &serde_json::Value, now: u64) -> Option<u64> {
    match value {
        serde_json::Value::Object(map) => {
            for key in ["retry_after_ms", "retryAfterMs"] {
                if let Some(number) = map.get(key).and_then(serde_json::Value::as_u64) {
                    return Some(now.saturating_add(number.div_ceil(1_000)));
                }
            }
            for key in [
                "retry_after",
                "retryAfter",
                "reset_at",
                "resetAt",
                "resets_at",
                "resets_in_seconds",
            ] {
                if let Some(value) = map.get(key)
                    && let Some(reset) = parse_json_reset_value(value, now)
                {
                    return Some(reset);
                }
            }
            map.values()
                .find_map(|value| find_json_reset_value(value, now))
        }
        serde_json::Value::Array(values) => values
            .iter()
            .find_map(|value| find_json_reset_value(value, now)),
        _ => None,
    }
}

fn parse_json_reset_value(value: &serde_json::Value, now: u64) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => parse_reset_value(&number.to_string(), now),
        serde_json::Value::String(text) => parse_reset_value(text, now),
        _ => None,
    }
}

/// Unix time meant by a duration, a bare number or an HTTP date.
fn parse_reset_value(value: &str, now: u64) -> Option<u64> {
    parse_duration_seconds(value)
        .map(|seconds| now.saturating_add(seconds))
        .or_else(|| parse_seconds_value(value).map(|number| reset_time_from_number(number, now)))
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
        })
}

/// Unix time meant by a bare number, which is a delay in seconds or a Unix time in seconds or
/// milliseconds.
const fn reset_time_from_number(number: u64, now: u64) -> u64 {
    if number >= MIN_UNIX_MILLISECONDS {
        number.div_ceil(1_000)
    } else if number >= MIN_UNIX_SECONDS {
        number
    } else {
        now.saturating_add(number)
    }
}

fn parse_seconds_value(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let (whole, fraction) = value.split_once('.')?;
    let seconds = whole.parse::<u64>().ok()?;
    if fraction.chars().any(|character| character != '0') {
        Some(seconds.saturating_add(1))
    } else {
        Some(seconds)
    }
}

fn parse_duration_seconds(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    let mut total_millis = 0_u64;
    let mut number = String::new();
    let mut parsed_unit = false;
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_ascii_digit() || character == '.' {
            number.push(character);
            continue;
        }
        if character.is_whitespace() {
            continue;
        }
        let unit = if character == 'm' && chars.peek() == Some(&'s') {
            chars.next();
            "ms"
        } else if matches!(character, 'd' | 'h' | 'm' | 's') {
            match character {
                'd' => "d",
                'h' => "h",
                'm' => "m",
                's' => "s",
                _ => return None,
            }
        } else {
            return None;
        };
        let millis = duration_component_millis(&number, unit)?;
        total_millis = total_millis.saturating_add(millis);
        number.clear();
        parsed_unit = true;
    }
    if !number.is_empty() || !parsed_unit {
        return None;
    }
    Some(total_millis.div_ceil(1_000))
}

fn duration_component_millis(number: &str, unit: &str) -> Option<u64> {
    let (whole, fraction) = number
        .split_once('.')
        .map_or((number, ""), |(whole, fraction)| (whole, fraction));
    let whole = whole.parse::<u64>().ok()?;
    let multiplier = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    let whole_millis = whole.checked_mul(multiplier)?;
    if fraction.is_empty() {
        return Some(whole_millis);
    }
    let denominator = 10_u64.checked_pow(u32::try_from(fraction.len()).ok()?)?;
    let numerator = fraction.parse::<u64>().ok()?;
    Some(whole_millis.saturating_add(numerator.saturating_mul(multiplier) / denominator))
}

#[must_use]
fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}
/// Shared Tokio runtime for native model provider plugins.
///
/// Plugin services are awaited on the host's executor, which must not be blocked and does not
/// enter a plugin library's own Tokio, but providers need async networking for
/// streaming turns, model discovery, and token refresh. This runtime keeps one
/// current-thread Tokio runtime alive on a dedicated background thread so plugins
/// can spawn long-lived async work without creating a new runtime per operation.
pub struct ProviderRuntime {
    handle: tokio::runtime::Handle,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    thread: Option<thread::JoinHandle<()>>,
    blocking_workers: Arc<Mutex<Vec<thread::ThreadId>>>,
    stopped: Arc<(Mutex<Option<bool>>, Condvar)>,
    stopped_async: tokio::sync::watch::Receiver<Option<bool>>,
}

/// A deadline for futures polled where no Tokio timer runs.
///
/// Dropping it stops and joins its thread, so no code of an unloading plugin is left running.
struct ThreadDeadline {
    state: Arc<Mutex<DeadlineState>>,
    disarm: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct DeadlineState {
    elapsed: bool,
    waker: Option<std::task::Waker>,
}

impl ThreadDeadline {
    fn start(timeout: Duration) -> Result<Self, ProviderRuntimeError> {
        let state = Arc::new(Mutex::new(DeadlineState::default()));
        let (disarm, disarmed) = mpsc::channel();
        let expiring = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("bcode-provider-deadline".to_string())
            .spawn(move || {
                if disarmed.recv_timeout(timeout) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
                let waker = {
                    let mut state = expiring
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.elapsed = true;
                    state.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            })
            .map_err(ProviderRuntimeError::ThreadSpawn)?;
        Ok(Self {
            state,
            disarm: Some(disarm),
            thread: Some(thread),
        })
    }

    /// Whether the deadline passed; otherwise it wakes `context` when it does.
    fn poll_elapsed(&self, context: &std::task::Context<'_>) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.waker = Some(context.waker().clone());
        state.elapsed
    }
}

impl Drop for ThreadDeadline {
    fn drop(&mut self) {
        drop(self.disarm.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct RuntimeExit {
    stopped: Arc<(Mutex<Option<bool>>, Condvar)>,
    stopped_async: tokio::sync::watch::Sender<Option<bool>>,
    released: bool,
}

impl Drop for RuntimeExit {
    fn drop(&mut self) {
        *self
            .stopped
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(self.released);
        self.stopped.1.notify_all();
        self.stopped_async.send_replace(Some(self.released));
    }
}

impl std::fmt::Debug for ProviderRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderRuntime")
            .finish_non_exhaustive()
    }
}

impl ProviderRuntime {
    /// Start a reusable provider runtime on a dedicated thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the background thread or Tokio runtime cannot be
    /// created, or when the runtime thread exits before startup completes.
    pub fn new() -> Result<Self, ProviderRuntimeError> {
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let (shutdown_sender, shutdown_receiver) = oneshot::channel();
        let stopped = Arc::new((Mutex::new(None), Condvar::new()));
        let worker_stopped = Arc::clone(&stopped);
        let (stopped_sender, stopped_async) = tokio::sync::watch::channel(None);
        let blocking_workers = Arc::new(Mutex::new(Vec::new()));
        let started_workers = Arc::clone(&blocking_workers);
        let stopped_workers = Arc::clone(&blocking_workers);
        let thread = thread::Builder::new()
            .name("bcode-provider-runtime".to_string())
            .spawn(move || {
                let mut exit = RuntimeExit {
                    stopped: worker_stopped,
                    stopped_async: stopped_sender,
                    released: false,
                };
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .on_thread_start(move || {
                        started_workers
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(thread::current().id());
                    })
                    .on_thread_stop(move || {
                        stopped_workers
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(|id| *id != thread::current().id());
                    })
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_sender.send(Err(error));
                        return;
                    }
                };
                let handle = runtime.handle().clone();
                if ready_sender.send(Ok(handle)).is_err() {
                    return;
                }
                runtime.block_on(async {
                    let _ = shutdown_receiver.await;
                });
                // Acknowledge only after task destructors and blocking work have finished.
                drop(runtime);
                exit.released = true;
            })
            .map_err(ProviderRuntimeError::ThreadSpawn)?;
        let startup = ready_receiver
            .recv()
            .map_err(|_| ProviderRuntimeError::StartupDropped)
            .and_then(|result| result.map_err(ProviderRuntimeError::RuntimeBuild));
        let (handle, thread) = finish_runtime_startup(startup, thread)?;
        Ok(Self {
            handle,
            shutdown: Mutex::new(Some(shutdown_sender)),
            thread: Some(thread),
            blocking_workers,
            stopped,
            stopped_async,
        })
    }

    /// Close work admission and request runtime shutdown without waiting for teardown.
    ///
    /// Idempotent and callable from runtime work. This does not acknowledge resource release;
    /// synchronous lifecycle owners must subsequently call [`Self::shutdown`].
    pub fn request_shutdown(&self) {
        let signal = self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(signal) = signal {
            let _ = signal.send(());
        }
    }

    /// Request shutdown and asynchronously await resource-release acknowledgment.
    ///
    /// Must run on a different runtime. Timeout or cancellation retains ownership;
    /// neither permits unloading plugin code. No blocking waiter is spawned.
    /// Admission closes on call, even when the returned future is never polled.
    /// The timeout starts when the future is polled. It uses the polling runtime's Tokio clock;
    /// a plugin loaded as a library has its own Tokio, which its host's executor never enters,
    /// so there a thread of this crate keeps the time.
    ///
    /// # Errors
    ///
    /// * Returns [`ProviderRuntimeError::RuntimeThreadWait`] on a provider worker.
    /// * Returns [`ProviderRuntimeError::ShutdownTimeout`] if teardown exceeds `timeout`.
    /// * Returns [`ProviderRuntimeError::ShutdownFailed`] if teardown is not acknowledged.
    /// * Returns [`ProviderRuntimeError::ThreadSpawn`] if the thread that keeps the time outside
    ///   Tokio cannot be created.
    ///
    /// # Panics
    ///
    /// Panics if teardown is still pending when polled on a Tokio runtime without a time driver.
    pub fn shutdown_async(
        &self,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<(), ProviderRuntimeError>> + Send + '_ {
        let caller = self.check_blocking_caller();
        let wait = self.shutdown_wait();
        let timed = async move {
            caller?;
            self.check_blocking_caller()?;
            let status = *self.stopped_async.borrow();
            match status {
                Some(true) => return Ok(()),
                Some(false) => return Err(ProviderRuntimeError::ShutdownFailed),
                None => {}
            }
            if tokio::runtime::Handle::try_current().is_ok() {
                return tokio::time::timeout(timeout, wait)
                    .await
                    .unwrap_or(Err(ProviderRuntimeError::ShutdownTimeout));
            }
            let mut wait = Box::pin(wait);
            let deadline = ThreadDeadline::start(timeout)?;
            std::future::poll_fn(|context| match wait.as_mut().poll(context) {
                std::task::Poll::Pending if deadline.poll_elapsed(context) => {
                    std::task::Poll::Ready(Err(ProviderRuntimeError::ShutdownTimeout))
                }
                polled => polled,
            })
            .await
        };
        let mut timed = Box::pin(timed);
        std::future::poll_fn(move |context| {
            if let Err(error) = self.check_blocking_caller() {
                return std::task::Poll::Ready(Err(error));
            }
            timed.as_mut().poll(context)
        })
    }

    /// Request shutdown and await resource release without choosing a deadline.
    ///
    /// Embedding hosts may wrap this future in their own deadline mechanism. This
    /// wait neither spawns work nor requires a Tokio timer. Provider execution still
    /// uses its native runtime. Abandoning the wait does not undo shutdown or release
    /// ownership; retain this runtime until teardown is acknowledged. Admission
    /// closes when this method is called, even if its returned future is never polled.
    ///
    /// # Errors
    ///
    /// * Returns [`ProviderRuntimeError::RuntimeThreadWait`] on a provider worker.
    /// * Returns [`ProviderRuntimeError::ShutdownFailed`] if teardown is not acknowledged.
    pub fn shutdown_wait(
        &self,
    ) -> impl std::future::Future<Output = Result<(), ProviderRuntimeError>> + Send + '_ {
        let caller = self.check_blocking_caller();
        if caller.is_ok() {
            self.request_shutdown();
        }
        let mut stopped = self.stopped_async.clone();
        let wait = async move {
            caller?;
            loop {
                let status = *stopped.borrow_and_update();
                match status {
                    Some(true) => return Ok(()),
                    Some(false) => return Err(ProviderRuntimeError::ShutdownFailed),
                    None => {}
                }
                stopped
                    .changed()
                    .await
                    .map_err(|_| ProviderRuntimeError::ShutdownFailed)?;
            }
        };
        let mut wait = Box::pin(wait);
        std::future::poll_fn(move |context| {
            if let Err(error) = self.check_blocking_caller() {
                return std::task::Poll::Ready(Err(error));
            }
            wait.as_mut().poll(context)
        })
    }

    /// Request shutdown and wait at most `timeout` for runtime resources to be released.
    ///
    /// Call from synchronous lifecycle code, not from work running on this runtime. Once
    /// requested, shutdown is permanent. A timeout retains ownership and a later call may
    /// wait again. Success acknowledges task destruction and completion of blocking work.
    /// Drop still joins the worker if shutdown has not completed, so plugin code cannot
    /// outlive its library; a timeout is not permission to unload the plugin.
    ///
    /// # Errors
    ///
    /// * Returns [`ProviderRuntimeError::RuntimeThreadWait`] on the runtime worker or one of
    ///   its blocking workers, without requesting shutdown.
    /// * Returns [`ProviderRuntimeError::ShutdownTimeout`] while work remains unaccounted for.
    /// * Returns [`ProviderRuntimeError::ShutdownFailed`] if the worker exits without acknowledging
    ///   resource release.
    pub fn shutdown(&self, timeout: Duration) -> Result<(), ProviderRuntimeError> {
        self.check_blocking_caller()?;
        let started = Instant::now();
        self.request_shutdown();
        let (state, _) = self
            .stopped
            .1
            .wait_timeout_while(
                self.stopped
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                timeout.saturating_sub(started.elapsed()),
                |state| state.is_none(),
            )
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outcome = *state;
        drop(state);
        match outcome {
            Some(true) => Ok(()),
            Some(false) => Err(ProviderRuntimeError::ShutdownFailed),
            None => Err(ProviderRuntimeError::ShutdownTimeout),
        }
    }

    /// Admit provider work, or reject it before polling when shutdown has begun.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderRuntimeError::ShuttingDown`] when shutdown has been requested.
    pub fn try_spawn<F>(&self, future: F) -> Result<ProviderTask<F::Output>, ProviderRuntimeError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let admission = self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if admission.is_none() {
            return Err(ProviderRuntimeError::ShuttingDown);
        }
        let diagnostics = ProviderDiagnostics::current();
        let task = self.handle.spawn(diagnostics.scope(future));
        drop(admission);
        Ok(ProviderTask {
            task: Some(task),
            cleanup_failed: false,
            admission_rejected: false,
        })
    }

    /// Spawn async provider work onto the shared runtime.
    ///
    /// The returned handle may be dropped when the caller does not need the task
    /// result, such as provider turn streaming where completion is reported via
    /// queued provider events. After shutdown is requested, the supplied future is dropped
    /// without polling. Awaiting or cleaning up the returned handle reports
    /// [`ProviderRuntimeError::ShuttingDown`].
    pub fn spawn<F>(&self, future: F) -> ProviderTask<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.try_spawn(future).unwrap_or(ProviderTask {
            task: None,
            cleanup_failed: false,
            admission_rejected: true,
        })
    }

    fn check_blocking_caller(&self) -> Result<(), ProviderRuntimeError> {
        if self
            .thread
            .as_ref()
            .is_some_and(|worker| worker.thread().id() == thread::current().id())
            || self
                .blocking_workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&thread::current().id())
        {
            return Err(ProviderRuntimeError::RuntimeThreadWait);
        }
        Ok(())
    }

    /// Run provider work and asynchronously await its result.
    ///
    /// Abandoning this wait requests cancellation of the submitted task. It does
    /// not prove task destruction; runtime shutdown acknowledgment remains the
    /// resource-release boundary. Work may execute on the provider runtime before
    /// cancellation is observed, so callers must not blindly retry side effects.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderRuntimeError::ShuttingDown`] when admission is closed, or
    /// [`ProviderRuntimeError::TaskDropped`] when the task is cancelled or panics.
    pub async fn execute<F>(&self, future: F) -> Result<F::Output, ProviderRuntimeError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let mut task = ProviderRequestTask(self.try_spawn(future)?);
        (&mut task.0)
            .await
            .map_err(|_| ProviderRuntimeError::TaskDropped)
    }

    /// Run an async operation to completion from synchronous plugin code.
    ///
    /// This schedules the future on the background runtime and waits for its
    /// result without constructing a throwaway runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if called on the runtime worker or one of its blocking workers,
    /// if shutdown has been requested, if the operation panics, or if the background runtime stops
    /// before the operation returns its result.
    pub fn block_on<F>(&self, future: F) -> Result<F::Output, ProviderRuntimeError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.check_blocking_caller()?;
        let admission = self
            .shutdown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if admission.is_none() {
            return Err(ProviderRuntimeError::ShuttingDown);
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let diagnostics = ProviderDiagnostics::current();
        self.handle.spawn(diagnostics.scope(async move {
            let output = future.await;
            let _ = sender.send(output);
        }));
        drop(admission);
        receiver
            .recv()
            .map_err(|_| ProviderRuntimeError::TaskDropped)
    }
}

/// A provider-owned task result and cancellation handle.
///
/// Dropping this handle detaches the result, not the work: streaming providers may
/// deliver completion through turn events instead. The runtime retains execution
/// ownership until shutdown is acknowledged. Use [`Self::abort`] to request task
/// cancellation, then await the handle to observe completion. Aborting cannot undo
/// committed external effects or stop blocking work already in progress.
#[derive(Debug)]
pub struct ProviderTask<T> {
    task: Option<tokio::task::JoinHandle<T>>,
    cleanup_failed: bool,
    admission_rejected: bool,
}

impl<T> ProviderTask<T> {
    /// Request cancellation without waiting for task destruction.
    pub fn abort(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }

    /// Request cancellation and await destruction of this task's future.
    ///
    /// Cancellation is requested on call, even if the wait is never polled.
    /// Abandoning the wait retains the handle for another attempt. Successful
    /// completion discards any returned value and is repeatable. This does not
    /// acknowledge detached child tasks or blocking work; use runtime shutdown
    /// for that stronger guarantee. A caller may apply its own timeout.
    ///
    /// # Errors
    /// Returns [`ProviderRuntimeError::ShuttingDown`] if admission was rejected.
    /// Returns [`ProviderRuntimeError::TaskDropped`] if the task panicked. This
    /// failure remains observable on subsequent cleanup calls, including after
    /// the task result was consumed through [`Future`].
    pub fn cancel_and_wait(
        &mut self,
    ) -> impl Future<Output = Result<(), ProviderRuntimeError>> + '_ {
        self.abort();
        async move {
            let Some(task) = self.task.as_mut() else {
                return if self.admission_rejected {
                    Err(ProviderRuntimeError::ShuttingDown)
                } else if self.cleanup_failed {
                    Err(ProviderRuntimeError::TaskDropped)
                } else {
                    Ok(())
                };
            };
            let result = task.await;
            self.cleanup_failed = result.as_ref().is_err_and(|error| !error.is_cancelled());
            self.task = None;
            match result {
                Ok(_) => Ok(()),
                Err(error) if error.is_cancelled() => Ok(()),
                Err(_) => Err(ProviderRuntimeError::TaskDropped),
            }
        }
    }

    /// Whether task execution has finished, including cancellation or panic.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    }
}

impl<T> Future for ProviderTask<T> {
    type Output = Result<T, ProviderRuntimeError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let Some(task) = self.task.as_mut() else {
            return std::task::Poll::Ready(Err(if self.admission_rejected {
                ProviderRuntimeError::ShuttingDown
            } else {
                ProviderRuntimeError::TaskDropped
            }));
        };
        let result = std::pin::Pin::new(task).poll(context);
        if let std::task::Poll::Ready(result) = &result {
            self.cleanup_failed = result.as_ref().is_err_and(|error| !error.is_cancelled());
            self.task = None;
        }
        result.map(|result| result.map_err(|_| ProviderRuntimeError::TaskDropped))
    }
}

// Request/reply work must not detach when the caller abandons its wait.
struct ProviderRequestTask<T>(ProviderTask<T>);

impl<T> Drop for ProviderRequestTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Failed acquisition still owns the worker until all its thread-local teardown completes.
fn finish_runtime_startup<T>(
    startup: Result<T, ProviderRuntimeError>,
    worker: thread::JoinHandle<()>,
) -> Result<(T, thread::JoinHandle<()>), ProviderRuntimeError> {
    match startup {
        Ok(value) => Ok((value, worker)),
        Err(error) => {
            let _ = worker.join();
            Err(error)
        }
    }
}

impl Drop for ProviderRuntime {
    fn drop(&mut self) {
        if let Some(shutdown) = self
            .shutdown
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Errors returned by [`ProviderRuntime`].
#[derive(Debug)]
pub enum ProviderRuntimeError {
    /// Tokio runtime construction failed on the background thread.
    RuntimeBuild(std::io::Error),
    /// Creation of the runtime thread, or of the thread that times a shutdown, failed.
    ThreadSpawn(std::io::Error),
    /// Runtime thread exited before reporting startup success or failure.
    StartupDropped,
    /// A scheduled operation ended without returning a result: it panicked, was cancelled, or
    /// the runtime stopped first.
    TaskDropped,
    /// A blocking or shutdown wait was requested from the runtime's worker or one of its
    /// blocking workers.
    RuntimeThreadWait,
    /// Work was rejected because shutdown has already been requested.
    ShuttingDown,
    /// The shutdown deadline elapsed without confirmation of resource release.
    ShutdownTimeout,
    /// The worker exited without confirming resource release.
    ShutdownFailed,
}

impl std::fmt::Display for ProviderRuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RuntimeBuild(error) => write!(formatter, "runtime build failed: {error}"),
            Self::ThreadSpawn(error) => write!(formatter, "runtime thread spawn failed: {error}"),
            Self::StartupDropped => write!(formatter, "runtime thread exited during startup"),
            Self::TaskDropped => write!(formatter, "runtime task ended without returning a result"),
            Self::RuntimeThreadWait => write!(
                formatter,
                "cannot synchronously wait on the provider runtime worker"
            ),
            Self::ShuttingDown => write!(formatter, "runtime shutdown has been requested"),
            Self::ShutdownTimeout => write!(formatter, "runtime shutdown deadline elapsed"),
            Self::ShutdownFailed => write!(formatter, "runtime exited without confirming shutdown"),
        }
    }
}

impl std::error::Error for ProviderRuntimeError {}

/// Request for a single provider model turn.
#[derive(Debug, Clone)]
pub struct SingleTurnRequest {
    /// Plugin to route the turn to; `None` lets the invoker select its default.
    pub provider_plugin_id: Option<String>,
    pub model_id: String,
    pub provider_context: bcode_model::ProviderRequestContext,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub parameters: bcode_model::ModelParameters,
    pub metadata: BTreeMap<String, String>,
    /// How long the provider call may run before it is cancelled.
    pub timeout: Duration,
}

/// Result of a single provider model turn.
#[derive(Debug, Clone)]
pub struct SingleTurnResult {
    pub status: SingleTurnStatus,
    /// The streamed text deltas, concatenated; possibly partial when the turn did not finish.
    pub text: String,
    /// Local elapsed time of the whole turn.
    pub latency_ms: u128,
    /// The last error event the provider streamed.
    pub error: Option<bcode_model::ProviderError>,
}

/// Status of a single provider model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleTurnStatus {
    /// None of the other statuses applied. This does not imply a normal end of turn: the model
    /// may, for example, have exhausted its output tokens.
    Finished,
    /// The provider reported cancellation.
    Cancelled,
    /// The timeout elapsed; takes precedence over the other statuses.
    Timeout,
    /// The provider streamed an error event.
    ProviderError,
}

/// Blocking provider invoker used by the reusable single-turn executor and conformance suites.
pub trait BlockingModelProviderInvoker {
    /// Serve one complete turn through the provider's push-streamed
    /// [`bcode_model::contract::OP_RUN_TURN`] call.
    ///
    /// Implementations deliver each [`bcode_model::ProviderTurnEvent`] to `on_event` in the order
    /// the provider emitted it, and return the provider's terminal
    /// [`bcode_model::RunTurnResponse`] once the call ends. Cancelling `cancellation` cancels the
    /// streaming call, which ends the turn promptly. Host adapters may prepare request
    /// authentication before the call starts.
    ///
    /// # Errors
    ///
    /// Returns an error when provider routing, request encoding, service invocation, service
    /// response status, or response decoding fails.
    fn run_turn(
        &mut self,
        provider_plugin_id: Option<&str>,
        request: &bcode_model::ModelTurnRequest,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
        on_event: &mut (dyn FnMut(bcode_model::ProviderTurnEvent) + Send),
    ) -> Result<bcode_model::RunTurnResponse, String>;

    /// Invoke one request/response model-provider operation with its checked request frame.
    ///
    /// Callers use [`invoke_endpoint`], which frames the typed request and decodes and validates
    /// the typed response.
    ///
    /// # Errors
    ///
    /// Returns an error when provider routing or service invocation fails. A provider's own
    /// error is the returned response's error.
    fn invoke(
        &mut self,
        provider_plugin_id: Option<&str>,
        request: bcode_plugin_sdk::ServiceRequest,
    ) -> Result<bcode_plugin_sdk::ServiceResponse, String>;
}

/// Call one request/response operation of the model-provider contract through `invoker`.
///
/// The request crosses as `E`'s checked frame; the response is decoded and validated against
/// the contract's invariants.
///
/// # Errors
///
/// Returns an error when invocation fails, the provider answers with an error, or the response
/// is not `E`'s response frame or breaks a contract invariant.
pub fn invoke_endpoint<E, I>(
    invoker: &mut I,
    provider_plugin_id: Option<&str>,
    request: &E::Request,
) -> Result<E::Response, String>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    E::Response: bcode_model::ValidateContract,
    I: BlockingModelProviderInvoker + ?Sized,
{
    let request =
        bcode_plugin_sdk::endpoint_request::<E>(request).map_err(|error| error.to_string())?;
    let response = invoker.invoke(provider_plugin_id, request)?;
    let response = bcode_plugin_sdk::decode_endpoint_response::<E>(&response)
        .map_err(|error| format!("{}: {}", error.code, error.message))?;
    bcode_model::ValidateContract::validate_contract(&response)
        .map_err(|violation| violation.to_string())?;
    Ok(response)
}

/// Run `run` while a watchdog cancels `cancellation` once `timeout` elapses.
///
/// Returns `run`'s result and whether the watchdog fired. The watchdog stops as soon as `run`
/// returns.
fn with_deadline<T>(
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    timeout: Duration,
    run: impl FnOnce() -> T,
) -> (T, bool) {
    let fired = AtomicBool::new(false);
    let (done, wait) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let watchdog_cancellation = cancellation.clone();
        let fired = &fired;
        scope.spawn(move || {
            if matches!(
                wait.recv_timeout(timeout),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                fired.store(true, Ordering::Release);
                watchdog_cancellation.cancel();
            }
        });
        let result = run();
        drop(done);
        (result, fired.load(Ordering::Acquire))
    })
}

/// Result of [`run_turn_with_timeout`].
#[derive(Debug)]
pub struct BoundedTurn {
    /// The provider call's terminal response, or the invocation error.
    pub response: Result<bcode_model::RunTurnResponse, String>,
    /// Whether `timeout` elapsed and cancelled the call before it returned.
    pub timed_out: bool,
}

/// Serve one turn through [`BlockingModelProviderInvoker::run_turn`], bounded by `timeout`.
///
/// `on_event` sees each streamed event in order; a cancelled call emits no more, and its response
/// reports the turn's final billing. Returning [`std::ops::ControlFlow::Break`] cancels the streaming call.
/// When `timeout` elapses first, the call is cancelled the same way and the result reports it.
///
/// # Panics
///
/// Panics if the thread that enforces `timeout` cannot be spawned.
pub fn run_turn_with_timeout<I>(
    invoker: &mut I,
    provider_plugin_id: Option<&str>,
    request: &bcode_model::ModelTurnRequest,
    timeout: Duration,
    on_event: &mut (dyn FnMut(bcode_model::ProviderTurnEvent) -> std::ops::ControlFlow<()> + Send),
) -> BoundedTurn
where
    I: BlockingModelProviderInvoker + ?Sized,
{
    let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
    let (response, timed_out) = with_deadline(&cancellation, timeout, || {
        let stop = cancellation.clone();
        invoker.run_turn(provider_plugin_id, request, &cancellation, &mut |event| {
            if on_event(event).is_break() {
                stop.cancel();
            }
        })
    });
    BoundedTurn {
        response,
        timed_out,
    }
}

/// Run a small single-turn provider request through the normal provider operation pipeline.
///
/// # Errors
///
/// Returns the invoker's error when its `run_turn` call fails, even if events were already
/// streamed or the timeout elapsed. Streamed provider errors are reported in the result.
pub fn run_single_turn_blocking<I>(
    invoker: &mut I,
    request: SingleTurnRequest,
) -> Result<SingleTurnResult, String>
where
    I: BlockingModelProviderInvoker,
{
    let start = Instant::now();
    let session_id = bcode_session_models::SessionId::new();
    let turn_request = bcode_model::ModelTurnRequest {
        context_lineage: None,
        session_id: session_id.into(),
        turn_id: format!("single-turn-{session_id}"),
        model_id: request.model_id,
        provider_context: request.provider_context,
        system_prompt: request.system_prompt,
        messages: vec![bcode_model::ModelMessage {
            role: bcode_model::MessageRole::User,
            content: vec![bcode_model::ContentBlock::Text {
                text: request.prompt,
            }],
        }],
        tools: Vec::new(),
        tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
        tool_schema_mode: None,
        structured_output: None,
        context_management: bcode_model::ContextManagementRequest::default(),
        parameters: request.parameters,
        prompt_cache: bcode_model::PromptCacheHints::default(),
        conversation_reuse: bcode_model::ConversationReuseHints::default(),
        metadata: request.metadata,
    };
    let mut text = String::new();
    let mut last_error = None;
    let mut cancelled = false;
    let BoundedTurn {
        response,
        timed_out,
    } = run_turn_with_timeout(
        invoker,
        request.provider_plugin_id.as_deref(),
        &turn_request,
        request.timeout,
        &mut |event| {
            if let Some((_, bcode_model::ProviderOutputEvent::TextDelta { text: delta })) =
                event.positioned_output()
            {
                text.push_str(delta);
                return std::ops::ControlFlow::Continue(());
            }
            match event {
                bcode_model::ProviderTurnEvent::TextDelta { text: delta } => {
                    text.push_str(&delta);
                }
                bcode_model::ProviderTurnEvent::Error { error } => last_error = Some(error),
                bcode_model::ProviderTurnEvent::Cancelled => cancelled = true,
                _ => {}
            }
            std::ops::ControlFlow::Continue(())
        },
    );
    let response = response?;
    let status = if timed_out {
        SingleTurnStatus::Timeout
    } else if cancelled || response.stop_reason == Some(bcode_model::StopReason::Cancelled) {
        SingleTurnStatus::Cancelled
    } else if last_error.is_some() {
        SingleTurnStatus::ProviderError
    } else {
        SingleTurnStatus::Finished
    };
    Ok(SingleTurnResult {
        status,
        text,
        latency_ms: start.elapsed().as_millis(),
        error: last_error,
    })
}

#[cfg(test)]
mod output_position_tests {
    use super::*;
    use bcode_model::{ProviderOutputEvent, ToolCall};

    #[test]
    fn exhausted_turn_identity_preserves_existing_turns() {
        let mut store = TurnStore::default();
        let (id, turn) = store.insert_started("provider");
        store.next_turn = u64::MAX;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.insert_started("provider");
        }));
        assert!(result.is_err());
        assert_eq!(store.next_turn, u64::MAX);
        assert_eq!(store.turns.len(), 1);
        assert!(store.turns.contains_key(&id));
        assert!(!turn.is_cancelled());
        store.finish(&id);
        assert!(turn.is_cancelled());
    }

    #[tokio::test]
    async fn provider_task_reports_results_and_normalizes_failures() {
        let runtime = ProviderRuntime::new().expect("runtime");
        let task = runtime.try_spawn(async { 42 }).expect("admitted");
        assert_eq!(task.await.expect("result"), 42);
        let task = runtime.spawn(std::future::pending::<()>());
        task.abort();
        assert!(matches!(task.await, Err(ProviderRuntimeError::TaskDropped)));
        let task = runtime.spawn(async { panic!("private provider panic") });
        assert!(matches!(task.await, Err(ProviderRuntimeError::TaskDropped)));
        runtime.shutdown_wait().await.expect("shutdown");
        assert!(matches!(
            runtime.try_spawn(async {}),
            Err(ProviderRuntimeError::ShuttingDown)
        ));
        assert!(matches!(
            runtime.spawn(async {}).await,
            Err(ProviderRuntimeError::ShuttingDown)
        ));
    }

    #[test]
    fn rejected_spawn_releases_input_and_completes_without_an_executor() {
        let runtime = ProviderRuntime::new().expect("runtime");
        runtime.request_shutdown();
        for stopped in [false, true] {
            if stopped {
                runtime.shutdown(Duration::from_secs(5)).expect("shutdown");
            }
            let (sender, mut receiver) = tokio::sync::oneshot::channel::<()>();
            let mut task = runtime.spawn(async move {
                sender.send(()).expect("must never be polled");
            });
            // Rejected futures release captured resources synchronously, even
            // before the provider worker has acknowledged shutdown.
            assert!(matches!(
                receiver.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ));
            assert!(task.is_finished());
            task.abort();
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(matches!(
                std::pin::Pin::new(&mut task).poll(&mut context),
                std::task::Poll::Ready(Err(ProviderRuntimeError::ShuttingDown))
            ));
        }
    }

    #[tokio::test]
    async fn dropping_provider_task_preserves_streaming_work() {
        let runtime = ProviderRuntime::new().expect("runtime");
        let (release, wait) = tokio::sync::oneshot::channel();
        let (completed, completion) = tokio::sync::oneshot::channel();
        let task = runtime.spawn(async move {
            wait.await.expect("release");
            completed.send(()).expect("completion observer");
        });
        assert!(!task.is_finished());
        drop(task);
        release.send(()).expect("streaming work retained");
        tokio::time::timeout(Duration::from_secs(5), completion)
            .await
            .expect("completion deadline")
            .expect("streaming completion");
        runtime.shutdown_wait().await.expect("shutdown");
    }

    #[test]
    fn failed_startup_joins_worker_before_returning_error() {
        let released = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&released);
        let worker = thread::spawn(move || {
            observed.store(true, Ordering::Release);
        });
        let result =
            finish_runtime_startup::<()>(Err(ProviderRuntimeError::StartupDropped), worker);
        assert!(matches!(result, Err(ProviderRuntimeError::StartupDropped)));
        assert!(released.load(Ordering::Acquire));
    }

    #[test]
    fn startup_preserves_build_error_after_worker_panic() {
        let worker = thread::spawn(|| panic!("startup teardown failed"));
        let result = finish_runtime_startup::<()>(
            Err(ProviderRuntimeError::RuntimeBuild(std::io::Error::other(
                "build failed",
            ))),
            worker,
        );
        assert!(matches!(result, Err(ProviderRuntimeError::RuntimeBuild(_))));
    }

    #[test]
    fn structured_candidate_extraction_accepts_one_safe_envelope_and_rejects_ambiguity() {
        assert_eq!(
            extract_structured_json_candidate(" {\"ok\":true} ", |_| true).expect("exact"),
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            extract_structured_json_candidate("```json\n{\"ok\":true}\n```", |_| true)
                .expect("JSON fence"),
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            extract_structured_json_candidate("Result:\n{\"ok\":true}", |_| true)
                .expect("single embedded value"),
            serde_json::json!({"ok": true})
        );
        assert!(
            extract_structured_json_candidate(
                "```json\n{\"one\":1}\n```\n```json\n{\"two\":2}\n```",
                |_| true,
            )
            .is_err()
        );
        assert!(extract_structured_json_candidate("```rust\n{}\n```", |_| true).is_err());
        assert!(
            extract_structured_json_candidate("prefix {\"one\":1} {\"two\":2}", |_| true).is_err()
        );
    }

    #[test]
    fn structured_candidate_extraction_accepts_exact_primitives_but_never_scans_for_them() {
        // An exact primitive is unambiguous and satisfies scalar contracts such as `u32`.
        assert_eq!(
            extract_structured_json_candidate("1", serde_json::Value::is_u64)
                .expect("exact number"),
            serde_json::json!(1)
        );
        assert_eq!(
            extract_structured_json_candidate(" true \n", serde_json::Value::is_boolean)
                .expect("exact boolean"),
            serde_json::json!(true)
        );
        // An exact primitive that fails the caller's contract is not silently accepted.
        assert!(extract_structured_json_candidate("1", serde_json::Value::is_string).is_err());
        // Primitives embedded in prose remain unsupported: only objects and arrays are cataloged.
        assert!(
            extract_structured_json_candidate("The answer is 1.", serde_json::Value::is_u64)
                .is_err()
        );
        assert!(
            extract_structured_json_candidate("```json\n1\n```", serde_json::Value::is_u64)
                .is_err()
        );
    }

    #[test]
    fn allocator_keeps_semantic_units_stable_and_monotonic() {
        let mut allocator = ProviderOutputPositionAllocator::default();
        let events = [
            ProviderTurnEvent::TextDelta {
                text: "first ".to_owned(),
            },
            ProviderTurnEvent::TextDelta {
                text: "segment".to_owned(),
            },
            ProviderTurnEvent::ToolCallStarted {
                call_id: "call-1".to_owned(),
                name: "filesystem.read".to_owned(),
            },
            ProviderTurnEvent::ToolCallDelta {
                call_id: "call-1".to_owned(),
                delta: "{}".to_owned(),
            },
            ProviderTurnEvent::ToolCallFinished {
                call: ToolCall {
                    id: "call-1".to_owned(),
                    name: "filesystem.read".to_owned(),
                    arguments: serde_json::Value::Null,
                },
            },
            ProviderTurnEvent::TextDelta {
                text: "after tool".to_owned(),
            },
        ]
        .map(|event| allocator.position(event));

        let positions = events
            .iter()
            .filter_map(ProviderTurnEvent::positioned_output)
            .map(|(position, _)| position.get())
            .collect::<Vec<_>>();
        assert_eq!(positions, vec![0, 0, 1, 1, 1, 2]);
        assert!(matches!(
            &events[2],
            ProviderTurnEvent::Output {
                event: ProviderOutputEvent::ToolCallStarted { call_id, .. },
                ..
            } if call_id == "call-1"
        ));
    }

    #[test]
    fn synthetic_structured_output_intercepts_completed_call() {
        let request = StructuredOutputRequest {
            name: "answer".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        };
        let helper = SyntheticStructuredOutput::new(&request, false)
            .expect("tool-free synthetic output should be supported");
        let tool = helper.tool();
        assert_eq!(tool.input_schema, request.schema);
        let text = helper
            .completed_text(&ToolCall {
                id: "synthetic-call".to_string(),
                name: tool.name,
                arguments: serde_json::json!({"ok": true}),
            })
            .expect("synthetic call should become text");
        assert_eq!(text, r#"{"ok":true}"#);
    }

    #[test]
    fn synthetic_structured_output_rejects_real_tools() {
        let request = StructuredOutputRequest {
            name: "answer".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        };
        let error = SyntheticStructuredOutput::new(&request, true)
            .expect_err("real tools must not compete with the synthetic constraint");
        assert_eq!(
            error.code,
            "structured_output_emulation_requires_tool_free_round"
        );
        assert_eq!(error.category, ProviderErrorCategory::UnsupportedFeature);
    }

    #[test]
    fn allocator_preserves_explicit_positions_and_advances_after_them() {
        let mut allocator = ProviderOutputPositionAllocator::default();
        let explicit = allocator.position(ProviderTurnEvent::output(
            TurnOutputPosition::new(7),
            ProviderOutputEvent::TextDelta {
                text: "explicit".to_owned(),
            },
        ));
        let next = allocator.position(ProviderTurnEvent::ToolCallStarted {
            call_id: "call-1".to_owned(),
            name: "tool".to_owned(),
        });
        assert_eq!(
            explicit
                .positioned_output()
                .map(|(position, _)| position.get()),
            Some(7)
        );
        assert_eq!(
            next.positioned_output().map(|(position, _)| position.get()),
            Some(8)
        );
    }
}

#[cfg(test)]
mod recovery_policy_tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    #[test]
    fn normalized_recovery_is_bounded_and_respects_retry_hints_and_terminal_categories() {
        let mut error = bcode_model::ProviderError {
            code: "offline".into(),
            category: bcode_model::ProviderErrorCategory::RateLimit,
            message: "test".into(),
            retryable: true,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            retry: None,
            sources: Vec::new(),
        };
        let delay = |error: &bcode_model::ProviderError, attempt| {
            normalized_retry_delay(
                error,
                attempt,
                3,
                Duration::from_secs(1),
                Duration::from_secs(30),
                SystemTime::UNIX_EPOCH,
            )
        };
        assert_eq!(delay(&error, 1), Some(Duration::from_secs(1)));
        assert_eq!(delay(&error, 3), Some(Duration::from_secs(4)));
        assert_eq!(delay(&error, 4), None);
        error.retry = Some(Box::new(bcode_model::ProviderRetryHint {
            retry_after_ms: Some(60_000),
            retry_at_unix: None,
            ..Default::default()
        }));
        assert_eq!(delay(&error, 1), None);
        error.retry = None;
        error.retryable = false;
        assert_eq!(delay(&error, 1), None);
        error.retryable = true;
        error.category = bcode_model::ProviderErrorCategory::Auth;
        assert_eq!(delay(&error, 1), None);
    }

    #[test]
    fn sanitize_provider_diagnostic_redacts_bare_prefixed_keys_and_jwts_before_truncation() {
        for (raw, canary) in [
            ("Rejected sk-canary-123456.", "sk-canary-123456"),
            ("Rejected credential-sk-canary-123456.", "sk-canary-123456"),
            ("Rejected key_sk-canary-123456", "sk-canary-123456"),
            ("Rejected pk-canary-123456", "pk-canary-123456"),
            ("Rejected rk-canary-123456", "rk-canary-123456"),
            ("Rejected sk-proj-abc123456789", "sk-proj-abc123456789"),
            ("Rejected sk-ant-api03-canary_99", "sk-ant-api03-canary_99"),
            ("Rejected sk-or-v1-canary99", "sk-or-v1-canary99"),
            ("Rejected sk_live_canary1234", "sk_live_canary1234"),
            ("Rejected xai-canary-987654", "xai-canary-987654"),
            ("Rejected ghp_canary123456", "ghp_canary123456"),
            ("Rejected github_pat_canary1234", "github_pat_canary1234"),
            ("Rejected AIzaSyCanary1234567890", "AIzaSyCanary1234567890"),
            (
                "Rejected eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJjYW5hcnkifQ.sig_canary_99",
                "sig_canary_99",
            ),
            ("sk-bare-code-canary", "sk-bare-code-canary"),
        ] {
            let sanitized = sanitize_provider_diagnostic(raw);
            assert!(
                !sanitized.contains(canary),
                "bare canary `{canary}` leaked in `{sanitized}`"
            );
            assert!(sanitized.contains("[REDACTED]"), "{sanitized}");
        }
        assert_eq!(
            sanitize_provider_diagnostic("Rejected sk-canary-123456."),
            "Rejected [REDACTED]."
        );
        // Redaction runs before truncation even when a bare key sits past the truncation boundary.
        let long_tail = format!("{} Rejected sk-tail-canary-9999", "a".repeat(5_000));
        let sanitized_long = sanitize_provider_diagnostic(&long_tail);
        assert!(!sanitized_long.contains("sk-tail-canary-9999"));
        // Ordinary identifiers and words are not falsely redacted.
        for benign in [
            "invalid_api_key",
            "rate_limit_exceeded",
            "http_429",
            "disk-space exhausted on task_failed",
        ] {
            assert_eq!(sanitize_provider_diagnostic(benign), benign);
        }
    }
}
