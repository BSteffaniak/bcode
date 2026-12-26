//! Conversion of upstream answers into the `OpenAI` chat completion format.
//!
//! A route translates its upstream events into [`AnswerEvent`]s. Streamed and
//! collected answers are both built from them, so that they cannot disagree.

use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde_json::{Map, Value, json};

use crate::ProviderError;
use crate::sse::SseDecoder;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>>;

/// Reason an answer ended, as named by the `OpenAI` API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

impl FinishReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
        }
    }
}

/// Provider-neutral step of an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerEvent {
    Started {
        id: String,
    },
    Text(String),
    Refusal(String),
    /// Opens the next tool call. Calls are numbered from zero in this order.
    ToolCall {
        id: String,
        name: String,
    },
    ToolArguments {
        index: usize,
        text: String,
    },
    Finished {
        reason: FinishReason,
        /// Usage in the `OpenAI` format, if the upstream reported any.
        usage: Option<Value>,
    },
    Failed(UpstreamFailure),
}

/// Failure an upstream reported inside a response that began as a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamFailure {
    pub error_type: String,
    pub message: String,
}

impl UpstreamFailure {
    /// Reads `message` and the type or code of an upstream error object.
    pub fn from_error(error: Option<&Value>) -> Self {
        let field = |name: &str| {
            error
                .and_then(|error| error.get(name))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        Self {
            error_type: field("code")
                .or_else(|| field("type").filter(|value| *value != "error"))
                .unwrap_or("upstream_error")
                .to_string(),
            message: field("message")
                .unwrap_or("the upstream reported a failure without a message")
                .to_string(),
        }
    }

    /// Failure for event data that is not JSON. Skipping it would lose output.
    pub fn unreadable_event() -> Self {
        Self {
            error_type: "upstream_error".to_string(),
            message: "the upstream sent an event that cannot be read".to_string(),
        }
    }

    fn status(&self) -> u16 {
        let kind = self.error_type.as_str();
        if ["rate_limit", "usage_limit", "quota"]
            .iter()
            .any(|part| kind.contains(part))
        {
            429
        } else if kind.contains("invalid") || kind == "context_length_exceeded" {
            400
        } else if kind.contains("overloaded") {
            503
        } else {
            502
        }
    }
}

impl From<UpstreamFailure> for ProviderError {
    fn from(failure: UpstreamFailure) -> Self {
        Self::Upstream {
            status: failure.status(),
            error_type: failure.error_type,
            message: failure.message,
        }
    }
}

/// Translates the event data of one upstream format.
pub trait AnswerDecoder: Send + 'static {
    fn decode(&mut self, data: &str) -> Vec<AnswerEvent>;

    /// Returns the usage reported so far, for an answer that fails.
    fn usage(&self) -> Option<Value>;
}

/// Reads [`AnswerEvent`]s up to the end of an answer or its first failure.
struct AnswerReader<D> {
    upstream: ByteStream,
    sse: SseDecoder,
    decoder: D,
    ended: bool,
}

impl<D: AnswerDecoder> AnswerReader<D> {
    fn new(upstream: ByteStream, decoder: D) -> Self {
        Self {
            upstream,
            sse: SseDecoder::default(),
            decoder,
            ended: false,
        }
    }

    /// Returns the next events. The last batch ends with
    /// [`AnswerEvent::Finished`] or is followed by an error.
    async fn next(&mut self) -> Option<(Vec<AnswerEvent>, Option<ProviderError>)> {
        while !self.ended {
            let data = match self.upstream.next().await {
                Some(Ok(bytes)) => self.sse.push(&bytes),
                Some(Err(error)) => {
                    self.ended = true;
                    return Some((Vec::new(), Some(error)));
                }
                None => {
                    self.ended = true;
                    self.sse.finish().into_iter().collect()
                }
            };
            let upstream_ended = self.ended;
            let mut events = Vec::new();
            for event in data.iter().flat_map(|data| self.decoder.decode(data)) {
                match event {
                    AnswerEvent::Failed(failure) => {
                        self.ended = true;
                        return Some((events, Some(failure.into())));
                    }
                    AnswerEvent::Finished { .. } => {
                        self.ended = true;
                        events.push(event);
                        return Some((events, None));
                    }
                    event => events.push(event),
                }
            }
            if upstream_ended {
                return Some((events, Some(incomplete_answer())));
            }
            if !events.is_empty() {
                return Some((events, None));
            }
        }
        None
    }
}

fn incomplete_answer() -> ProviderError {
    ProviderError::Upstream {
        status: 502,
        error_type: "upstream_error".to_string(),
        message: "the upstream ended the stream before the answer was complete".to_string(),
    }
}

/// Converts an upstream event stream into `OpenAI` server-sent events.
///
/// An answer that does not complete ends with the usage so far, an `error`
/// event and then an error of the stream itself, never with `[DONE]`.
pub fn openai_stream<D: AnswerDecoder>(
    upstream: ByteStream,
    decoder: D,
    model: String,
) -> ByteStream {
    let reader = AnswerReader::new(upstream, decoder);
    let writer = ChunkWriter::new(model);
    Box::pin(stream::unfold(
        (reader, writer, None),
        |(mut reader, mut writer, failure)| async move {
            if let Some(error) = failure {
                // Let the HTTP server flush the error event before the failed
                // body makes it drop the connection.
                tokio::task::yield_now().await;
                return Some((Err(error), (reader, writer, None)));
            }
            let (events, failure) = reader.next().await?;
            let mut output = String::new();
            for event in events {
                writer.write(&mut output, event);
            }
            if let Some(error) = &failure {
                if let Some(usage) = reader.decoder.usage() {
                    writer.usage(&mut output, usage);
                }
                push_event(&mut output, &error.body());
            }
            Some((Ok(Bytes::from(output)), (reader, writer, failure)))
        },
    ))
}

/// Collects an upstream event stream into one `OpenAI` chat completion.
pub async fn collect_answer<D: AnswerDecoder>(
    upstream: ByteStream,
    decoder: D,
    model: &str,
) -> Result<Value, ProviderError> {
    let mut reader = AnswerReader::new(upstream, decoder);
    let mut answer = Answer::default();
    while let Some((events, failure)) = reader.next().await {
        for event in events {
            answer.add(event);
        }
        if let Some(error) = failure {
            return Err(error);
        }
    }
    Ok(answer.into_completion(model))
}

fn push_event(output: &mut String, value: &Value) {
    output.push_str("data: ");
    output.push_str(&value.to_string());
    output.push_str("\n\n");
}

const DEFAULT_ID: &str = "chatcmpl-brouter";

struct ChunkWriter {
    id: String,
    created: u64,
    model: String,
    wrote_role: bool,
    tool_calls: usize,
}

impl ChunkWriter {
    fn new(model: String) -> Self {
        Self {
            id: DEFAULT_ID.to_string(),
            created: unix_seconds(),
            model,
            wrote_role: false,
            tool_calls: 0,
        }
    }

    fn write(&mut self, output: &mut String, event: AnswerEvent) {
        if let AnswerEvent::Started { id } = &event {
            self.id.clone_from(id);
        }
        if !self.wrote_role {
            self.wrote_role = true;
            self.delta(output, &json!({"role": "assistant", "content": ""}), None);
        }
        match event {
            AnswerEvent::Started { .. } | AnswerEvent::Failed(_) => {}
            AnswerEvent::Text(text) => self.delta(output, &json!({"content": text}), None),
            AnswerEvent::Refusal(text) => self.delta(output, &json!({"refusal": text}), None),
            AnswerEvent::ToolCall { id, name } => {
                let index = self.tool_calls;
                self.tool_calls += 1;
                self.delta(
                    output,
                    &json!({"tool_calls": [{
                        "index": index,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": ""},
                    }]}),
                    None,
                );
            }
            AnswerEvent::ToolArguments { index, text } => self.delta(
                output,
                &json!({"tool_calls": [{"index": index, "function": {"arguments": text}}]}),
                None,
            ),
            AnswerEvent::Finished { reason, usage } => {
                self.delta(output, &json!({}), Some(reason));
                if let Some(usage) = usage {
                    self.usage(output, usage);
                }
                output.push_str("data: [DONE]\n\n");
            }
        }
    }

    fn usage(&self, output: &mut String, usage: Value) {
        let mut chunk = self.chunk(&json!([]));
        chunk["usage"] = usage;
        push_event(output, &chunk);
    }

    fn delta(&self, output: &mut String, delta: &Value, reason: Option<FinishReason>) {
        let choices = json!([{
            "index": 0,
            "delta": delta,
            "finish_reason": reason.map(FinishReason::as_str),
        }]);
        push_event(output, &self.chunk(&choices));
    }

    fn chunk(&self, choices: &Value) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": choices,
        })
    }
}

/// Complete answer, collected from [`AnswerEvent`]s.
#[derive(Debug, Default)]
pub struct Answer {
    id: Option<String>,
    text: String,
    refusal: String,
    tool_calls: Vec<(String, String, String)>,
    finish: Option<FinishReason>,
    usage: Option<Value>,
}

impl Answer {
    pub fn add(&mut self, event: AnswerEvent) {
        match event {
            AnswerEvent::Started { id } => self.id = Some(id),
            AnswerEvent::Text(text) => self.text.push_str(&text),
            AnswerEvent::Refusal(text) => self.refusal.push_str(&text),
            AnswerEvent::ToolCall { id, name } => self.tool_calls.push((id, name, String::new())),
            AnswerEvent::ToolArguments { index, text } => {
                if let Some((_, _, arguments)) = self.tool_calls.get_mut(index) {
                    arguments.push_str(&text);
                }
            }
            AnswerEvent::Finished { reason, usage } => {
                self.finish = Some(reason);
                self.usage = usage;
            }
            AnswerEvent::Failed(_) => {}
        }
    }

    pub fn into_completion(self, model: &str) -> Value {
        let mut message = Map::new();
        message.insert("role".to_string(), json!("assistant"));
        let has_other_content = !self.tool_calls.is_empty() || !self.refusal.is_empty();
        message.insert(
            "content".to_string(),
            if self.text.is_empty() && has_other_content {
                Value::Null
            } else {
                Value::String(self.text)
            },
        );
        message.insert(
            "refusal".to_string(),
            if self.refusal.is_empty() {
                Value::Null
            } else {
                Value::String(self.refusal)
            },
        );
        if !self.tool_calls.is_empty() {
            let calls = self
                .tool_calls
                .into_iter()
                .map(|(id, name, arguments)| {
                    json!({
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments},
                    })
                })
                .collect();
            message.insert("tool_calls".to_string(), Value::Array(calls));
        }
        let mut completion = json!({
            "id": self.id.unwrap_or_else(|| DEFAULT_ID.to_string()),
            "object": "chat.completion",
            "created": unix_seconds(),
            "model": model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": self.finish.map(FinishReason::as_str),
            }],
        });
        if let Some(usage) = self.usage {
            completion["usage"] = usage;
        }
        completion
    }
}

/// Builds an `OpenAI` usage object. `prompt` includes the cached tokens.
pub fn usage_object(
    prompt: u64,
    completion: u64,
    cached: Option<u64>,
    reasoning: Option<u64>,
) -> Value {
    let mut usage = json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt.saturating_add(completion),
    });
    if let Some(cached) = cached {
        usage["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    if let Some(reasoning) = reasoning {
        usage["completion_tokens_details"] = json!({"reasoning_tokens": reasoning});
    }
    usage
}

/// Puts the body of a non-success upstream response into the `OpenAI` error
/// format. A body that already has it is kept.
pub fn openai_error_body(status: u16, body: Value) -> Value {
    if let Some(error) = body.get("error").filter(|error| error.is_object()) {
        // Anthropic wraps its error object in one of type `error`.
        if body.get("type").and_then(Value::as_str) != Some("error") {
            return body;
        }
        let mut error = error.clone();
        if error.get("code").is_none() {
            error["code"] = json!(status);
        }
        return json!({"error": error});
    }
    let message = match &body {
        Value::String(text) if text.trim().is_empty() => {
            format!("the upstream returned status {status} with an empty body")
        }
        Value::String(text) => text.trim().to_string(),
        body => ["error", "message", "detail"]
            .iter()
            .find_map(|name| body.get(*name).and_then(Value::as_str))
            .map_or_else(|| body.to_string(), ToOwned::to_owned),
    };
    json!({"error": {"message": message, "type": "upstream_error", "code": status}})
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}
