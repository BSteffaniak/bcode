//! The daemon's controllers of pending exchanges that have no durable record.
//!
//! The plugin that asked interprets the input, in the daemon. This host only says which exchanges
//! its user can answer, and passes input and snapshots on.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use bcode_client::{BcodeClient, InteractionControllerConsumer};
use bcode_plugin_sdk::{
    interaction::{PluginInteractionAdapterCapability, select_interaction_adapter},
    interaction_application::{
        INTERACTION_CONTROLLER_VERSION, InteractionControllerError, InteractionControllerInput,
        InteractionControllerSnapshot,
    },
};
use bcode_session_models::ToolExchangeRequest;
use bcode_tool::InteractionInput;

/// The adapter of a loaded plugin with which the user of `client` answers `exchange` in a browser.
pub fn adapter<'a>(
    client: &'a BcodeClient,
    exchange: &ToolExchangeRequest,
) -> Option<&'a PluginInteractionAdapterCapability> {
    select_interaction_adapter(
        client.interaction_adapters(),
        &exchange.producer_id,
        &exchange.schema,
        exchange.schema_version,
        "web",
    )
}

/// The connection that owns the controllers, and with them what was typed so far.
///
/// The daemon takes a client that holds one for somebody who can answer. So it lasts only as long
/// as something shows a session: see [`ExchangeControllers::connection`].
#[derive(Default)]
pub struct ControllerConnection {
    consumer: tokio::sync::Mutex<Option<InteractionControllerConsumer>>,
}

impl ControllerConnection {
    /// The controller of `exchange_id` as it is now, opened if it was not.
    async fn open(
        consumer: &mut Option<InteractionControllerConsumer>,
        client: &BcodeClient,
        exchange_id: &str,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        if let Some(connected) = consumer {
            let opened = connected
                .open(INTERACTION_CONTROLLER_VERSION, exchange_id)
                .await;
            // A plugin that fails leaves the connection, and the other controllers, as they are. A
            // daemon that stopped or restarted is unavailable too: connect to it again once.
            if opened != Err(InteractionControllerError::Unavailable)
                || connected.snapshot(exchange_id).await
                    != Err(InteractionControllerError::Unavailable)
            {
                return opened;
            }
        }
        let connected = client
            .interaction_controller_consumer()
            .await
            .map_err(|_| InteractionControllerError::Unavailable)?;
        consumer
            .insert(connected)
            .open(INTERACTION_CONTROLLER_VERSION, exchange_id)
            .await
    }

    async fn snapshot(
        &self,
        client: &BcodeClient,
        exchange_id: &str,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        Self::open(&mut *self.consumer.lock().await, client, exchange_id).await
    }

    async fn input(
        &self,
        client: &BcodeClient,
        exchange_id: &str,
        input: InteractionInput,
    ) -> Result<InteractionControllerSnapshot, InteractionControllerError> {
        let mut consumer = self.consumer.lock().await;
        let current = Self::open(&mut consumer, client, exchange_id).await?;
        let connected = consumer
            .as_ref()
            .ok_or(InteractionControllerError::Unavailable)?;
        let shown = connected
            .input(InteractionControllerInput {
                version: INTERACTION_CONTROLLER_VERSION,
                exchange_id: exchange_id.to_owned(),
                expected_revision: current.revision,
                input,
            })
            .await;
        drop(consumer);
        shown
    }
}

/// The controllers of this host, as long as somebody can see what they ask.
#[derive(Default)]
pub struct ExchangeControllers(Mutex<Weak<ControllerConnection>>);

impl ExchangeControllers {
    /// The one connection of this host. Whatever shows a session holds it meanwhile.
    pub fn connection(&self) -> Arc<ControllerConnection> {
        let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        shared.upgrade().unwrap_or_else(|| {
            let connection = Arc::default();
            *shared = Arc::downgrade(&connection);
            connection
        })
    }

    /// What the controller of `exchange` shows. `None` if nothing here or in the daemon knows what
    /// its answers look like: then the user gets generic controls.
    pub async fn snapshot(
        &self,
        client: &BcodeClient,
        exchange: &ToolExchangeRequest,
    ) -> Result<Option<InteractionControllerSnapshot>, InteractionControllerError> {
        if adapter(client, exchange).is_none() {
            return Ok(None);
        }
        let connection = self.connection();
        supported(connection.snapshot(client, &exchange.exchange_id).await)
    }

    /// Give `input` to the controller of `exchange`. The daemon resolves the exchange with the
    /// answer that results. `None` as for [`Self::snapshot`].
    pub async fn input(
        &self,
        client: &BcodeClient,
        exchange: &ToolExchangeRequest,
        input: InteractionInput,
    ) -> Result<Option<InteractionControllerSnapshot>, InteractionControllerError> {
        if adapter(client, exchange).is_none() {
            return Ok(None);
        }
        let connection = self.connection();
        supported(connection.input(client, &exchange.exchange_id, input).await)
    }
}

fn supported(
    shown: Result<InteractionControllerSnapshot, InteractionControllerError>,
) -> Result<Option<InteractionControllerSnapshot>, InteractionControllerError> {
    match shown {
        Err(InteractionControllerError::Unsupported) => Ok(None),
        shown => shown.map(Some),
    }
}
