//! Reads the owner's granted credentials from the host, and builds the relay that uses them.
use crate::{
    contract::{RelayConfig, RelayHeader, RelayKey, RelayStrategy},
    github::InstallationTokens,
    keys::{Choice, DEFAULT_KEY, Keys, Rests},
    machines::Machines,
    relay::{CredentialHeader, Relay, Route, Upstream},
    shared_access::{AccessToken, RenewError, Renewal, Renewer, SharedAccess},
    usage::Usage,
};
use bcode_plugin_sdk::InvocationHostPort;
use bcode_provider_auth_models::grants_contract as grants;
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
    host: InvocationHostPort,
    grant: String,
    clock: Clock,
}

impl Renewer for GrantedKey {
    fn renew(&self, refused: Option<String>) -> Renewal {
        let host = self.host.clone();
        let request = grants::client::ReadRequest {
            request: grants::CredentialRequest {
                grant: self.grant.clone(),
                refused,
            },
        };
        let clock = self.clock;
        Box::pin(async move {
            let access = host
                .invoke::<grants::client::ReadEndpoint>(&request)
                .await
                .map_err(|error| match error.code() {
                    None | Some("credential_temporarily_unavailable") => RenewError::Unavailable,
                    Some(_) => RenewError::SignInRequired,
                })?;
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
/// * Two owners, two credentials or two keys of one credential share a name
pub fn relay(
    config: RelayConfig,
    host: &InvocationHostPort,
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
        host: host.clone(),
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
    let rests = Rests::open(registry.with_file_name("keys.json"));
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
            let one = RelayKey {
                name: DEFAULT_KEY.to_owned(),
                grant: credential.name.clone(),
            };
            let keys = if credential.keys.is_empty() {
                vec![one]
            } else {
                credential.keys
            };
            let named: BTreeSet<_> = keys.iter().map(|key| &key.name).collect();
            if named.len() != keys.len() {
                return Err("relay configuration repeats the name of a key");
            }
            let keys = keys.into_iter().map(|key| {
                let access = SharedAccess::new(unread(), granted(&key.grant), clock);
                (key.name, access)
            });
            let choice = Choice {
                strategy: credential.strategy.unwrap_or(RelayStrategy::Failover),
                switching: credential.switching,
                refusals: credential.refusals,
                rests: rests.clone(),
            };
            let keys = Keys::new(credential.name.clone(), keys.collect(), choice);
            Upstream::new(&credential.base_url, header, keys)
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
    let feedback_store =
        open_relay_feedback_store(config.feedback, config.feedback_db.as_deref(), &registry)?;
    let machines = Machines::open(config.origin, keys, registry)?;
    let mut relay = Relay::new(machines, upstreams, tokens, clock)?.with_usage(usage);
    if let Some(store) = feedback_store {
        relay = relay.with_feedback(store);
    }
    Ok(Arc::new(relay))
}

fn open_relay_feedback_store(
    enabled: bool,
    feedback_db: Option<&str>,
    registry: &std::path::Path,
) -> Result<Option<bcode_feedback::FeedbackStore>, &'static str> {
    if !enabled {
        return Ok(None);
    }
    let db_path = match feedback_db {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("invalid relay feedback_db path");
            }
            path
        }
        None => registry.with_file_name(bcode_feedback::DATABASE_FILE),
    };
    bcode_feedback::FeedbackStore::open_at(&db_path)
        .map(Some)
        .map_err(|_| "relay feedback store unavailable")
}
