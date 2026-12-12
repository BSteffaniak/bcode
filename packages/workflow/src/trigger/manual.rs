//! The `manual` trigger: a marker for workflows launched by people and agents.
//!
//! A `manual` binding produces no events. It documents that the workflow is meant to be
//! launched by hand (`/workflows`, `bcode workflows run`, agent tools) and validates like any
//! other binding.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{BoundTrigger, TriggerError, TriggerHandle, TriggerKind, TriggerSink};

/// The `manual` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct ManualTrigger;

#[async_trait]
impl TriggerKind for ManualTrigger {
    fn kind(&self) -> &'static str {
        "manual"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        })
    }

    fn is_passive(&self) -> bool {
        true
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
