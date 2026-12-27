#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Telemetry data models for brouter.

use brouter_provider_models::ModelId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Telemetry for one provider attempt: the request itself, or the question to a judge
/// about its route.
///
/// A request that is judged or falls back to other models can produce several of these.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageEvent {
    pub timestamp_ms: u64,
    pub session_id: Option<String>,
    /// Model used for this attempt. On a fallback, this differs from the
    /// routing decision's selected model.
    pub selected_model: ModelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Model name sent to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// Service tier sent to the provider; `None` if none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// Reasoning effort sent to the provider; `None` if none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Resource pools that the attempt used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_pools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<ModelId>,
    /// Whether the LLM judge overrode the deterministic top pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_overridden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routing_reasons: Vec<String>,
    /// Whether this attempt used a model other than the routing decision's
    /// selected model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_used: Option<bool>,
    /// Router's cost estimate in US dollars for the attempted model, not the
    /// billed cost. An unknown price counts as zero.
    pub estimated_cost: f64,
    /// Time taken by the provider call. For streaming requests, this does not
    /// include consuming the stream.
    pub latency_ms: Option<u64>,
    /// HTTP status of the provider response; `None` if the provider call
    /// returned an error instead.
    pub status_code: Option<u16>,
    /// Error from a failed provider call, which for non-streaming requests
    /// includes an unreadable answer. An unsuccessful status alone leaves it
    /// `None`.
    pub provider_error: Option<String>,
    /// Provider-reported input tokens. The server leaves this `None` for
    /// streaming attempts and failed provider calls.
    pub prompt_tokens: Option<u64>,
    /// Provider-reported output tokens. The server leaves this `None` for
    /// streaming attempts and failed provider calls.
    pub completion_tokens: Option<u64>,
    /// Provider-reported total, or else the sum of prompt and completion tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// Context size in tokens. For a non-streaming response in a session, this
    /// is normally the largest size tracked for that session; otherwise it
    /// comes from the provider's usage or brouter's estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// `provider_usage` or `brouter_estimate`: where this attempt's context
    /// figure came from, ignoring any larger size tracked for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_source: Option<String>,
    /// Whether the provider call returned a response with a successful HTTP
    /// status, not an error.
    pub success: bool,
}

/// Structured routing event captured during request handling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingEvent {
    pub timestamp_ms: u64,
    /// Identifier of this event. The `SQLite` telemetry store rejects duplicates.
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Identifier shared by the events of one request.
    pub request_id: String,
    pub kind: RoutingEventKind,
    /// The `brouter_client` value from the request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Event details; their shape depends on what produced the event.
    #[serde(default)]
    pub payload: Value,
}

/// Routing event kind.
///
/// The brouter server currently emits only `RouteDecision`, `JudgeInvocation`,
/// `ProviderAttempt` and `UserPreferenceApplied`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RoutingEventKind {
    RouteDecision,
    /// One attempt to ask an LLM judge about a route, with its estimated cost.
    JudgeInvocation,
    ControlsApplied,
    /// A provider call, including a fallback, or the token usage observed at
    /// the end of a stream.
    ProviderAttempt,
    FallbackAttempt,
    DynamicPolicyAdjustment,
    UserPreferenceApplied,
    IntrospectionRefresh,
    /// A kind that this version does not know, as of an event that a newer one recorded.
    #[serde(other)]
    Unknown,
}

impl RoutingEventKind {
    /// Returns this event kind as a stable `snake_case` name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RouteDecision => "route_decision",
            Self::JudgeInvocation => "judge_invocation",
            Self::ControlsApplied => "controls_applied",
            Self::ProviderAttempt => "provider_attempt",
            Self::FallbackAttempt => "fallback_attempt",
            Self::DynamicPolicyAdjustment => "dynamic_policy_adjustment",
            Self::UserPreferenceApplied => "user_preference_applied",
            Self::IntrospectionRefresh => "introspection_refresh",
            Self::Unknown => "unknown",
        }
    }

    /// Returns the event kind with a name from [`Self::as_str`], or [`Self::Unknown`].
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "route_decision" => Self::RouteDecision,
            "judge_invocation" => Self::JudgeInvocation,
            "controls_applied" => Self::ControlsApplied,
            "provider_attempt" => Self::ProviderAttempt,
            "fallback_attempt" => Self::FallbackAttempt,
            "dynamic_policy_adjustment" => Self::DynamicPolicyAdjustment,
            "user_preference_applied" => Self::UserPreferenceApplied,
            "introspection_refresh" => Self::IntrospectionRefresh,
            _ => Self::Unknown,
        }
    }
}

/// Summary of routing events recorded for one brouter client session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub first_timestamp_ms: u64,
    pub last_timestamp_ms: u64,
    /// Number of routing events; usage events are not counted.
    pub event_count: u64,
    /// Number of distinct [`RoutingEvent::request_id`] values.
    pub request_count: u64,
}
