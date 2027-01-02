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
    let feedback_options = relay_feedback_options(
        config.feedback_max_new_per_session,
        config.feedback_max_new_per_day,
    )?;
    let feedback_db =
        resolve_relay_feedback_db(config.feedback, config.feedback_db.as_deref(), &registry)?;
    let machines = Machines::open(config.origin, keys, registry)?;
    let mut relay = Relay::new(machines, upstreams, tokens, clock)?.with_usage(usage);
    if let Some(db_path) = feedback_db {
        relay = attach_relay_feedback(relay, &db_path, feedback_options);
    }
    Ok(Arc::new(relay))
}

fn attach_relay_feedback(
    relay: Relay,
    db_path: &std::path::Path,
    options: bcode_feedback::http_server::FeedbackHttpOptions,
) -> Relay {
    match bcode_feedback::FeedbackStore::open_at(db_path) {
        Ok(store) => relay.with_feedback_options(store, options),
        Err(error) => {
            let (status, code, public_message) = classify_feedback_store_error(&error);
            eprintln!(
                "auth broker: feedback store unavailable ({code}) at {}: {error}; serving remaining relay routes",
                db_path.display()
            );
            relay.with_feedback_unavailable(status, code, public_message.to_owned())
        }
    }
}

const fn classify_feedback_store_error(
    error: &bcode_feedback::FeedbackStoreError,
) -> (axum::http::StatusCode, &'static str, &'static str) {
    match error {
        bcode_feedback::FeedbackStoreError::UnsupportedSchema(_) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "maintenance_required",
            "feedback store requires maintenance",
        ),
        _ => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "store_unavailable",
            "feedback store is temporarily unavailable",
        ),
    }
}

fn relay_feedback_options(
    max_new_per_session: Option<u32>,
    max_new_per_day: Option<u32>,
) -> Result<bcode_feedback::http_server::FeedbackHttpOptions, &'static str> {
    let mut policy = bcode_feedback_models::ReportPolicy::default();
    if let Some(limit) = max_new_per_session {
        policy.max_new_per_session = limit;
    }
    if let Some(limit) = max_new_per_day {
        policy.max_new_per_day = limit;
    }
    policy
        .validate()
        .map_err(|_| "invalid relay feedback policy")?;
    Ok(bcode_feedback::http_server::FeedbackHttpOptions {
        policy,
        agent_resolution_disabled: false,
    })
}

fn resolve_relay_feedback_db(
    enabled: bool,
    feedback_db: Option<&str>,
    registry: &std::path::Path,
) -> Result<Option<PathBuf>, &'static str> {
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
    Ok(Some(db_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_store_error_classification_preserves_maintenance_required_and_hides_paths() {
        let (status, code, message) = classify_feedback_store_error(
            &bcode_feedback::FeedbackStoreError::UnsupportedSchema(999),
        );
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "maintenance_required");
        assert!(!message.contains("999"));

        let (status, code, message) =
            classify_feedback_store_error(&bcode_feedback::FeedbackStoreError::Path(
                PathBuf::from("/secret/host/feedback.db"),
                "permission denied".into(),
            ));
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "store_unavailable");
        assert!(!message.contains("/secret/host"));
        assert!(!message.contains("feedback.db"));

        let (status, code, message) = classify_feedback_store_error(
            &bcode_feedback::FeedbackStoreError::Corrupt("sqlite internal details".into()),
        );
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "store_unavailable");
        assert!(!message.contains("sqlite"));
    }

    #[test]
    fn relay_feedback_options_applies_non_default_caps() {
        let opts = relay_feedback_options(Some(1), Some(4)).unwrap();
        assert_eq!(opts.policy.max_new_per_session, 1);
        assert_eq!(opts.policy.max_new_per_day, 4);
    }

    #[tokio::test]
    async fn relay_hides_filesystem_paths_and_store_errors_from_unauthenticated_callers() {
        let dir = tempfile::tempdir().expect("dir");
        // Create a directory at the configured feedback_db path so opening the SQLite store fails
        // with a real FeedbackStoreError containing the host filesystem path.
        let bad_db = dir.path().join("host-secret-dir").join("feedback.db");
        std::fs::create_dir_all(&bad_db).expect("bad db dir");

        let owners = BTreeMap::from([(
            "owner".to_owned(),
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo".to_owned(),
        )]);
        let machines = Machines::open(
            "https://broker.example".into(),
            owners,
            dir.path().join("machines.json"),
        )
        .expect("machines");
        let base_relay = Relay::new(machines, BTreeMap::new(), BTreeMap::new(), || 1_700_000_000)
            .expect("relay");
        let relay = Arc::new(attach_relay_feedback(
            base_relay,
            &bad_db,
            bcode_feedback::http_server::FeedbackHttpOptions::default(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, relay.router()).await;
        });

        let http = reqwest::Client::new();
        // Unauthenticated public call to /v1/feedback/* must receive ONLY a normalized message and
        // stable code, with zero host path or SQLite detail leakage.
        let resp = http
            .get(format!("{base}/v1/feedback/items"))
            .send()
            .await
            .expect("unauth feedback");
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let raw_body = resp.text().await.expect("body");
        assert!(
            !raw_body.contains("host-secret-dir") && !raw_body.contains("feedback.db"),
            "public 503 response leaked internal filesystem path: {raw_body}"
        );
        let body: serde_json::Value = serde_json::from_str(&raw_body).expect("json");
        assert_eq!(body["code"], "store_unavailable");
        assert_eq!(body["message"], "feedback store is temporarily unavailable");

        server.abort();
    }
}
