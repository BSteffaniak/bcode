//! The `signal` trigger: named events pushed from outside.
//!
//! A `signal` binding produces nothing on its own. Events reach it through
//! [`Engine::emit_trigger_event`](crate::Engine::emit_trigger_event), which the
//! `bcode workflows signal <name>` command calls, and, when the binding opts in, through
//! [`Engine::emit_webhook`](crate::Engine::emit_webhook), which a host's webhook listener calls
//! with a [`WebhookDelivery`](bcode_workflow_models::WebhookDelivery).
//!
//! Configuration:
//!
//! * `name`: the signal name events are emitted under; defaults to the binding's name. Several
//!   bindings may share a name, and an event emitted under it reaches each of them.
//! * `webhook`: accept webhook deliveries (default `false`).
//! * `require_verified_token`: refuse webhook deliveries whose token the host did not verify
//!   (default `true`).

use async_trait::async_trait;
use bcode_workflow_models::TriggerBinding;
use serde_json::{Value, json};

use super::{
    BoundTrigger, Ingress, TriggerError, TriggerHandle, TriggerKind, TriggerSink, WebhookPolicy,
};

/// The `signal` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct SignalTrigger;

#[async_trait]
impl TriggerKind for SignalTrigger {
    fn kind(&self) -> &'static str {
        "signal"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "name": {"type": "string", "minLength": 1, "pattern": "^[^\\s#]+$"},
                "webhook": {"type": "boolean"},
                "require_verified_token": {"type": "boolean"}
            }
        })
    }

    fn is_passive(&self) -> bool {
        true
    }

    fn ingress(&self, binding: &TriggerBinding) -> Option<Ingress> {
        let config = &binding.config;
        let name = config
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| binding.binding_name())
            .to_owned();
        let webhook = config
            .get("webhook")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| WebhookPolicy {
                require_verified_token: config
                    .get("require_verified_token")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            });
        Some(Ingress { name, webhook })
    }

    async fn start(
        &self,
        _binding: &BoundTrigger,
        _cursor: Option<Value>,
        _sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        Ok(TriggerHandle::idle())
    }
}
