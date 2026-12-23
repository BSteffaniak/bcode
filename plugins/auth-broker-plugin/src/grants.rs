//! Reads the owner's granted credentials from the host, and builds the relay that uses them.
use crate::{
    contract::{RelayConfig, RelayHeader},
    machines::Machines,
    relay::{CredentialHeader, Relay, Upstream},
    shared_access::{AccessToken, RenewError, Renewal, Renewer, SharedAccess},
};
use bcode_plugin_sdk::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_provider_auth_models::grants_contract as grants;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

/// A stored key does not expire. Reading it again this often picks up a replacement even when the
/// old key still works; a refused key is read again at once.
const KEY_REREAD_SECONDS: u64 = 1800;

type Clock = fn() -> u64;

/// Reads one granted credential from the host's custody.
struct GrantedKey {
    bridge: ServiceBridge,
    invocation_id: String,
    grant: String,
    clock: Clock,
}

fn read(
    bridge: &ServiceBridge,
    invocation_id: String,
    grant: String,
) -> Result<String, RenewError> {
    let operation = grants::OP_READ.as_str().to_owned();
    let request = ToolInvocationServiceRequest {
        invocation_id,
        request_id: format!("{operation}-{grant}"),
        route_id: None,
        interface_id: grants::INTERFACE_ID_STR.to_owned(),
        operation,
        payload: serde_json::to_value(grants::client::ReadRequest {
            request: grants::CredentialRequest { grant },
        })
        .map_err(|_| RenewError::Unavailable)?,
    };
    match bridge.request(&ServiceBridgeRequest::InvokeService(request)) {
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload,
        })) => serde_json::from_value::<grants::CredentialResponse>(payload)
            .map(|response| response.value)
            .map_err(|_| RenewError::Unavailable),
        // The host answered that this sign-in has nothing usable, which only the owner can fix.
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Failed { .. })) => {
            Err(RenewError::SignInRequired)
        }
        _ => Err(RenewError::Unavailable),
    }
}

impl Renewer for GrantedKey {
    fn renew(&self) -> Renewal {
        let bridge = self.bridge.clone();
        let invocation_id = self.invocation_id.clone();
        let grant = self.grant.clone();
        let clock = self.clock;
        Box::pin(async move {
            let token = tokio::task::spawn_blocking(move || read(&bridge, invocation_id, grant))
                .await
                .map_err(|_| RenewError::Unavailable)??;
            Ok(AccessToken {
                token,
                expires_at: clock().saturating_add(KEY_REREAD_SECONDS),
            })
        })
    }
}

/// Build the configured relay. Credentials are read when a machine first needs them.
///
/// # Errors
/// * The origin, an owner, an API or the machine list is invalid
/// * Two owners or two credentials share a name
pub fn relay(
    config: RelayConfig,
    bridge: &ServiceBridge,
    invocation_id: &str,
    clock: Clock,
) -> Result<Arc<Relay>, &'static str> {
    let registry = PathBuf::from(config.registry_file);
    if !config.origin.starts_with("https://") && !config.origin.starts_with("http://127.0.0.1:")
        || config.origin.ends_with('/')
        || !registry.is_absolute()
    {
        return Err("invalid relay configuration");
    }
    let (owners, credentials) = (config.owners.len(), config.credentials.len());
    let keys = config
        .owners
        .into_iter()
        .map(|owner| (owner.id, owner.public_key))
        .collect::<BTreeMap<_, _>>();
    let upstreams = config
        .credentials
        .into_iter()
        .map(|credential| {
            let header = match credential.header {
                RelayHeader::Bearer => CredentialHeader::Bearer,
                RelayHeader::ApiKey => CredentialHeader::ApiKey,
            };
            let unread = AccessToken {
                token: String::new(),
                expires_at: 0,
            };
            let source = GrantedKey {
                bridge: bridge.clone(),
                invocation_id: invocation_id.to_owned(),
                grant: credential.name.clone(),
                clock,
            };
            let access = SharedAccess::new(unread, source, clock);
            Upstream::new(&credential.base_url, header, access)
                .map(|upstream| (credential.name, upstream))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    if keys.len() != owners || upstreams.len() != credentials {
        return Err("relay configuration repeats a name");
    }
    let machines = Machines::open(config.origin, keys, registry)?;
    Relay::new(machines, upstreams, clock).map(Arc::new)
}
