//! Reads the owner's granted credentials from the host, and builds the relay that uses them.
use crate::{
    contract::{RelayConfig, RelayHeader},
    github::InstallationTokens,
    machines::Machines,
    relay::{CredentialHeader, Relay, Route, Upstream},
    shared_access::{AccessToken, RenewError, Renewal, Renewer, SharedAccess},
    usage::Usage,
};
use bcode_plugin_sdk::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_provider_auth_models::grants_contract as grants;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// The lifetime given to a stored key, which has none.
///
/// Reading it again `RENEW_AHEAD_SECONDS` before the end picks up a replacement even when the old
/// key still works; a refused key is read again at once.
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
    request: grants::CredentialRequest,
) -> Result<grants::CredentialResponse, RenewError> {
    let operation = grants::OP_READ.as_str().to_owned();
    let request = ToolInvocationServiceRequest {
        invocation_id,
        request_id: format!("{operation}-{}", request.grant),
        route_id: None,
        interface_id: grants::INTERFACE_ID_STR.to_owned(),
        operation,
        payload: serde_json::to_value(grants::client::ReadRequest { request })
            .map_err(|_| RenewError::Unavailable)?,
    };
    match bridge.request(&ServiceBridgeRequest::InvokeService(request)) {
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload,
        })) => serde_json::from_value(payload).map_err(|_| RenewError::Unavailable),
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Failed {
            code,
            ..
        })) if code != "credential_temporarily_unavailable" => Err(RenewError::SignInRequired),
        _ => Err(RenewError::Unavailable),
    }
}

impl Renewer for GrantedKey {
    fn renew(&self, refused: Option<String>) -> Renewal {
        let bridge = self.bridge.clone();
        let invocation_id = self.invocation_id.clone();
        let request = grants::CredentialRequest {
            grant: self.grant.clone(),
            refused,
        };
        let clock = self.clock;
        Box::pin(async move {
            let access = tokio::task::spawn_blocking(move || read(&bridge, invocation_id, request))
                .await
                .map_err(|_| RenewError::Unavailable)??;
            Ok(AccessToken {
                token: access.value,
                expires_at: access
                    .expires_at
                    .unwrap_or_else(|| clock().saturating_add(KEY_REREAD_SECONDS)),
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
    let owners = config.owners.len();
    let credentials = config.credentials.len() + config.github_apps.len();
    let granted = |name: &str| GrantedKey {
        bridge: bridge.clone(),
        invocation_id: invocation_id.to_owned(),
        grant: name.to_owned(),
        clock,
    };
    // Nothing is read until a machine first needs it.
    let unread = || AccessToken {
        token: String::new(),
        expires_at: 0,
    };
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
            let routes = credential
                .routes
                .iter()
                .map(|route| Route::parse(route))
                .collect::<Result<_, _>>()?;
            let access = SharedAccess::new(unread(), granted(&credential.name), clock);
            Upstream::new(&credential.base_url, header, access)
                .map(|upstream| (credential.name, upstream.with_routes(routes)))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let tokens = config
        .github_apps
        .into_iter()
        .map(|app| {
            let (name, key) = (app.name.clone(), granted(&app.name));
            InstallationTokens::new(app, key, clock)
                .map(|tokens| (name, SharedAccess::new(unread(), tokens, clock)))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let names: BTreeSet<_> = upstreams.keys().chain(tokens.keys()).collect();
    if keys.len() != owners || names.len() != credentials {
        return Err("relay configuration repeats a name");
    }
    let usage = Usage::open(registry.with_file_name("usage.json"));
    let machines = Machines::open(config.origin, keys, registry)?;
    let relay = Relay::new(machines, upstreams, tokens, clock)?;
    Ok(Arc::new(relay.with_usage(usage)))
}
