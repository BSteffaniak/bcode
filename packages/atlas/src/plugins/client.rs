//! The plugin host over the daemon client.
//!
//! Providers are the enabled daemon plugins whose manifests declare
//! [`ATLAS_PLUGIN_INTERFACE_ID`]. They and their change notifications are pushed through one
//! plugin notification subscription on a dedicated multiplexed subscription connection; calls
//! use the ordinary public plugin service invocation, without workspace capabilities.

use bcode_atlas_models::plugin::ATLAS_PLUGIN_INTERFACE_ID;
use bcode_client::BcodeClient;
use bcode_session_models::{
    SessionSubscriptionBudgets, SessionSubscriptionPayload, SessionSubscriptionTarget,
};
use futures::StreamExt as _;

use super::host::{AtlasPluginHost, PluginCallError, PluginNotifications};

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
    async fn subscribe(&self) -> Result<PluginNotifications, PluginCallError> {
        let subscriptions = self
            .client
            .open_session_subscriptions(SessionSubscriptionBudgets {
                plugins: 1,
                ..SessionSubscriptionBudgets::default()
            })
            .await
            .map_err(|error| host_error(&error))?;
        let subscription = subscriptions
            .subscribe(SessionSubscriptionTarget::PluginNotifications {
                interface_id: ATLAS_PLUGIN_INTERFACE_ID.to_owned(),
            })
            .await
            .map_err(|error| host_error(&error))?;
        // The stream owns the connection: dropping it closes both.
        let stream = futures::stream::unfold(
            (subscriptions, subscription),
            |(subscriptions, mut subscription)| async move {
                loop {
                    match subscription.recv().await.map(|delivery| delivery.payload) {
                        Some(SessionSubscriptionPayload::PluginNotifications { snapshot }) => {
                            return Some((snapshot, (subscriptions, subscription)));
                        }
                        Some(
                            SessionSubscriptionPayload::Activity { .. }
                            | SessionSubscriptionPayload::Window { .. },
                        ) => {}
                        Some(SessionSubscriptionPayload::Ended { .. }) | None => return None,
                    }
                }
            },
        );
        Ok(stream.boxed())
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
