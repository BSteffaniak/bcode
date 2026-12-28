//! One call of a plugin's service, as the host runs it.
use bcode_plugin_sdk::{
    PluginConfigContext, ServiceCancellation, ServiceRequest, TransientProgressLimits,
};

use crate::invocation_callbacks::EventSink;

/// One call of a plugin's service: what it asks, the plugin's settings, and where its events go.
#[derive(Debug, Clone)]
pub struct ServiceCall {
    pub plugin_id: String,
    pub request: ServiceRequest,
    pub config: PluginConfigContext,
    pub progress_limits: TransientProgressLimits,
    pub cancellation: ServiceCancellation,
    pub events: EventSink,
}

impl ServiceCall {
    /// A call without settings whose events nobody receives.
    pub fn new(plugin_id: String, request: ServiceRequest) -> Self {
        Self {
            plugin_id,
            request,
            config: PluginConfigContext {
                config: serde_json::Value::Null,
                redacted_config: serde_json::Value::Null,
                state_root: None,
                durable_state_root: None,
            },
            progress_limits: TransientProgressLimits::default(),
            cancellation: ServiceCancellation::default(),
            events: EventSink::default(),
        }
    }

    /// The call that hosts one extension of `contract`.
    pub fn extension(
        plugin_id: String,
        contract: String,
        progress_limits: TransientProgressLimits,
    ) -> Self {
        let request = ServiceRequest {
            interface_id: contract,
            operation: "extension".to_owned(),
            payload: Vec::new(),
        };
        Self {
            progress_limits,
            ..Self::new(plugin_id, request)
        }
    }
}
