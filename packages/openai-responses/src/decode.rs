//! Streaming decode helpers for the `OpenAI` Responses API.
//!
//! These helpers translate decoded Responses stream events into normalized provider turn events.
//! They own no transport, no authentication, and no runtime state: callers supply a
//! [`ResponsesEventSink`] implementation plus the mutable accumulators that carry partial state
//! across events.

use crate::ResponsesEventSink;
use std::collections::BTreeMap;

/// Partial state for one streamed tool call.
#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    /// Provider-assigned tool-call id.
    pub id: Option<String>,
    /// Tool name as reported by the provider.
    pub name: Option<String>,
    /// Accumulated serialized JSON arguments.
    pub arguments: String,
    /// Number of accumulated argument bytes already emitted as normalized deltas.
    pub emitted_argument_bytes: usize,
    /// Whether a start event was already reported.
    pub started: bool,
    /// Whether complete arguments contradicted the reported deltas, which ends the deltas.
    pub contradicted: bool,
}

impl ToolCallAccumulator {
    /// Replace the accumulated arguments with the provider's complete ones, unless those are empty.
    ///
    /// Reported deltas cannot be taken back. If the complete arguments do not start with the part
    /// already reported, no further delta of this call would fit it, and only the finished call
    /// carries them.
    fn replace_arguments(&mut self, arguments: &str) {
        if arguments.is_empty() {
            return;
        }
        self.contradicted |= !self
            .arguments
            .get(..self.emitted_argument_bytes)
            .is_some_and(|reported| arguments.starts_with(reported));
        arguments.clone_into(&mut self.arguments);
    }
}

/// Partial state for one streamed reasoning item.
#[derive(Debug, Default)]
pub struct ReasoningItemAccumulator {
    /// Provider reasoning item id.
    pub id: Option<String>,
    /// Opaque provider reasoning payload.
    pub encrypted_content: Option<String>,
    /// Summary parts by part index.
    pub summary: BTreeMap<u32, String>,
    /// Raw and legacy content parts by part index.
    pub content: BTreeMap<u32, String>,
    /// Whether a start event was already reported.
    pub started: bool,
    /// Whether a completion event was already reported.
    pub finished: bool,
}

impl ReasoningItemAccumulator {
    /// Stable activity id for this reasoning item.
    ///
    /// Falls back to a positional id when the provider has not yet reported an item id.
    #[must_use]
    pub fn activity_id(&self, output_index: u32) -> String {
        self.id
            .clone()
            .unwrap_or_else(|| format!("reasoning-{output_index}"))
    }
}

/// Resolve the output index for a reasoning event.
///
/// Prefers the provider-reported `output_index`, then matches an already-tracked item by id, and
/// finally falls back to the number of tracked items. An event without an id matches the first
/// tracked item that also has none.
#[must_use]
pub fn reasoning_output_index(
    event: &serde_json::Value,
    reasoning_items: &BTreeMap<u32, ReasoningItemAccumulator>,
) -> u32 {
    if let Some(output_index) = event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
    {
        return output_index;
    }
    let item_id = event
        .get("item_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            event
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(serde_json::Value::as_str)
        });
    if let Some((index, _)) = reasoning_items
        .iter()
        .find(|(_, item)| item.id.as_deref() == item_id)
    {
        return *index;
    }
    u32::try_from(reasoning_items.len()).unwrap_or(u32::MAX)
}

/// Report a reasoning activity start exactly once per item.
pub fn ensure_reasoning_activity_started(
    sink: &impl ResponsesEventSink,
    output_index: u32,
    item: &mut ReasoningItemAccumulator,
) {
    if item.started {
        return;
    }
    item.started = true;
    sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
        event: bcode_session_models::ReasoningActivityEvent::Started {
            activity_id: item.activity_id(output_index),
            order: output_index,
        },
    });
}

/// Part addressing and presentation metadata for one reasoning content kind.
const fn reasoning_part_shape(
    kind: bcode_session_models::ReasoningContentKind,
) -> (&'static str, bcode_session_models::ReasoningContentRole) {
    match kind {
        bcode_session_models::ReasoningContentKind::Summary => (
            "summary",
            bcode_session_models::ReasoningContentRole::Milestone,
        ),
        bcode_session_models::ReasoningContentKind::Raw => {
            ("raw", bcode_session_models::ReasoningContentRole::Detail)
        }
        bcode_session_models::ReasoningContentKind::Legacy => (
            "legacy",
            bcode_session_models::ReasoningContentRole::Unknown,
        ),
    }
}

/// Index of the part addressed by a reasoning event.
fn reasoning_part_index(
    event: &serde_json::Value,
    kind: bcode_session_models::ReasoningContentKind,
) -> u32 {
    match kind {
        bcode_session_models::ReasoningContentKind::Summary => event.get("summary_index"),
        bcode_session_models::ReasoningContentKind::Raw
        | bcode_session_models::ReasoningContentKind::Legacy => event.get("content_index"),
    }
    .and_then(serde_json::Value::as_u64)
    .and_then(|index| u32::try_from(index).ok())
    .unwrap_or(0)
}

/// Select the accumulator part map for one reasoning content kind.
const fn reasoning_parts(
    item: &mut ReasoningItemAccumulator,
    kind: bcode_session_models::ReasoningContentKind,
) -> &mut BTreeMap<u32, String> {
    match kind {
        bcode_session_models::ReasoningContentKind::Summary => &mut item.summary,
        bcode_session_models::ReasoningContentKind::Raw
        | bcode_session_models::ReasoningContentKind::Legacy => &mut item.content,
    }
}

/// Adopt a provider item id onto an accumulator that does not have one yet.
fn adopt_item_id(item: &mut ReasoningItemAccumulator, event: &serde_json::Value) {
    if item.id.is_none()
        && let Some(item_id) = event.get("item_id").and_then(serde_json::Value::as_str)
    {
        item.id = Some(item_id.to_owned());
    }
}

/// Apply an incremental reasoning text delta.
pub fn process_responses_reasoning_delta(
    event: &serde_json::Value,
    sink: &impl ResponsesEventSink,
    reasoning_items: &mut BTreeMap<u32, ReasoningItemAccumulator>,
    kind: bcode_session_models::ReasoningContentKind,
) {
    let Some(delta) = event
        .get("delta")
        .and_then(serde_json::Value::as_str)
        .filter(|delta| !delta.is_empty())
    else {
        return;
    };
    let output_index = reasoning_output_index(event, reasoning_items);
    let part_index = reasoning_part_index(event, kind);
    let item = reasoning_items.entry(output_index).or_default();
    adopt_item_id(item, event);
    ensure_reasoning_activity_started(sink, output_index, item);
    let activity_id = item.activity_id(output_index);
    let (prefix, role) = reasoning_part_shape(kind);
    reasoning_parts(item, kind)
        .entry(part_index)
        .or_default()
        .push_str(delta);
    sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
        event: bcode_session_models::ReasoningActivityEvent::PartDelta {
            activity_id,
            activity_order: output_index,
            part_id: format!("{prefix}-{part_index}"),
            kind,
            role,
            part_order: part_index,
            text: delta.to_owned(),
        },
    });
}

/// Apply a completed reasoning text part.
pub fn process_responses_reasoning_done(
    event: &serde_json::Value,
    sink: &impl ResponsesEventSink,
    reasoning_items: &mut BTreeMap<u32, ReasoningItemAccumulator>,
    kind: bcode_session_models::ReasoningContentKind,
) {
    let Some(text) = event.get("text").and_then(serde_json::Value::as_str) else {
        return;
    };
    let output_index = reasoning_output_index(event, reasoning_items);
    let part_index = reasoning_part_index(event, kind);
    let item = reasoning_items.entry(output_index).or_default();
    adopt_item_id(item, event);
    ensure_reasoning_activity_started(sink, output_index, item);
    let activity_id = item.activity_id(output_index);
    let (prefix, role) = reasoning_part_shape(kind);
    reasoning_parts(item, kind).insert(part_index, text.to_owned());
    sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
        event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
            activity_id,
            activity_order: output_index,
            part_id: format!("{prefix}-{part_index}"),
            kind,
            role,
            part_order: part_index,
            text: text.to_owned(),
        },
    });
}

/// Apply an incremental tool-call arguments delta.
///
/// A `ToolCallDelta` event is reported only once the provider has assigned a call id, so callers
/// never observe a delta they cannot correlate.
pub fn process_responses_function_arguments_delta(
    event: &serde_json::Value,
    sink: &impl ResponsesEventSink,
    tool_calls: &mut BTreeMap<u32, ToolCallAccumulator>,
) {
    let output_index = reported_output_index(event);
    if let Some(delta) = event.get("delta").and_then(serde_json::Value::as_str) {
        let entry = tool_calls.entry(output_index).or_default();
        entry.arguments.push_str(delta);
        if !delta.is_empty()
            && !entry.contradicted
            && let Some(call_id) = &entry.id
        {
            sink.push(bcode_model::ProviderTurnEvent::ToolCallDelta {
                call_id: call_id.clone(),
                delta: delta.to_string(),
            });
            entry.emitted_argument_bytes = entry.arguments.len();
        }
    }
}

/// Replace accumulated tool-call arguments with the provider's completed arguments.
///
/// Empty ones are ignored, so that they do not discard what was streamed.
pub fn process_responses_function_arguments_done(
    event: &serde_json::Value,
    tool_calls: &mut BTreeMap<u32, ToolCallAccumulator>,
) {
    let output_index = reported_output_index(event);
    if let Some(arguments) = event.get("arguments").and_then(serde_json::Value::as_str) {
        tool_calls
            .entry(output_index)
            .or_default()
            .replace_arguments(arguments);
    }
}

/// Output index reported directly by a Responses stream event, defaulting to the first slot.
///
/// This is the simple positional read. Reasoning events additionally fall back to id matching;
/// see [`reasoning_output_index`].
#[must_use]
pub fn reported_output_index(event: &serde_json::Value) -> u32 {
    event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
        .unwrap_or(0)
}

/// Resolve the tool-call output index for an event.
///
/// Prefers the provider-reported `output_index`, then matches an already-tracked call by
/// `call_id`, and finally falls back to the number of tracked calls. An item without a `call_id`
/// matches the first tracked call that has no id.
#[must_use]
pub fn tool_call_output_index(
    event: &serde_json::Value,
    item: &serde_json::Value,
    tool_calls: &BTreeMap<u32, ToolCallAccumulator>,
) -> u32 {
    if let Some(output_index) = event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
    {
        return output_index;
    }
    let call_id = item.get("call_id").and_then(serde_json::Value::as_str);
    if let Some((index, _)) = tool_calls
        .iter()
        .find(|(_, call)| call.id.as_deref() == call_id)
    {
        return *index;
    }
    u32::try_from(tool_calls.len()).unwrap_or(u32::MAX)
}

/// Concatenated assistant text carried by a message output item, when non-empty.
///
/// Includes the explanation of refusal parts, which is in their `refusal` field.
#[must_use]
pub fn responses_output_item_text(event: &serde_json::Value) -> Option<String> {
    let text = message_item_parts(event)?
        .iter()
        .filter_map(|part| {
            let field = match part.get("type").and_then(serde_json::Value::as_str)? {
                "output_text" | "text" => part.get("text"),
                "refusal" => part.get("refusal").or_else(|| part.get("text")),
                _ => None,
            };
            field.and_then(serde_json::Value::as_str)
        })
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

/// Whether a message output item contains a refusal part.
#[must_use]
pub fn responses_output_item_is_refusal(event: &serde_json::Value) -> bool {
    message_item_parts(event).is_some_and(|parts| {
        parts
            .iter()
            .any(|part| part.get("type").and_then(serde_json::Value::as_str) == Some("refusal"))
    })
}

fn message_item_parts(event: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    let item = event.get("item")?;
    if item.get("type").and_then(serde_json::Value::as_str) != Some("message") {
        return None;
    }
    item.get("content").and_then(serde_json::Value::as_array)
}

/// Apply a `function_call` output item, reporting a tool-call start once id and name are known.
///
/// `resolve_tool_name` maps the provider-visible tool name back to its original name. Once the call
/// has started, arguments beyond those already reported are sent as a delta. Complete arguments that
/// contradict the reported part replace the accumulated ones and end the deltas of the call.
pub fn process_responses_output_item(
    event: &serde_json::Value,
    sink: &impl ResponsesEventSink,
    tool_calls: &mut BTreeMap<u32, ToolCallAccumulator>,
    saw_tool_call: &mut bool,
    resolve_tool_name: &dyn Fn(&str) -> String,
) {
    let Some(item) = event.get("item") else {
        return;
    };
    if item.get("type").and_then(serde_json::Value::as_str) != Some("function_call") {
        return;
    }
    *saw_tool_call = true;
    let output_index = tool_call_output_index(event, item, tool_calls);
    let entry = tool_calls.entry(output_index).or_default();
    if let Some(call_id) = item.get("call_id").and_then(serde_json::Value::as_str) {
        entry.id = Some(call_id.to_string());
    }
    if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
        entry.name = Some(name.to_string());
    }
    if let Some(arguments) = item.get("arguments").and_then(serde_json::Value::as_str)
        && !arguments.is_empty()
    {
        entry.replace_arguments(arguments);
    }
    if !entry.started
        && let (Some(id), Some(name)) = (&entry.id, &entry.name)
    {
        sink.push(bcode_model::ProviderTurnEvent::ToolCallStarted {
            call_id: id.clone(),
            name: resolve_tool_name(name),
        });
        entry.started = true;
    }
    if entry.started
        && !entry.contradicted
        && let Some(delta) = entry.arguments.get(entry.emitted_argument_bytes..)
        && !delta.is_empty()
        && let Some(call_id) = entry.id.clone()
    {
        let delta = delta.to_owned();
        sink.push(bcode_model::ProviderTurnEvent::ToolCallDelta { call_id, delta });
        entry.emitted_argument_bytes = entry.arguments.len();
    }
}

/// Apply a `reasoning` output item, reporting opaque state, completed parts, and completion.
pub fn process_responses_reasoning_output_item(
    event: &serde_json::Value,
    sink: &impl ResponsesEventSink,
    reasoning_items: &mut BTreeMap<u32, ReasoningItemAccumulator>,
    completed: bool,
) {
    let Some(item_value) = event.get("item") else {
        return;
    };
    if item_value.get("type").and_then(serde_json::Value::as_str) != Some("reasoning") {
        return;
    }
    let output_index = event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
        .unwrap_or_else(|| reasoning_output_index(event, reasoning_items));
    let item = reasoning_items.entry(output_index).or_default();
    if let Some(id) = item_value.get("id").and_then(serde_json::Value::as_str) {
        item.id = Some(id.to_owned());
    }
    ensure_reasoning_activity_started(sink, output_index, item);
    let activity_id = item.activity_id(output_index);
    if let Some(encrypted_content) = item_value
        .get("encrypted_content")
        .and_then(serde_json::Value::as_str)
        .filter(|encrypted_content| !encrypted_content.is_empty())
    {
        item.encrypted_content = Some(encrypted_content.to_owned());
        sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
            event: bcode_session_models::ReasoningActivityEvent::OpaqueObserved {
                activity_id: activity_id.clone(),
                activity_order: output_index,
            },
        });
    }
    if let Some(summary) = item_value
        .get("summary")
        .and_then(serde_json::Value::as_array)
    {
        for (index, part) in summary.iter().enumerate() {
            let Some(text) = part
                .get("text")
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                continue;
            };
            let part_order = u32::try_from(index).unwrap_or(u32::MAX);
            item.summary.insert(part_order, text.to_owned());
            sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                    activity_id: activity_id.clone(),
                    activity_order: output_index,
                    part_id: format!("summary-{part_order}"),
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    role: bcode_session_models::ReasoningContentRole::Milestone,
                    part_order,
                    text: text.to_owned(),
                },
            });
        }
    }
    if let Some(content) = item_value
        .get("content")
        .and_then(serde_json::Value::as_array)
    {
        for (index, part) in content.iter().enumerate() {
            if !matches!(
                part.get("type").and_then(serde_json::Value::as_str),
                Some("reasoning_text" | "text")
            ) {
                continue;
            }
            let Some(text) = part
                .get("text")
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                continue;
            };
            let part_order = u32::try_from(index).unwrap_or(u32::MAX);
            item.content.insert(part_order, text.to_owned());
            sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                    activity_id: activity_id.clone(),
                    activity_order: output_index,
                    part_id: format!("raw-{part_order}"),
                    kind: bcode_session_models::ReasoningContentKind::Raw,
                    role: bcode_session_models::ReasoningContentRole::Detail,
                    part_order,
                    text: text.to_owned(),
                },
            });
        }
    }
    if completed && !item.finished {
        item.finished = true;
        sink.push(bcode_model::ProviderTurnEvent::ReasoningActivity {
            event: bcode_session_models::ReasoningActivityEvent::Finished {
                activity_id,
                activity_order: output_index,
                status: bcode_session_models::ReasoningActivityStatus::Completed,
            },
        });
    }
}

/// Reason string for an incomplete Responses stream, defaulting to `response_incomplete`.
///
/// Accepts either a `response.incomplete` event or a bare response object.
#[must_use]
pub fn responses_incomplete_reason(event: &serde_json::Value) -> &str {
    event
        .get("response")
        .unwrap_or(event)
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(serde_json::Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("response_incomplete")
}

/// Decode accumulated tool-call arguments into a JSON value.
///
/// Empty or whitespace-only arguments decode to an empty object, matching providers that omit
/// arguments entirely for zero-argument tools.
///
/// # Errors
///
/// Returns a non-retryable `tool_arguments_decode_failed` error when the accumulated arguments are
/// not valid JSON. The message includes the call id, tool name, and byte length, but never the
/// argument content itself, so tool payloads cannot leak into diagnostics.
pub fn parse_tool_arguments(
    arguments: &str,
    call_id: &str,
    tool_name: &str,
) -> Result<serde_json::Value, bcode_model::ProviderError> {
    if arguments.trim().is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(arguments).map_err(|decode_error| {
        let mut error = decode_error_template(format!(
            "failed to decode arguments for tool call {call_id} ({tool_name}): {decode_error}; received {} bytes",
            arguments.len()
        ));
        error.retryable = false;
        error
    })
}

/// Build the `tool_arguments_decode_failed` provider error.
fn decode_error_template(message: String) -> bcode_model::ProviderError {
    bcode_model::ProviderError {
        code: "tool_arguments_decode_failed".to_string(),
        category: bcode_model::ProviderErrorCategory::ProviderInternal,
        message,
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

/// One decoded line from a Responses SSE stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponsesStreamLine {
    /// The line carries no payload (comment, blank line, another field, or empty data).
    Ignored,
    /// The stream signalled completion with the `[DONE]` sentinel.
    Done,
    /// The line carries a JSON event payload.
    Event(serde_json::Value),
}

/// Classify one already-trimmed SSE line from a Responses stream.
///
/// Only non-empty `data:` fields carry payloads; everything else is
/// [`ResponsesStreamLine::Ignored`] so callers can skip comments and framing fields without
/// interpreting them.
///
/// # Errors
///
/// Returns a non-retryable `stream_decode_failed` error when a `data:` payload is not valid JSON.
pub fn classify_responses_stream_line(
    line: &str,
) -> Result<ResponsesStreamLine, bcode_model::ProviderError> {
    let Some(data) = stream_line_data(line) else {
        return Ok(ResponsesStreamLine::Ignored);
    };
    if data == "[DONE]" {
        return Ok(ResponsesStreamLine::Done);
    }
    serde_json::from_str::<serde_json::Value>(data)
        .map(ResponsesStreamLine::Event)
        .map_err(|error| stream_decode_failed(&error.to_string()))
}

/// Payload of a `data:` line, or `None` for any other line and for an empty payload.
///
/// The space after the colon is optional in server-sent events.
// Option is already must-use; repository policy forbids redundant must-use attributes.
#[allow(clippy::must_use_candidate)]
pub fn stream_line_data(line: &str) -> Option<&str> {
    line.strip_prefix("data:")
        .map(str::trim)
        .filter(|data| !data.is_empty())
}

/// Build the `stream_decode_failed` provider error.
///
/// It is not retryable: a server that sends a form this crate cannot decode sends it again, and
/// each attempt can be billed.
#[must_use]
pub fn stream_decode_failed(message: &str) -> bcode_model::ProviderError {
    bcode_model::ProviderError {
        code: "stream_decode_failed".to_string(),
        category: bcode_model::ProviderErrorCategory::ProviderInternal,
        message: message.to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

/// Reassembles the lines of a byte stream that arrives in arbitrary chunks.
///
/// Bytes are decoded only once their line is complete, so a character or a `\r\n` terminator split
/// between chunks survives.
#[derive(Debug, Default)]
pub struct StreamLineDecoder {
    buffer: Vec<u8>,
}

impl StreamLineDecoder {
    /// Append one network chunk.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Take the next complete line, without its terminator.
    ///
    /// # Errors
    ///
    /// Returns a non-retryable `stream_decode_failed` error when the line is not valid UTF-8.
    pub fn next_line(&mut self) -> Result<Option<String>, bcode_model::ProviderError> {
        let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let mut line = self.buffer.drain(..=position).collect::<Vec<_>>();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8(line)
            .map(Some)
            .map_err(|error| stream_decode_failed(&format!("stream was not valid UTF-8: {error}")))
    }

    /// Complete the last line when the stream ended without a terminator.
    pub fn finish(&mut self) {
        if !self.buffer.is_empty() {
            self.buffer.push(b'\n');
        }
    }

    /// Number of bytes received but not yet returned.
    #[must_use]
    pub const fn buffered_bytes(&self) -> usize {
        self.buffer.len()
    }
}

/// The event type reported by a Responses stream event, or an empty string when absent.
#[must_use]
pub fn responses_event_type(event: &serde_json::Value) -> &str {
    event
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

/// Non-empty assistant text carried by a text or refusal delta event.
///
/// The event type is not checked, so reasoning and tool-argument deltas are returned too. Check
/// [`responses_event_type`] first.
#[must_use]
pub fn responses_text_delta(event: &serde_json::Value) -> Option<&str> {
    event
        .get("delta")
        .and_then(serde_json::Value::as_str)
        .filter(|delta| !delta.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        events: std::cell::RefCell<Vec<bcode_model::ProviderTurnEvent>>,
    }

    impl ResponsesEventSink for Recorder {
        fn push(&self, event: bcode_model::ProviderTurnEvent) {
            self.events.borrow_mut().push(event);
        }
    }

    #[test]
    fn contradicting_complete_arguments_are_kept_without_a_wrong_delta() {
        let started = |arguments: &str| {
            serde_json::json!({"output_index": 0, "item": {
                "type": "function_call", "call_id": "call", "name": "tool", "arguments": arguments
            }})
        };
        let delta = serde_json::json!({"output_index": 0, "delta": "{\"a\":1"});
        // The reported length is inside a character, inside the text, and beyond its end.
        for complete in ["{\"ab\u{1f600}\":2}", "{\"other\":true}", "{}"] {
            for separate_done_event in [false, true] {
                let recorder = Recorder::default();
                let mut calls = BTreeMap::new();
                let mut saw = false;
                let rename = |name: &str| name.to_owned();
                let mut item = |value: &serde_json::Value, calls: &mut _| {
                    process_responses_output_item(value, &recorder, calls, &mut saw, &rename);
                };
                item(&started(""), &mut calls);
                process_responses_function_arguments_delta(&delta, &recorder, &mut calls);
                if separate_done_event {
                    process_responses_function_arguments_done(
                        &serde_json::json!({"output_index": 0, "arguments": complete}),
                        &mut calls,
                    );
                }
                item(&started(complete), &mut calls);

                assert_eq!(calls[&0].arguments, complete);
                let deltas = recorder
                    .events
                    .borrow()
                    .iter()
                    .filter(|event| {
                        matches!(event, bcode_model::ProviderTurnEvent::ToolCallDelta { .. })
                    })
                    .count();
                assert_eq!(deltas, 1, "{complete}");
            }
        }
    }

    #[test]
    fn arguments_reported_as_deltas_are_not_reported_again() {
        // Arguments of the done event, and of the item that follows it.
        for (done, last, expected) in [
            // Empty complete arguments say nothing.
            ("", "{\"a\":1}", "{\"a\":1}"),
            ("", "", "{\"a\":1}"),
            // The last item extends arguments that already contradicted the delta.
            ("{\"b\"", "{\"b\":2}", "{\"b\":2}"),
        ] {
            let recorder = Recorder::default();
            let mut calls = BTreeMap::new();
            let mut saw = false;
            let rename = |name: &str| name.to_owned();
            let mut item = |arguments: &str, calls: &mut _| {
                let event = serde_json::json!({"output_index": 0, "item": {
                    "type": "function_call", "call_id": "call", "name": "tool", "arguments": arguments
                }});
                process_responses_output_item(&event, &recorder, calls, &mut saw, &rename);
            };
            item("", &mut calls);
            process_responses_function_arguments_delta(
                &serde_json::json!({"output_index": 0, "delta": "{\"a\":1}"}),
                &recorder,
                &mut calls,
            );
            process_responses_function_arguments_done(
                &serde_json::json!({"output_index": 0, "arguments": done}),
                &mut calls,
            );
            item(last, &mut calls);

            assert_eq!(calls[&0].arguments, expected);
            let deltas = recorder
                .events
                .borrow()
                .iter()
                .filter_map(|event| match event {
                    bcode_model::ProviderTurnEvent::ToolCallDelta { delta, .. } => {
                        Some(delta.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(deltas, ["{\"a\":1}"], "{done:?} then {last:?}");
        }
    }

    #[test]
    fn every_reasoning_kind_maps_to_its_documented_part_map_and_role() {
        // Regression guard for helper extraction: the original inlined this mapping four times.
        // Summary parts accumulate separately from Raw/Legacy, which share the content map.
        let recorder = Recorder::default();
        let mut items = BTreeMap::new();

        for (kind, index_field, expected_prefix, expected_role) in [
            (
                bcode_session_models::ReasoningContentKind::Summary,
                "summary_index",
                "summary",
                bcode_session_models::ReasoningContentRole::Milestone,
            ),
            (
                bcode_session_models::ReasoningContentKind::Raw,
                "content_index",
                "raw",
                bcode_session_models::ReasoningContentRole::Detail,
            ),
            (
                bcode_session_models::ReasoningContentKind::Legacy,
                "content_index",
                "legacy",
                bcode_session_models::ReasoningContentRole::Unknown,
            ),
        ] {
            items.clear();
            let event = serde_json::json!({
                "output_index": 0,
                index_field: 3,
                "delta": "text"
            });
            process_responses_reasoning_delta(&event, &recorder, &mut items, kind);

            // The index field is read from the kind-appropriate key.
            let item = &items[&0];
            let parts = match kind {
                bcode_session_models::ReasoningContentKind::Summary => &item.summary,
                bcode_session_models::ReasoningContentKind::Raw
                | bcode_session_models::ReasoningContentKind::Legacy => &item.content,
            };
            assert_eq!(
                parts.get(&3).map(String::as_str),
                Some("text"),
                "{kind:?} must accumulate at the index from {index_field}"
            );

            let events = recorder.events.borrow();
            let last = events.last().expect("a delta event was reported");
            let bcode_model::ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta { part_id, role, .. },
            } = last
            else {
                panic!("expected a reasoning part delta, got {last:?}");
            };
            assert_eq!(part_id, &format!("{expected_prefix}-3"), "{kind:?}");
            assert_eq!(*role, expected_role, "{kind:?}");
        }
    }

    #[test]
    fn stream_lines_classify_by_sse_field() {
        assert_eq!(
            classify_responses_stream_line("data: [DONE]").expect("done decodes"),
            ResponsesStreamLine::Done
        );
        assert_eq!(
            classify_responses_stream_line(r#"data: {"type":"response.completed"}"#)
                .expect("event decodes"),
            ResponsesStreamLine::Event(serde_json::json!({"type": "response.completed"}))
        );
        // Comments, blank lines, and non-`data:` fields carry no payload.
        for line in ["", ": keep-alive", "event: message", "id: 1"] {
            assert_eq!(
                classify_responses_stream_line(line).expect("non-data lines are ignored"),
                ResponsesStreamLine::Ignored,
                "line: {line:?}"
            );
        }
    }

    #[test]
    fn malformed_stream_payloads_fail_without_a_retry() {
        let error = classify_responses_stream_line("data: {not json")
            .expect_err("malformed payload must fail");
        assert_eq!(error.code, "stream_decode_failed");
        assert!(!error.retryable);
    }

    #[test]
    fn data_lines_do_not_need_a_space_after_the_colon() {
        for line in [r#"data:{"a":1}"#, r#"data: {"a":1}"#] {
            assert_eq!(
                classify_responses_stream_line(line).expect("data line decodes"),
                ResponsesStreamLine::Event(serde_json::json!({"a": 1}))
            );
        }
        assert_eq!(
            classify_responses_stream_line("data:[DONE]").expect("done decodes"),
            ResponsesStreamLine::Done
        );
        assert_eq!(
            classify_responses_stream_line("data:").expect("empty data is ignored"),
            ResponsesStreamLine::Ignored
        );
    }

    #[test]
    fn line_decoder_survives_a_split_at_every_byte() {
        let text = "data: 😀 漢字\r\ndata: next\n";
        for split in 0..=text.len() {
            let mut decoder = StreamLineDecoder::default();
            let mut lines = Vec::new();
            for chunk in [&text.as_bytes()[..split], &text.as_bytes()[split..]] {
                decoder.push(chunk);
                while let Some(line) = decoder.next_line().expect("valid UTF-8") {
                    lines.push(line);
                }
            }
            assert_eq!(lines, ["data: 😀 漢字", "data: next"], "split at {split}");
            assert_eq!(decoder.buffered_bytes(), 0);
        }
    }

    #[test]
    fn line_decoder_returns_an_unterminated_last_line_and_rejects_invalid_text() {
        let mut decoder = StreamLineDecoder::default();
        decoder.push(b"data: [DONE]");
        assert_eq!(decoder.next_line().expect("incomplete line"), None);
        decoder.finish();
        assert_eq!(
            decoder.next_line().expect("last line").as_deref(),
            Some("data: [DONE]")
        );
        decoder.finish();
        assert_eq!(decoder.next_line().expect("nothing left"), None);

        decoder.push(b"data: \xff\n");
        let error = decoder.next_line().expect_err("invalid UTF-8 must fail");
        assert_eq!(error.code, "stream_decode_failed");
        assert!(!error.retryable);
    }

    #[test]
    fn event_type_and_text_delta_accessors_tolerate_missing_fields() {
        assert_eq!(
            responses_event_type(&serde_json::json!({"type": "response.completed"})),
            "response.completed"
        );
        assert_eq!(responses_event_type(&serde_json::json!({})), "");

        assert_eq!(
            responses_text_delta(&serde_json::json!({"delta": "hi"})),
            Some("hi")
        );
        // Empty deltas are treated as absent so callers never emit empty text.
        assert_eq!(
            responses_text_delta(&serde_json::json!({"delta": ""})),
            None
        );
        assert_eq!(responses_text_delta(&serde_json::json!({})), None);
    }

    #[test]
    fn empty_tool_arguments_decode_to_an_empty_object() {
        for arguments in ["", "   ", "\n\t"] {
            let value = parse_tool_arguments(arguments, "call_1", "read")
                .expect("blank arguments must decode");
            assert_eq!(value, serde_json::json!({}));
        }
    }

    #[test]
    fn valid_tool_arguments_decode_verbatim() {
        let value = parse_tool_arguments(r#"{"path":"a.rs","limit":10}"#, "call_1", "read")
            .expect("valid arguments must decode");
        assert_eq!(value, serde_json::json!({"path": "a.rs", "limit": 10}));
    }

    #[test]
    fn malformed_tool_arguments_fail_closed_without_leaking_content() {
        let secret = r#"{"token":"sk-super-secret-value"#;
        let error = parse_tool_arguments(secret, "call_9", "shell.run")
            .expect_err("malformed arguments must fail");

        assert_eq!(error.code, "tool_arguments_decode_failed");
        assert!(
            !error.retryable,
            "a malformed payload will not become valid on retry"
        );
        // Diagnostics identify the call and size but must never echo the payload, which can carry
        // secrets from tool arguments.
        assert!(error.message.contains("call_9"));
        assert!(error.message.contains("shell.run"));
        assert!(error.message.contains(&format!("{} bytes", secret.len())));
        assert!(
            !error.message.contains("sk-super-secret-value"),
            "argument content must not enter diagnostics: {}",
            error.message
        );
    }

    #[test]
    fn incomplete_reason_reads_nested_or_bare_responses_and_defaults() {
        assert_eq!(
            responses_incomplete_reason(&serde_json::json!({
                "response": {"incomplete_details": {"reason": "max_output_tokens"}}
            })),
            "max_output_tokens"
        );
        // A bare response object is accepted too.
        assert_eq!(
            responses_incomplete_reason(&serde_json::json!({
                "incomplete_details": {"reason": "content_filter"}
            })),
            "content_filter"
        );
        // Missing and blank reasons fall back to a stable default.
        assert_eq!(
            responses_incomplete_reason(&serde_json::json!({})),
            "response_incomplete"
        );
        assert_eq!(
            responses_incomplete_reason(&serde_json::json!({
                "incomplete_details": {"reason": "   "}
            })),
            "response_incomplete"
        );
    }

    #[test]
    fn tool_call_output_index_prefers_reported_index_then_call_id_then_position() {
        let mut calls = BTreeMap::new();
        assert_eq!(
            tool_call_output_index(
                &serde_json::json!({"output_index": 4}),
                &serde_json::json!({}),
                &calls
            ),
            4
        );

        calls.insert(
            2,
            ToolCallAccumulator {
                id: Some("call_a".to_string()),
                ..ToolCallAccumulator::default()
            },
        );
        assert_eq!(
            tool_call_output_index(
                &serde_json::json!({}),
                &serde_json::json!({"call_id": "call_a"}),
                &calls
            ),
            2
        );
        assert_eq!(
            tool_call_output_index(
                &serde_json::json!({}),
                &serde_json::json!({"call_id": "unknown"}),
                &calls
            ),
            1
        );
    }

    #[test]
    fn output_item_text_concatenates_only_text_parts() {
        let event = serde_json::json!({
            "item": {
                "type": "message",
                "content": [
                    {"type": "output_text", "text": "a"},
                    {"type": "reasoning_text", "text": "skipped"},
                    {"type": "refusal", "refusal": "b"},
                ]
            }
        });
        assert!(responses_output_item_is_refusal(&event));
        assert_eq!(responses_output_item_text(&event).as_deref(), Some("ab"));

        // Non-message items and empty text yield nothing.
        assert!(
            responses_output_item_text(&serde_json::json!({"item": {"type": "reasoning"}}))
                .is_none()
        );
        assert!(
            responses_output_item_text(&serde_json::json!({
                "item": {"type": "message", "content": []}
            }))
            .is_none()
        );
    }

    #[test]
    fn function_call_output_item_reports_start_once_and_maps_the_tool_name() {
        let recorder = Recorder::default();
        let mut calls = BTreeMap::new();
        let mut saw_tool_call = false;
        let event = serde_json::json!({
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "provider_name",
                "arguments": "{}"
            }
        });

        let rename = |name: &str| format!("original::{name}");
        process_responses_output_item(&event, &recorder, &mut calls, &mut saw_tool_call, &rename);
        process_responses_output_item(&event, &recorder, &mut calls, &mut saw_tool_call, &rename);

        assert!(saw_tool_call);
        let events = recorder.events.borrow();
        assert_eq!(events.len(), 2, "start and arguments emit exactly once");
        assert!(matches!(
            &events[0],
            bcode_model::ProviderTurnEvent::ToolCallStarted { call_id, name }
                if call_id == "call_1" && name == "original::provider_name"
        ));
        assert!(matches!(
            &events[1],
            bcode_model::ProviderTurnEvent::ToolCallDelta { call_id, delta }
                if call_id == "call_1" && delta == "{}"
        ));
        assert_eq!(calls[&0].arguments, "{}");
    }

    #[test]
    fn non_function_call_output_items_are_ignored_by_the_tool_handler() {
        let recorder = Recorder::default();
        let mut calls = BTreeMap::new();
        let mut saw_tool_call = false;

        process_responses_output_item(
            &serde_json::json!({"item": {"type": "message"}}),
            &recorder,
            &mut calls,
            &mut saw_tool_call,
            &|name: &str| name.to_string(),
        );

        assert!(!saw_tool_call);
        assert!(calls.is_empty());
        assert!(recorder.events.borrow().is_empty());
    }

    #[test]
    fn reasoning_output_item_records_opaque_state_parts_and_completion() {
        let recorder = Recorder::default();
        let mut items = BTreeMap::new();
        let event = serde_json::json!({
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "opaque",
                "summary": [{"text": "sum"}],
                "content": [
                    {"type": "reasoning_text", "text": "raw"},
                    {"type": "image", "text": "ignored"}
                ]
            }
        });

        process_responses_reasoning_output_item(&event, &recorder, &mut items, true);

        let item = &items[&0];
        assert_eq!(item.encrypted_content.as_deref(), Some("opaque"));
        assert_eq!(item.summary.get(&0).map(String::as_str), Some("sum"));
        assert_eq!(item.content.get(&0).map(String::as_str), Some("raw"));
        assert!(!item.content.contains_key(&1), "non-text parts are skipped");
        assert!(item.finished);
        // A single output item may expose opaque evidence before its readable parts.
        // Consumers must wait for Finished before interpreting absence as definitive.
        let events = recorder.events.borrow();
        let position = |predicate: fn(&bcode_session_models::ReasoningActivityEvent) -> bool| {
            events.iter().position(|event| matches!(event,
                bcode_model::ProviderTurnEvent::ReasoningActivity { event } if predicate(event)
            )).expect("reasoning event")
        };
        let opaque = position(|event| {
            matches!(
                event,
                bcode_session_models::ReasoningActivityEvent::OpaqueObserved { .. }
            )
        });
        let readable = position(|event| {
            matches!(
                event,
                bcode_session_models::ReasoningActivityEvent::PartCompleted { .. }
            )
        });
        let terminal = position(|event| {
            matches!(
                event,
                bcode_session_models::ReasoningActivityEvent::Finished { .. }
            )
        });
        assert!(opaque < readable && readable < terminal);
        drop(events);

        // Completion is reported only once.
        let before = recorder.events.borrow().len();
        process_responses_reasoning_output_item(&event, &recorder, &mut items, true);
        let finished = recorder
            .events
            .borrow()
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    bcode_model::ProviderTurnEvent::ReasoningActivity {
                        event: bcode_session_models::ReasoningActivityEvent::Finished { .. }
                    }
                )
            })
            .count();
        assert_eq!(finished, 1);
        assert!(recorder.events.borrow().len() >= before);
    }

    #[test]
    fn tool_argument_deltas_accumulate_and_only_emit_with_a_call_id() {
        let recorder = Recorder::default();
        let mut calls = BTreeMap::new();

        // No call id yet: arguments accumulate silently.
        process_responses_function_arguments_delta(
            &serde_json::json!({"output_index": 0, "delta": "{\"a\""}),
            &recorder,
            &mut calls,
        );
        assert!(recorder.events.borrow().is_empty());
        assert_eq!(calls[&0].arguments, "{\"a\"");

        calls.get_mut(&0).expect("entry exists").id = Some("call_1".to_string());
        process_responses_function_arguments_delta(
            &serde_json::json!({"output_index": 0, "delta": ":1}"}),
            &recorder,
            &mut calls,
        );
        assert_eq!(calls[&0].arguments, "{\"a\":1}");
        assert_eq!(recorder.events.borrow().len(), 1);

        // Empty deltas never emit.
        process_responses_function_arguments_delta(
            &serde_json::json!({"output_index": 0, "delta": ""}),
            &recorder,
            &mut calls,
        );
        assert_eq!(recorder.events.borrow().len(), 1);
    }

    #[test]
    fn arguments_accumulated_before_call_id_emit_once_when_start_becomes_correlatable() {
        let recorder = Recorder::default();
        let mut calls = BTreeMap::new();
        process_responses_function_arguments_delta(
            &serde_json::json!({"output_index": 0, "delta": "{\"new_text\":\"early"}),
            &recorder,
            &mut calls,
        );
        let mut saw_tool_call = false;
        process_responses_output_item(
            &serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "call_early",
                    "name": "filesystem.edit"
                }
            }),
            &recorder,
            &mut calls,
            &mut saw_tool_call,
            &str::to_owned,
        );
        process_responses_output_item(
            &serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "call_early",
                    "name": "filesystem.edit"
                }
            }),
            &recorder,
            &mut calls,
            &mut saw_tool_call,
            &str::to_owned,
        );
        let events = recorder.events.borrow();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    bcode_model::ProviderTurnEvent::ToolCallStarted { .. }
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    bcode_model::ProviderTurnEvent::ToolCallDelta { delta, .. } =>
                        Some(delta.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [r#"{"new_text":"early"#]
        );
    }

    #[test]
    fn tool_argument_deltas_preserve_realistic_fragment_order_after_start() {
        let recorder = Recorder::default();
        let mut calls = BTreeMap::new();
        let mut saw_tool_call = false;
        let rename = |name: &str| name.replace('_', ".");
        process_responses_output_item(
            &serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "call_edit",
                    "name": "filesystem_edit"
                }
            }),
            &recorder,
            &mut calls,
            &mut saw_tool_call,
            &rename,
        );
        for delta in [
            r#"{"path":"src/lib.rs","old_text":"before""#,
            r#", "new_text":"aft"#,
            r#"er"}"#,
        ] {
            process_responses_function_arguments_delta(
                &serde_json::json!({"output_index": 0, "delta": delta}),
                &recorder,
                &mut calls,
            );
        }
        let events = recorder.events.borrow();
        assert!(matches!(
            events.first(),
            Some(bcode_model::ProviderTurnEvent::ToolCallStarted { name, .. })
                if name == "filesystem.edit"
        ));
        let deltas = events
            .iter()
            .filter_map(|event| match event {
                bcode_model::ProviderTurnEvent::ToolCallDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            deltas,
            [
                r#"{"path":"src/lib.rs","old_text":"before""#,
                r#", "new_text":"aft"#,
                r#"er"}"#,
            ]
        );
    }

    #[test]
    fn completed_tool_arguments_replace_accumulated_text() {
        let mut calls = BTreeMap::new();
        calls.insert(
            0,
            ToolCallAccumulator {
                arguments: "partial".to_string(),
                ..ToolCallAccumulator::default()
            },
        );

        process_responses_function_arguments_done(
            &serde_json::json!({"output_index": 0, "arguments": "{\"done\":true}"}),
            &mut calls,
        );
        assert_eq!(calls[&0].arguments, "{\"done\":true}");
    }

    #[test]
    fn missing_output_index_defaults_to_the_first_slot() {
        assert_eq!(reported_output_index(&serde_json::json!({})), 0);
        assert_eq!(
            reported_output_index(&serde_json::json!({"output_index": 5})),
            5
        );
    }

    #[test]
    fn reasoning_output_index_prefers_reported_index_then_id_then_position() {
        let mut items = BTreeMap::new();
        assert_eq!(
            reasoning_output_index(&serde_json::json!({"output_index": 7}), &items),
            7
        );

        items.insert(
            3,
            ReasoningItemAccumulator {
                id: Some("rs_1".to_string()),
                ..ReasoningItemAccumulator::default()
            },
        );
        assert_eq!(
            reasoning_output_index(&serde_json::json!({"item_id": "rs_1"}), &items),
            3
        );
        // Nested `item.id` is also honored.
        assert_eq!(
            reasoning_output_index(&serde_json::json!({"item": {"id": "rs_1"}}), &items),
            3
        );
        // Unknown ids allocate the next positional index.
        assert_eq!(
            reasoning_output_index(&serde_json::json!({"item_id": "other"}), &items),
            1
        );
    }

    #[test]
    fn reasoning_start_is_reported_exactly_once() {
        let recorder = Recorder::default();
        let mut item = ReasoningItemAccumulator::default();
        ensure_reasoning_activity_started(&recorder, 0, &mut item);
        ensure_reasoning_activity_started(&recorder, 0, &mut item);
        assert_eq!(recorder.events.borrow().len(), 1);
        assert!(item.started);
    }

    #[test]
    fn activity_id_falls_back_to_positional_id() {
        let item = ReasoningItemAccumulator::default();
        assert_eq!(item.activity_id(4), "reasoning-4");

        let identified = ReasoningItemAccumulator {
            id: Some("rs_9".to_string()),
            ..ReasoningItemAccumulator::default()
        };
        assert_eq!(identified.activity_id(4), "rs_9");
    }

    #[test]
    fn summary_and_raw_deltas_accumulate_into_separate_part_maps() {
        let recorder = Recorder::default();
        let mut items = BTreeMap::new();

        process_responses_reasoning_delta(
            &serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "sum"}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Summary,
        );
        process_responses_reasoning_delta(
            &serde_json::json!({"output_index": 0, "content_index": 1, "delta": "raw"}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Raw,
        );

        let item = &items[&0];
        assert_eq!(item.summary.get(&0).map(String::as_str), Some("sum"));
        assert_eq!(item.content.get(&1).map(String::as_str), Some("raw"));
    }

    #[test]
    fn empty_and_missing_reasoning_text_is_ignored() {
        let recorder = Recorder::default();
        let mut items = BTreeMap::new();

        process_responses_reasoning_delta(
            &serde_json::json!({"output_index": 0, "delta": ""}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Summary,
        );
        process_responses_reasoning_done(
            &serde_json::json!({"output_index": 0}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Summary,
        );

        assert!(recorder.events.borrow().is_empty());
        assert!(items.is_empty());
    }

    #[test]
    fn completed_part_replaces_accumulated_delta_text() {
        let recorder = Recorder::default();
        let mut items = BTreeMap::new();

        process_responses_reasoning_delta(
            &serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "par"}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Summary,
        );
        process_responses_reasoning_done(
            &serde_json::json!({"output_index": 0, "summary_index": 0, "text": "partial done"}),
            &recorder,
            &mut items,
            bcode_session_models::ReasoningContentKind::Summary,
        );

        assert_eq!(
            items[&0].summary.get(&0).map(String::as_str),
            Some("partial done")
        );
    }
}
