//! Plugin contributions: step kinds, trigger kinds and script runtimes from enabled plugins.
//!
//! Plugins extend the engine through the versioned service interfaces in
//! [`bcode_workflow_models::contract`]. The engine never links a plugin's step or trigger code:
//! [`PluginStepKind`] and [`PluginTriggerKind`] implement [`TaskKind`](crate::TaskKind) and
//! [`TriggerKind`](crate::TriggerKind) by forwarding typed requests through
//! [`PluginServices`], which the host implements over its plugin runtime. Script runtimes are
//! the exception: a script calls back into the engine on every `wf.*` call, so the runtime
//! runs in the host process. The plugin's runtime service makes it discoverable and
//! disableable, and the host passes the runtimes linked into its build as
//! [`LinkedRuntime`]s.
//!
//! [`collect_contributions`] is the one entry point: it asks every enabled provider of each
//! interface what it contributes and returns the engine's task registry, script runtimes and
//! trigger kinds, with a diagnostic for everything it skipped.

mod collect;
mod runtime;
mod step;
mod trigger;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::contract::TypedServiceEndpoint;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

pub use self::collect::{
    ContributionOptions, LinkedRuntime, WorkflowContributions, collect_contributions,
};
pub use self::runtime::{DisabledRuntime, RUNTIME_DISABLED, runtime_description};
pub use self::step::PluginStepKind;
pub use self::trigger::PluginTriggerKind;

/// One service call to one plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCall {
    /// The plugin.
    pub plugin_id: String,
    /// The interface, such as `workflow-step/v1`.
    pub interface_id: String,
    /// The operation.
    pub operation: String,
    /// The JSON request payload.
    pub payload: Value,
    /// Longest the call may take.
    pub timeout: Duration,
}

/// Why a plugin service call failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PluginCallError {
    /// The plugin is not loaded, not enabled, or does not provide the interface.
    #[error("plugin {0} is not available")]
    Unavailable(String),
    /// The call did not finish within its timeout.
    #[error("the plugin call timed out")]
    TimedOut,
    /// The plugin answered with a service error.
    #[error("{code}: {message}")]
    Service {
        /// The plugin's error code.
        code: String,
        /// The plugin's message.
        message: String,
    },
    /// The request or response could not be encoded or decoded, or the transport failed.
    #[error("{0}")]
    Transport(String),
}

/// The host's plugin runtime, as the engine sees it: who provides an interface, and a way to
/// call them.
///
/// Implementations route calls through the host's normal plugin service invocation, with its
/// admission, authorization and cancellation, and must only list loaded, enabled plugins.
#[async_trait]
pub trait PluginServices: Send + Sync + std::fmt::Debug {
    /// The enabled plugins providing `interface_id`, in plugin-id order.
    fn providers(&self, interface_id: &str) -> Vec<String>;

    /// Make one call and return the plugin's JSON response.
    ///
    /// # Errors
    ///
    /// * [`PluginCallError`] for an unavailable plugin, a timeout, a service error or a
    ///   transport failure.
    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError>;
}

/// Call `E` on `plugin_id` with its generated request and response.
///
/// The request crosses as JSON, which the host bridges to the contract's checked frame
/// through the schema the provider declares, and the response comes back as JSON.
async fn call_endpoint<E>(
    services: &Arc<dyn PluginServices>,
    plugin_id: &str,
    request: &E::Request,
    timeout: Duration,
) -> Result<E::Response, PluginCallError>
where
    E: TypedServiceEndpoint,
{
    call_typed(
        services,
        plugin_id,
        E::INTERFACE_ID.as_str(),
        E::OPERATION.as_str(),
        request,
        timeout,
    )
    .await
}

/// Call `operation` on `plugin_id`'s `interface_id` with a typed request and response.
async fn call_typed<Q: Serialize + Sync, R: DeserializeOwned>(
    services: &Arc<dyn PluginServices>,
    plugin_id: &str,
    interface_id: &str,
    operation: &str,
    request: &Q,
    timeout: Duration,
) -> Result<R, PluginCallError> {
    let payload = serde_json::to_value(request)
        .map_err(|error| PluginCallError::Transport(format!("encode request: {error}")))?;
    let response = services
        .call(PluginCall {
            plugin_id: plugin_id.to_owned(),
            interface_id: interface_id.to_owned(),
            operation: operation.to_owned(),
            payload,
            timeout,
        })
        .await?;
    serde_json::from_value(response)
        .map_err(|error| PluginCallError::Transport(format!("decode response: {error}")))
}

#[cfg(test)]
mod tests;
