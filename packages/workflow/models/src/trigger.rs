//! Trigger bindings, events, webhook deliveries and trigger health.
//!
//! A trigger produces events for a binding. Each event becomes a submission whose idempotency
//! key is derived from the binding and the event, and the binding's cursor advances in the same
//! transaction as the admission. The types here are the portable half of that contract: what
//! hosts pass in (config-supplied bindings, webhook deliveries) and what they read back
//! (trigger status).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Diagnostic, IdempotencyKey, Lease, OwnerId, RunId, Timestamp, TriggerBinding};

/// The separator between a binding's workflow and its name in a [`BindingId`].
pub const BINDING_SEPARATOR: char = '#';

/// The stable identity of a trigger binding: `<workflow>#<binding name>`.
///
/// `<workflow>` is the catalog name the binding starts (a definition name, or
/// `<package>/<export>`), never a file path, so the identity and the binding's durable cursor
/// survive moving files or deploying bcode elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BindingId(String);

impl BindingId {
    /// The identity of binding `binding` on `workflow`.
    #[must_use]
    pub fn new(workflow: &str, binding: &str) -> Self {
        Self(format!("{workflow}{BINDING_SEPARATOR}{binding}"))
    }

    /// Parse a rendered identity. `None` unless it holds the separator with text on both sides.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let (workflow, binding) = value.rsplit_once(BINDING_SEPARATOR)?;
        (!workflow.is_empty() && !binding.is_empty()).then(|| Self(value.to_owned()))
    }

    /// The rendered identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The workflow the binding starts.
    #[must_use]
    pub fn workflow(&self) -> &str {
        self.0
            .rsplit_once(BINDING_SEPARATOR)
            .map_or(self.0.as_str(), |(workflow, _)| workflow)
    }

    /// The binding's name within its workflow.
    #[must_use]
    pub fn binding(&self) -> &str {
        self.0
            .rsplit_once(BINDING_SEPARATOR)
            .map_or("", |(_, binding)| binding)
    }

    /// The idempotency key of the submission for `event_id`: `trigger/<binding id>/<event_id>`.
    #[must_use]
    pub fn idempotency_key(&self, event_id: &str) -> IdempotencyKey {
        IdempotencyKey::new(format!("trigger/{}/{event_id}", self.0))
    }
}

impl fmt::Display for BindingId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A binding supplied by configuration rather than declared in a definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfiguredBinding {
    /// The catalog name of the workflow the binding starts.
    pub workflow: String,
    /// The binding. Its name must not collide with the workflow's own bindings.
    #[serde(flatten)]
    pub binding: TriggerBinding,
}

/// One event a trigger produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerEvent {
    /// Stable identity of the event within its binding. Producing the same event again, after a
    /// crash or from another daemon, must yield the same identity.
    pub event_id: String,
    /// The binding's cursor once this event is admitted.
    pub cursor_after: Value,
    /// What happened. Input mappings read it as `event`.
    #[serde(default)]
    pub payload: Value,
}

impl TriggerEvent {
    /// An event with an identity, a cursor and a payload.
    #[must_use]
    pub fn new(event_id: impl Into<String>, cursor_after: Value, payload: Value) -> Self {
        Self {
            event_id: event_id.into(),
            cursor_after,
            payload,
        }
    }
}

/// An HTTP delivery for a `signal` binding, as a host's webhook listener maps it.
///
/// Hosts verify the delivery's token themselves and record the result; the engine never sees
/// the token.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebhookDelivery {
    /// The sender's delivery identity (such as `X-GitHub-Delivery`), used as the event
    /// identity. Without one the event identity is the delivery's content hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    /// The request's content type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// The forwarded subset of request headers, with lowercase names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// The body: parsed JSON, or a string for other content.
    #[serde(default)]
    pub body: Value,
    /// Whether the host verified the request's token for this binding.
    #[serde(default)]
    pub token_verified: bool,
}

/// What happened to one event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerEventOutcome {
    /// A new run was admitted.
    Admitted {
        /// The run.
        run_id: RunId,
    },
    /// The event had been admitted before; its run is returned.
    Existing {
        /// The run.
        run_id: RunId,
    },
    /// The event was consumed without a run: its input mapping failed or the run input did not
    /// match the workflow's schema.
    Rejected {
        /// Why.
        reason: String,
    },
}

impl TriggerEventOutcome {
    /// The event's run, unless it was rejected.
    #[must_use]
    pub const fn run_id(&self) -> Option<&RunId> {
        match self {
            Self::Admitted { run_id } | Self::Existing { run_id } => Some(run_id),
            Self::Rejected { .. } => None,
        }
    }
}

/// The last event a binding handled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerEventSummary {
    /// The event's identity.
    pub event_id: String,
    /// When it was handled.
    pub at: Timestamp,
    /// What happened.
    pub outcome: TriggerEventOutcome,
}

/// The health of one binding on one engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TriggerHealth {
    /// Known but not started yet.
    Pending,
    /// This engine holds the binding and its trigger is running.
    Running,
    /// Another engine holds the binding.
    Standby {
        /// The holder, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<OwnerId>,
    },
    /// The trigger failed and restarts at `retry_at`.
    Backoff {
        /// Consecutive failures.
        attempt: u32,
        /// When it restarts.
        retry_at: Timestamp,
        /// The last failure.
        error: String,
    },
    /// The binding cannot start until its definition or configuration changes.
    Failed {
        /// Why.
        error: String,
    },
    /// The trigger finished on its own and produces no more events.
    Finished,
}

/// A binding's status on one engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerStatus {
    /// The binding.
    pub binding: BindingId,
    /// The trigger kind.
    pub kind: String,
    /// Health on this engine.
    pub health: TriggerHealth,
    /// The binding's lease, when this engine holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    /// The durable cursor, as of the last status refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Value>,
    /// The last event this engine handled for the binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<TriggerEventSummary>,
    /// Restarts after failures since the binding was last healthy.
    #[serde(default)]
    pub restarts: u32,
    /// Problems with the binding found when it was registered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}
