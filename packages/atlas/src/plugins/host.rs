//! Typed calls to Atlas plugin services over a byte-level host.

use std::future::Future;

use bcode_atlas_models::plugin::{
    ATLAS_PLUGIN_CONTRACT_VERSION, AtlasContributions, DecorateRequest, DecorateResponse,
    DescribeRequest, GroupRequest, GroupResponse, ListNodesRequest, NodePage, NodeScope,
    NodesRevision, NodesRevisionRequest, OP_DECORATE, OP_DESCRIBE, OP_GROUP, OP_LIST_NODES,
    OP_NODES_REVISION, supported_version,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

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
    /// The response did not decode as the contract's type.
    #[error("malformed plugin response: {0}")]
    Malformed(String),
    /// The response used a contract version this build does not accept.
    #[error("unsupported atlas contract version {0}")]
    UnsupportedVersion(u32),
}

/// Routes Atlas plugin calls to enabled plugins.
///
/// Implementations list only enabled plugins that declare
/// [`bcode_atlas_models::plugin::ATLAS_PLUGIN_INTERFACE_ID`], and invoke that interface through
/// the host's ordinary plugin service invocation. [`crate::plugins::ClientPluginHost`] (feature
/// `client`) uses the daemon; tests use [`crate::plugins::FakePluginHost`].
pub trait AtlasPluginHost: Send + Sync + 'static {
    /// Enabled plugins offering the Atlas interface, in a stable order.
    fn providers(&self) -> impl Future<Output = Result<Vec<String>, PluginCallError>> + Send;

    /// Invoke `operation` of `plugin`'s Atlas service with a JSON payload, returning the
    /// JSON response payload.
    fn call(
        &self,
        plugin: String,
        operation: &'static str,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, PluginCallError>> + Send;
}

async fn call_typed<H, Req, Resp>(
    host: &H,
    plugin: &str,
    operation: &'static str,
    request: &Req,
) -> Result<Resp, PluginCallError>
where
    H: AtlasPluginHost,
    Req: Serialize + Sync,
    Resp: DeserializeOwned,
{
    let payload = serde_json::to_vec(request)
        .map_err(|error| PluginCallError::Malformed(error.to_string()))?;
    let response = host.call(plugin.to_owned(), operation, payload).await?;
    serde_json::from_slice(&response).map_err(|error| PluginCallError::Malformed(error.to_string()))
}

const fn check_version(version: u32) -> Result<(), PluginCallError> {
    if supported_version(version) {
        Ok(())
    } else {
        Err(PluginCallError::UnsupportedVersion(version))
    }
}

/// Read `plugin`'s contributions, normalized and validated.
///
/// # Errors
///
/// Returns an error when the call fails, the response is malformed or uses an unsupported
/// version, or the description is invalid.
pub async fn describe<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
) -> Result<AtlasContributions, PluginCallError> {
    let mut contributions: AtlasContributions =
        call_typed(host, plugin, OP_DESCRIBE, &DescribeRequest::default()).await?;
    check_version(contributions.contract_version)?;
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
/// Returns an error when the call fails or the response is malformed or unsupported.
pub async fn list_nodes<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    scope: NodeScope,
    cursor: Option<String>,
    limit: u32,
) -> Result<NodePage, PluginCallError> {
    let page: NodePage = call_typed(
        host,
        plugin,
        OP_LIST_NODES,
        &ListNodesRequest {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
            scope,
            cursor,
            limit,
        },
    )
    .await?;
    check_version(page.contract_version)?;
    Ok(page)
}

/// Read `plugin`'s current node revision.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed or unsupported.
pub async fn nodes_revision<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    scope: NodeScope,
) -> Result<u64, PluginCallError> {
    let revision: NodesRevision = call_typed(
        host,
        plugin,
        OP_NODES_REVISION,
        &NodesRevisionRequest {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
            scope,
        },
    )
    .await?;
    check_version(revision.contract_version)?;
    Ok(revision.revision)
}

/// Assign sessions to zone segments with one of `plugin`'s groupers.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed or unsupported.
pub async fn group<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    request: GroupRequest,
) -> Result<GroupResponse, PluginCallError> {
    let response: GroupResponse = call_typed(host, plugin, OP_GROUP, &request).await?;
    check_version(response.contract_version)?;
    Ok(response)
}

/// Read `plugin`'s decorations for session panels.
///
/// # Errors
///
/// Returns an error when the call fails or the response is malformed or unsupported.
pub async fn decorate<H: AtlasPluginHost>(
    host: &H,
    plugin: &str,
    request: DecorateRequest,
) -> Result<DecorateResponse, PluginCallError> {
    let response: DecorateResponse = call_typed(host, plugin, OP_DECORATE, &request).await?;
    check_version(response.contract_version)?;
    Ok(response)
}
