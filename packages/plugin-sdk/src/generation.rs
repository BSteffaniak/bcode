//! Portable structured generation contracts.

use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Bounded renderer-neutral request for one tool-free structured model generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginStructuredGenerationRequest {
    /// Optional source whose model-visible context is captured at submission.
    #[serde(default)]
    pub source_session_id: Option<SessionId>,
    /// Name for the generation session.
    pub session_name: String,
    /// System instructions for the model.
    pub system_prompt: String,
    /// User input for the model.
    pub prompt: String,
    /// Name under which the model is asked for the structured output.
    pub output_name: String,
    /// JSON Schema the output must satisfy.
    pub output_schema: serde_json::Value,
    /// Time allowed for the generation, in milliseconds.
    pub timeout_ms: u64,
    /// Model that answers, as the user writes models: a model profile, an alias, a model of the
    /// configured provider, or `provider/model`. Without it the configured model answers.
    ///
    /// No other model ever answers for a named one. A request that sets this or
    /// [`Self::max_output_tokens`] fails with a [`PluginStructuredGenerationFailure`], takes no
    /// source session, and allows at most [`MAX_GENERATION_TIMEOUT_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Most tokens the model may write, up to [`MAX_GENERATION_OUTPUT_TOKENS`]. Refused as an
    /// invalid request where the provider takes no limit, as with a `ChatGPT` sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// Longest time a request with [generation options](GENERATION_OPTIONS) may take.
pub const MAX_GENERATION_TIMEOUT_MS: u64 = 120_000;
/// Largest output limit of a request, and the limit of one that names a model without it.
pub const MAX_GENERATION_OUTPUT_TOKENS: u32 = 4096;

/// Request fields that hosts learned after the first version of the request.
///
/// A host tells which of them it takes, so that a plugin learns before any work starts that an
/// older host does not.
pub const GENERATION_OPTIONS: [&str; 2] = ["model", "max_output_tokens"];

impl PluginStructuredGenerationRequest {
    /// The [`GENERATION_OPTIONS`] that this request sets.
    #[must_use]
    pub fn options(&self) -> Vec<&'static str> {
        let set = [self.model.is_some(), self.max_output_tokens.is_some()];
        GENERATION_OPTIONS
            .into_iter()
            .zip(set)
            .filter_map(|(option, set)| set.then_some(option))
            .collect()
    }
}

/// Why a structured generation with [generation options](GENERATION_OPTIONS) gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PluginStructuredGenerationFailureKind {
    /// The request itself is not acceptable; no model was asked.
    InvalidRequest,
    /// The model is not there: no such name, no such model, or its provider is not enabled. Also
    /// a name that neither the provider nor the model catalog says anything about.
    ModelUnavailable,
    /// The provider does not let the account use the model.
    Refused,
    /// The model's provider has no usable sign-in.
    NotSignedIn,
    /// The account's usage or rate limit is reached.
    OutOfUsage,
    /// The model does not guarantee structured output.
    StructuredOutputUnsupported,
    /// The time ran out.
    TimedOut,
    /// The caller cancelled the generation.
    Cancelled,
    /// The model answered, but not with what the schema asks for, or the output limit cut the
    /// answer off.
    InvalidOutput,
    /// Anything else, such as a network failure. Also what a newer host's unknown kind reads as.
    #[serde(other)]
    Failed,
}

/// A structured generation that gave no answer: what a plugin can act on, and what to tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStructuredGenerationFailure {
    /// What went wrong.
    pub kind: PluginStructuredGenerationFailureKind,
    /// Secret-safe explanation for people.
    pub message: String,
}

impl PluginStructuredGenerationFailure {
    /// A failure of `kind`, explained by `message`.
    #[must_use]
    pub fn new(kind: PluginStructuredGenerationFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PluginStructuredGenerationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PluginStructuredGenerationFailure {}

/// Structured output and optional host-verified source provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStructuredGenerationResult {
    /// Model-produced schema-validated output.
    pub output: serde_json::Value,
    /// Captured by the host, never supplied by the model.
    pub source: Option<bcode_session_models::SessionDerivationSourceSnapshot>,
    /// What answered and what it used. An older host does not tell it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<PluginStructuredGenerationUsage>,
}

/// The model that answered, and what the answer used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStructuredGenerationUsage {
    /// Provider plugin that served the model.
    pub provider_plugin_id: String,
    /// Model that answered.
    pub model_id: String,
    /// Tokens the model read, when its provider reports them.
    #[serde(default)]
    pub input_tokens: Option<u32>,
    /// Tokens the model wrote, when its provider reports them.
    #[serde(default)]
    pub output_tokens: Option<u32>,
    /// Estimated cost, when the model's price is known.
    #[serde(default)]
    pub cost: Option<PluginStructuredGenerationCost>,
}

/// An estimated amount of money.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStructuredGenerationCost {
    /// ISO 4217 currency code.
    pub currency: String,
    /// Millionths of `currency`.
    pub micros: u64,
}

/// Observation and cancellation handle for a structured generation operation.
/// Dropping or hiding a view does not request cancellation.
#[derive(Debug, Clone, Default)]
pub struct PluginStructuredGenerationControl {
    session: Arc<std::sync::Mutex<Option<SessionId>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl PluginStructuredGenerationControl {
    /// Return the generation session once the host has prepared it.
    #[allow(clippy::must_use_candidate)] // Option already carries must-use semantics.
    pub fn session_id(&self) -> Option<SessionId> {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Publish the host-owned session identity for semantic session-view observation.
    pub fn set_session_id(&self, session_id: SessionId) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id);
    }

    /// Request cancellation, including while the session is still being prepared.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether cancellation has been requested. This is not terminal acknowledgement.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> serde_json::Value {
        serde_json::json!({
            "source_session_id": null,
            "session_name": "judge",
            "system_prompt": "Answer.",
            "prompt": "Which?",
            "output_name": "choice",
            "output_schema": {"type": "object"},
            "timeout_ms": 1000,
        })
    }

    #[test]
    fn a_request_without_options_is_the_one_that_older_hosts_and_plugins_know() {
        let decoded: PluginStructuredGenerationRequest = serde_json::from_value(request()).unwrap();
        assert_eq!(decoded.options(), [] as [&str; 0]);
        assert_eq!(serde_json::to_value(&decoded).unwrap(), request());
        let named = PluginStructuredGenerationRequest {
            model: Some("haiku".to_owned()),
            max_output_tokens: Some(200),
            ..decoded
        };
        assert_eq!(named.options(), GENERATION_OPTIONS);
    }

    #[test]
    fn a_result_of_an_older_host_has_no_usage() {
        let decoded: PluginStructuredGenerationResult =
            serde_json::from_str(r#"{"output": {}, "source": null}"#).unwrap();
        assert_eq!(decoded.usage, None);
    }

    #[test]
    fn a_failure_kind_that_a_newer_host_adds_reads_as_a_general_failure() {
        let decoded: PluginStructuredGenerationFailure =
            serde_json::from_str(r#"{"kind": "on_strike", "message": "no"}"#).unwrap();
        assert_eq!(decoded.kind, PluginStructuredGenerationFailureKind::Failed);
    }
}
