//! The plugin host over the daemon client.
//!
//! Providers are the enabled daemon plugins whose manifests declare
//! [`ATLAS_PLUGIN_INTERFACE_ID`]; calls use the ordinary public plugin service invocation,
//! without workspace capabilities. A disabled plugin is not listed, so its contributions are
//! removed at the next discovery.

use bcode_atlas_models::plugin::ATLAS_PLUGIN_INTERFACE_ID;
use bcode_client::BcodeClient;

use super::host::{AtlasPluginHost, PluginCallError};

/// [`AtlasPluginHost`] over a [`BcodeClient`].
#[derive(Debug, Clone)]
pub struct ClientPluginHost {
    client: BcodeClient,
}

impl ClientPluginHost {
    /// A host over `client`.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self { client }
    }
}

fn host_error(error: &bcode_client::ClientError) -> PluginCallError {
    PluginCallError::Host {
        code: "client".into(),
        message: error.to_string(),
    }
}

impl AtlasPluginHost for ClientPluginHost {
    async fn providers(&self) -> Result<Vec<String>, PluginCallError> {
        let services = self
            .client
            .plugin_services()
            .await
            .map_err(|error| host_error(&error))?;
        let mut plugins: Vec<String> = services
            .into_iter()
            .filter(|service| service.interface_id == ATLAS_PLUGIN_INTERFACE_ID)
            .map(|service| service.plugin_id)
            .collect();
        plugins.sort();
        plugins.dedup();
        Ok(plugins)
    }

    async fn call(
        &self,
        plugin: String,
        operation: &'static str,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, PluginCallError> {
        let response = self
            .client
            .invoke_plugin_service(
                plugin,
                ATLAS_PLUGIN_INTERFACE_ID.to_owned(),
                operation.to_owned(),
                payload,
            )
            .await
            .map_err(|error| host_error(&error))?;
        match response.error {
            Some(error) => Err(PluginCallError::Service {
                code: error.code,
                message: error.message,
            }),
            None => Ok(response.payload),
        }
    }
}
