//! Typed calls to Atlas plugin services over a byte-level host.
//!
//! Requests cross as `atlas/v1`'s checked request frames and responses as its checked response
//! frames (see [`bcode_atlas_models::plugin::contract`]); the domain types are decoded from the
//! generated records before the host normalizes and validates them.

use std::future::Future;

use bcode_atlas_models::plugin::contract::client::{
    DecorateEndpoint, DescribeEndpoint, GroupEndpoint, ListNodesEndpoint,
};
use bcode_atlas_models::plugin::{
    AtlasContributions, DecorateRequest, DecorateResponse, GroupRequest, GroupResponse,
    ListNodesRequest, NodePage, NodeScope,
};
use bcode_plugin_models::notification::PluginNotificationSnapshot;
use bmux_plugin_sdk::TypedServiceEndpoint;
use futures::stream::BoxStream;

/// Why a plugin call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginCallError {
    /// The host could not route the call (plugin missing, disabled, daemon unreachable).
    #[error("plugin host failed: {code}: {message}")]
    Host {
        /// Stable failure code.
        code: String,
        /// Normalized message.
        message: String,
    },
    /// The plugin's service answered with an error.
    #[error("plugin service failed: {code}: {message}")]
    Service {
        /// Plugin-owned code.
        code: String,
        /// Public diagnostic.
        message: String,
    },
    /// A message did not encode or decode as the contract's type, or a response's content was
    /// invalid.
    #[error("malformed plugin response: {0}")]
    Malformed(String),
}

/// Pushed notification snapshots of the Atlas interface's providers. The stream ends when the
/// subscription ends or its connection is lost; subscribe again to resynchronize.
pub type PluginNotifications = BoxStream<'static, PluginNotificationSnapshot>;

/// Routes Atlas plugin calls to enabled plugins.
///
/// Implementations push the enabled plugins that declare
/// `atlas/v1` ([`bcode_atlas_models::plugin::contract`]), with their change notifications,
/// and invoke that interface through the host's ordinary plugin service invocation.
/// [`crate::plugins::ClientPluginHost`] (feature `client`) uses the daemon; tests use
/// [`crate::plugins::FakePluginHost`].
pub trait AtlasPluginHost: Send + Sync + 'static {
    /// Subscribe to the providers and their change notifications (see
    /// [`bcode_plugin_models::notification`]). Every item is a complete replacement listing
    /// every enabled provider.
    ///
    /// # Errors
    ///
    /// Fails when the host cannot open the subscription.
    fn subscribe(
        &self,
    ) -> impl Future<Output = Result<PluginNotifications, PluginCallError>> + Send;

    /// Invoke `operation` of `plugin`'s Atlas service with a checked request frame, returning
    /// the checked response frame.
    ///
    /// # Errors
    ///
    /// Fails when the call cannot be routed or the plugin's service answers with an error.
    fn call(
        &self,
        plugin: String,
        operation: String,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, PluginCallError>> + Send;
}

fn malformed(error: &impl std::fmt::Display) -> PluginCallError {
    PluginCallError::Malformed(error.to_string())
}

/// The checked request frame of one `E` call.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn request_frame<E: TypedServiceEndpoint>(
    request: &E::Request,
) -> Result<Vec<u8>, PluginCallError> {
    let message = bmux_plugin_sdk::encode_service_message(request).map_err(|e| malformed(&e))?;
    bmux_plugin_sdk::service_contract::encode(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        &message,
    )
    .map_err(|error| malformed(&error))
}

/// Decode one `E` call's checked request frame.
///
/// # Errors
///
/// Returns an error when `payload` is not `E`'s request frame.
pub fn decode_request_frame<E: TypedServiceEndpoint>(
    payload: &[u8],
) -> Result<E::Request, PluginCallError>
where
    E::Request: serde::de::DeserializeOwned,
{
    bmux_plugin_sdk::service_contract::decode_for(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        payload,
    )
    .and_then(bmux_plugin_sdk::decode_service_message)
    .map_err(|error| malformed(&error))
}

/// The checked response frame answering one `E` call.
///
/// # Errors
///
/// Returns an error when the response cannot be encoded.
pub fn response_frame<E: TypedServiceEndpoint>(
    response: &E::Response,
) -> Result<Vec<u8>, PluginCallError>
where
    E::Response: serde::Serialize,
{
    bmux_plugin_sdk::encode_service_message(response)
        .map(|message| bmux_plugin_sdk::service_contract::encode_response(&message))
        .map_err(|error| malformed(&error))
}

async fn call_typed<H, E>(
    host: &H,
    plugin: &str,
    request: &E::Request,
) -> Result<E::Response, PluginCallError>
where
    H: AtlasPluginHost,
    E: TypedServiceEndpoint,
{
    let payload = request_frame::<E>(request)?;
    let response = host
        .call(plugin.to_owned(), E::OPERATION.as_str().to_owned(), payload)
        .await?;
    bmux_plugin_sdk::service_contract::decode_response(&response)
        .and_then(bmux_plugin_sdk::decode_service_message)
        .map_err(|error| malformed(&error))
}

/// Read `plugin`'s contributions, normalized and validated.
///
/// # Errors
///
/// Returns an error when the call fails, the response is malformed, or the description is
/// invalid.
pub async fn describe<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
) -> Result<AtlasContributions, PluginCallError> {
    let described = call_typed::<H, DescribeEndpoint>(host, plugin, &()).await?;
    let mut contributions =
        AtlasContributions::try_from(described).map_err(PluginCallError::Malformed)?;
    contributions.normalize();
    contributions
        .validate()
        .map_err(PluginCallError::Malformed)?;
    Ok(contributions)
}

/// Read one page of `plugin`'s nodes. Nodes are returned as sent; the caller validates them.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed.
pub async fn list_nodes<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    scope: NodeScope,
    cursor: Option<String>,
    limit: u32,
) -> Result<NodePage, PluginCallError> {
    let request = ListNodesRequest {
        scope,
        cursor,
        limit,
    };
    let page = call_typed::<H, ListNodesEndpoint>(
        host,
        plugin,
        &bcode_atlas_models::plugin::contract::client::ListNodesRequest {
            request: request.into(),
        },
    )
    .await?;
    Ok(page.into())
}

/// Assign sessions to zone segments with one of `plugin`'s groupers.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed.
pub async fn group<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    request: GroupRequest,
) -> Result<GroupResponse, PluginCallError> {
    let response = call_typed::<H, GroupEndpoint>(
        host,
        plugin,
        &bcode_atlas_models::plugin::contract::client::GroupRequest {
            request: request.into(),
        },
    )
    .await?;
    Ok(response.into())
}

/// Read `plugin`'s decorations for session panels.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed.
pub async fn decorate<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    request: DecorateRequest,
) -> Result<DecorateResponse, PluginCallError> {
    let response = call_typed::<H, DecorateEndpoint>(
        host,
        plugin,
        &bcode_atlas_models::plugin::contract::client::DecorateRequest {
            request: request.into(),
        },
    )
    .await?;
    Ok(response.into())
}
