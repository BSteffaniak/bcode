#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! OpenAI-compatible API models used at the brouter HTTP boundary.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical brouter reasoning effort scale.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Request no provider-level extended thinking.
    ///
    /// Upstreams are sent no effort, so their default applies.
    #[serde(alias = "off")]
    None,
    /// Minimal provider-level thinking.
    Minimal,
    /// Low provider-level thinking.
    Low,
    /// Medium provider-level thinking.
    Medium,
    /// High provider-level thinking.
    High,
    /// Maximum provider-level thinking.
    ///
    /// OpenAI-compatible and Codex upstreams are sent `high` instead.
    #[serde(alias = "xhigh")]
    Max,
}

impl ReasoningEffort {
    /// Returns true when provider-level extended thinking should be disabled.
    #[must_use]
    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }
}

/// Chat completion request compatible with the `OpenAI` chat completions API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatCompletionRequest {
    /// Configured model id, or a routing selector such as `brouter/auto`,
    /// `group:<name>`, or `profile:<name>`. An unknown group is an error, but an
    /// unknown profile name is ignored.
    pub model: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    /// The Anthropic adapter drops it when it enables extended thinking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// The Anthropic adapter defaults to the known output limit of the model.
    /// The Codex adapter leaves a limit out and logs a warning, as its backend
    /// accepts none. `max_completion_tokens`, which is kept in `extra`, has the
    /// same meaning and precedence over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// When `None`, brouter's server may set it from its routing decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// The Anthropic and Codex adapters reject tools other than functions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    /// The Anthropic and Codex adapters support `auto`, `none`, `required` and
    /// the choice of one function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    /// The Anthropic adapter supports `json_schema` but rejects `json_object`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    /// Free-form request metadata, from which brouter reads routing hints and
    /// session identifiers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
    /// Top-level fields without a dedicated field here. They are forwarded to
    /// OpenAI-compatible upstreams unless the provider is configured to omit
    /// them. The Anthropic and Codex adapters translate the ones they know,
    /// reject some others that would change the answer, and drop the rest.
    /// brouter's server sets a missing `service_tier` if its routing decision
    /// has one, and may replace a given one with `standard` when a resource pool
    /// runs low.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ChatCompletionRequest {
    /// Returns true when the request asks for a streaming response.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    /// Returns the limit of output tokens: `max_completion_tokens` if it is a whole
    /// number, else `max_tokens`. A number beyond `u32` counts as the largest one.
    #[must_use]
    pub fn output_token_limit(&self) -> Option<u32> {
        self.extra
            .get("max_completion_tokens")
            .and_then(Value::as_u64)
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX))
            .or(self.max_tokens)
    }
}

/// A single chat message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    /// The Anthropic and Codex adapters support `system`, `developer`, `user`,
    /// `assistant` and `tool`, and reject other roles. They send `system` and
    /// `developer` messages as instructions ahead of the conversation.
    pub role: String,
    /// A message without it, as an assistant turn that only calls tools, is read like one with
    /// `null`.
    #[serde(default)]
    pub content: MessageContent,
    /// Not forwarded by the Anthropic and Codex adapters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<Value>>,
    /// The Anthropic and Codex adapters reject a `tool` message without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Provider-specific fields that aren't part of the canonical schema
    /// (e.g. `DeepSeek`'s `reasoning_content` on assistant turns). Captured here
    /// so they round-trip through brouter to OpenAI-compatible upstreams
    /// unchanged; the Anthropic and Codex adapters forward only an assistant's
    /// `refusal`, as text, and reject its `function_call` and `audio`.
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// OpenAI-compatible chat message content.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    /// Array of raw content-part objects, such as text or image parts.
    ///
    /// The Anthropic and Codex adapters support parts such as text and images,
    /// and reject those they cannot translate. The Anthropic one also takes that
    /// API's own `image` and `document` blocks and `cache_control` markers.
    Parts(Vec<Value>),
    /// `null` or left out, as on assistant turns that only call tools.
    #[default]
    Null,
}

impl MessageContent {
    /// Converts message content into plain text.
    ///
    /// Only parts of type `text` are kept from [`Self::Parts`], joined with
    /// newlines. [`Self::Null`] yields an empty string.
    #[must_use]
    pub fn as_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(extract_text_part)
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Null => String::new(),
        }
    }
}

fn extract_text_part(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some("text") => object
            .get("text")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}

/// OpenAI-compatible embeddings request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbeddingsRequest {
    /// Configured embedding model id, or `auto` / `brouter/auto` to use the
    /// first configured model with the embeddings capability.
    pub model: String,
    /// Raw input to embed, such as a string or an array; not validated here.
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
    /// Fields without a dedicated field here, kept so they reach the upstream.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Response returned by `/v1/models`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelListResponse {
    pub object: String,
    pub data: Vec<ModelObject>,
}

impl ModelListResponse {
    /// Creates a model list response with an empty `object` name; use
    /// [`Self::model_list`] for the OpenAI-compatible `"list"`.
    #[must_use]
    pub const fn new(data: Vec<ModelObject>) -> Self {
        Self {
            object: String::new(),
            data,
        }
    }

    /// Creates a model list response with the OpenAI-compatible object name.
    #[must_use]
    pub fn model_list(data: Vec<ModelObject>) -> Self {
        Self {
            object: "list".to_string(),
            data,
        }
    }
}

/// OpenAI-compatible model descriptor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelObject {
    pub id: String,
    pub object: String,
    /// Creation time as a Unix timestamp; [`Self::new`] sets it to `0`.
    pub created: u64,
    pub owned_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_provider: Option<ModelTopProvider>,
}

impl ModelObject {
    /// Creates a model object with OpenAI-compatible defaults.
    #[must_use]
    pub fn new(id: impl Into<String>, owned_by: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            object: "model".to_string(),
            created: 0,
            owned_by: owned_by.into(),
            context_length: None,
            top_provider: None,
        }
    }

    /// Adds OpenRouter-compatible context metadata.
    ///
    /// Any existing `top_provider` is replaced, clearing its
    /// `max_completion_tokens`.
    #[must_use]
    pub const fn with_context_length(mut self, context_length: u32) -> Self {
        self.context_length = Some(context_length);
        self.top_provider = Some(ModelTopProvider::context_length(context_length));
        self
    }
}

/// OpenRouter-compatible top-provider model metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelTopProvider {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
}

impl ModelTopProvider {
    /// Creates top-provider metadata with context length.
    #[must_use]
    pub const fn context_length(context_length: u32) -> Self {
        Self {
            context_length: Some(context_length),
            max_completion_tokens: None,
        }
    }
}

/// OpenAI-compatible error response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorResponse {
    pub error: ErrorObject,
}

impl ErrorResponse {
    /// Creates an error response.
    #[must_use]
    pub fn new(message: impl Into<String>, error_type: impl Into<String>, code: u16) -> Self {
        Self {
            error: ErrorObject {
                message: message.into(),
                error_type: error_type.into(),
                code,
            },
        }
    }
}

/// OpenAI-compatible error object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorObject {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    /// HTTP status code of the error.
    pub code: u16,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_newer_output_limit_has_precedence() {
        for (limits, expected) in [
            (json!({}), None),
            (json!({"max_tokens": 7}), Some(7)),
            (json!({"max_completion_tokens": 9}), Some(9)),
            (
                json!({"max_tokens": 7, "max_completion_tokens": 9}),
                Some(9),
            ),
            (
                json!({"max_tokens": 7, "max_completion_tokens": null}),
                Some(7),
            ),
            (
                json!({"max_completion_tokens": 5_000_000_000_u64}),
                Some(u32::MAX),
            ),
        ] {
            let mut request = json!({"model": "brouter/auto", "messages": []});
            for (name, value) in limits.as_object().expect("limits are an object") {
                request[name] = value.clone();
            }
            let request: ChatCompletionRequest =
                serde_json::from_value(request).expect("request should deserialize");
            assert_eq!(request.output_token_limit(), expected, "{limits}");
        }
    }

    #[test]
    fn reasoning_effort_accepts_canonical_aliases() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "brouter/auto",
            "messages": [],
            "reasoning_effort": "off"
        }))
        .expect("request should deserialize");
        assert_eq!(request.reasoning_effort, Some(ReasoningEffort::None));

        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "brouter/auto",
            "messages": [],
            "reasoning_effort": "xhigh"
        }))
        .expect("request should deserialize");
        assert_eq!(request.reasoning_effort, Some(ReasoningEffort::Max));
    }

    #[test]
    fn preserves_unknown_chat_request_fields() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "brouter/auto",
            "messages": [],
            "parallel_tool_calls": false
        }))
        .expect("request should deserialize");

        assert_eq!(
            request.extra.get("parallel_tool_calls"),
            Some(&json!(false))
        );
        let serialized = serde_json::to_value(request).expect("request should serialize");
        assert_eq!(serialized["parallel_tool_calls"], json!(false));
    }

    #[test]
    fn a_message_may_leave_out_its_content() {
        let call = json!({"id": "c", "type": "function", "function": {"name": "f"}});
        let mut message = json!({"role": "assistant", "tool_calls": [call]});
        let left_out: ChatMessage =
            serde_json::from_value(message.clone()).expect("message should deserialize");
        message["content"] = json!(null);
        let null: ChatMessage =
            serde_json::from_value(message.clone()).expect("message should deserialize");

        assert_eq!(left_out.content, MessageContent::Null);
        assert_eq!(left_out, null);
        assert_eq!(
            serde_json::to_value(left_out).expect("message should serialize"),
            message
        );
    }

    #[test]
    fn preserves_unknown_chat_message_fields() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "brouter/auto",
            "messages": [{
                "role": "assistant",
                "content": "hi",
                "reasoning_content": "because"
            }]
        }))
        .expect("request should deserialize");

        let assistant = &request.messages[0];
        assert_eq!(
            assistant.extra.get("reasoning_content"),
            Some(&json!("because"))
        );
        let serialized = serde_json::to_value(&request).expect("request should serialize");
        assert_eq!(
            serialized["messages"][0]["reasoning_content"],
            json!("because")
        );
    }
}
