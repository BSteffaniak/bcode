//! The engine's view of the daemon's plugins: [`PluginServices`] over a plugin application.
//!
//! The hosted engine reaches other plugins the way any client does: it lists the services of
//! the daemon's enabled plugins and invokes them through the daemon's normal plugin routing,
//! with its admission and authorization. The provider listing is taken once, when the engine is
//! built, so what an engine collected and what it calls agree for its whole life.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use bcode_plugin_sdk::application::{PluginApplication, PluginServiceSummary};
use bcode_workflow::{PluginCall, PluginCallError, PluginServices};
use serde_json::Value;

use crate::agent::sessions::{Release, ReleaseGuard};

/// [`PluginServices`] over a [`PluginApplication`], such as a client of the daemon.
pub struct ApplicationPluginServices<A> {
    application: A,
    /// Providers by interface, each set in plugin-id order.
    providers: BTreeMap<String, BTreeSet<String>>,
    release: Option<Release>,
}

impl<A> std::fmt::Debug for ApplicationPluginServices<A> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApplicationPluginServices")
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

impl<A> ApplicationPluginServices<A> {
    /// Calls through `application` to the providers in `services`, a listing of the enabled
    /// plugins' services.
    #[must_use]
    pub fn new(application: A, services: Vec<PluginServiceSummary>) -> Self {
        let mut providers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for service in services {
            providers
                .entry(service.interface_id)
                .or_default()
                .insert(service.plugin_id);
        }
        Self {
            application,
            providers,
            release: None,
        }
    }

    /// Call `release` after every call, as [`ApplicationSessions::with_release`] does.
    ///
    /// [`ApplicationSessions::with_release`]: crate::agent::sessions::ApplicationSessions::with_release
    #[must_use]
    pub fn with_release(mut self, release: Release) -> Self {
        self.release = Some(release);
        self
    }

    /// Every plugin in the listing: the enabled plugins that provide any service.
    #[must_use]
    pub fn enabled_plugins(&self) -> BTreeSet<String> {
        self.providers.values().flatten().cloned().collect()
    }

    fn provides(&self, plugin_id: &str, interface_id: &str) -> bool {
        self.providers
            .get(interface_id)
            .is_some_and(|providers| providers.contains(plugin_id))
    }
}

#[async_trait]
impl<A: PluginApplication + Send + Sync> PluginServices for ApplicationPluginServices<A> {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        self.providers
            .get(interface_id)
            .map(|providers| providers.iter().cloned().collect())
            .unwrap_or_default()
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        let _release = ReleaseGuard::new(self.release.clone());
        if !self.provides(&call.plugin_id, &call.interface_id) {
            return Err(PluginCallError::Unavailable(call.plugin_id));
        }
        let payload = serde_json::to_vec(&call.payload)
            .map_err(|error| PluginCallError::Transport(format!("encode request: {error}")))?;
        let invocation = self.application.invoke_plugin_service(
            call.plugin_id,
            call.interface_id,
            call.operation,
            payload,
        );
        let response = tokio::time::timeout(call.timeout, invocation)
            .await
            .map_err(|_| PluginCallError::TimedOut)?
            .map_err(|failure| {
                PluginCallError::Transport(format!("{}: {}", failure.code, failure.message))
            })?;
        if let Some(error) = response.error {
            return Err(PluginCallError::Service {
                code: error.code,
                message: error.message,
            });
        }
        if response.payload.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&response.payload)
            .map_err(|error| PluginCallError::Transport(format!("decode response: {error}")))
    }
}

#[cfg(test)]
mod tests;
