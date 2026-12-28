//! Credentials the owner's configuration grants to one plugin.
//!
//! `plugins.config.<plugin>.credential_grants.<name>` names an exact sign-in and one credential
//! of it, a variable of the host's environment, or a private file. The host looks the grant up under the calling plugin's own configuration, so a plugin
//! can read only what the owner listed for it, and never learns of other sign-ins.
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_provider_auth_models::{
    AUTH_FLOW_SCHEMA_VERSION, AuthMethodContribution, AuthRenewRequest, AuthRenewResponse,
    AuthRenewStatus, auth_contract, grants_contract as contract,
};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const GRANTS: &str = "credential_grants";
/// A little more than the broker asks ahead, so its early request already renews.
const RENEW_AHEAD_SECONDS: u64 = 660;
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(40);

static RENEWALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A granted credential, by where it is found.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Source {
    SignIn(Grant),
    Variable(Variable),
    File(PrivateFile),
}

/// A credential from the host's environment, for services Bcode has no sign-in for.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Variable {
    /// Name of the variable.
    env: String,
}

/// A credential in a file of its own that only the host's user can read. It is read each time, so a
/// new one is used at once.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateFile {
    file: std::path::PathBuf,
}

impl PrivateFile {
    const MOST_BYTES: u64 = 64 * 1024;

    fn read(&self) -> Option<String> {
        use std::io::Read as _;
        let options = bcode_confined_fs::OpenOptions::new().read(true);
        let file = bcode_confined_fs::open_file_path(&self.file, options).ok()?;
        if !bcode_confined_fs::is_private(&file).unwrap_or(false) {
            tracing::error!(file = %self.file.display(), "a granted credential's file can be read by others, so it is not used");
            return None;
        }
        let mut value = String::new();
        (file.take(Self::MOST_BYTES + 1).read_to_string(&mut value)).ok()?;
        let value_fits = value.len() as u64 <= Self::MOST_BYTES;
        let value = value.trim();
        (value_fits && !value.is_empty()).then(|| value.to_owned())
    }
}

/// One credential of a sign-in. It holds only locators, never the credential.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    /// Registered authentication provider, such as `openai`.
    provider_id: String,
    /// Plugin that owns the provider.
    owner_plugin_id: String,
    /// Exact auth profile. There is no fallback to another account.
    auth_profile: String,
    /// Credential within the profile, such as `api_key`.
    credential: String,
}

/// Whether the owner granted `plugin_id` any credential.
pub fn granted(config: &bcode_config::BcodeConfig, plugin_id: &str) -> bool {
    config
        .plugins
        .config
        .get(plugin_id)
        .and_then(|table| table.get(GRANTS))
        .and_then(toml::Value::as_table)
        .is_some_and(|grants| !grants.is_empty())
}

/// Every credential of a granted sign-in, and who can renew it.
struct SignIn {
    grant: Grant,
    method_id: Option<String>,
    credentials: BTreeMap<String, String>,
}

impl SignIn {
    fn read(config: &bcode_config::BcodeConfig, grant: Grant) -> Option<Self> {
        let auth = bcode_provider_auth::resolve_owned_profile_context(
            config,
            &grant.provider_id,
            &grant.owner_plugin_id,
            &grant.auth_profile,
        )
        .ok()?
        .auth?;
        Some(Self {
            method_id: auth.scheme,
            credentials: auth
                .credentials
                .into_iter()
                .map(|(id, credential)| (id, credential.value))
                .collect(),
            grant,
        })
    }

    fn expires_at(&self) -> Option<u64> {
        self.credentials.get("expires_at")?.trim().parse().ok()
    }

    /// Whether the credential needs exchanging before it is worth handing out. Only a sign-in
    /// that expires can be exchanged; a stored key is whatever the owner last saved.
    fn due(&self, refused: Option<&str>, now: u64) -> bool {
        self.expires_at().is_some_and(|expires_at| {
            expires_at <= now.saturating_add(RENEW_AHEAD_SECONDS)
                || refused.is_some_and(|refused| {
                    self.credentials
                        .get(&self.grant.credential)
                        .is_some_and(|value| value == refused)
                })
        })
    }

    fn respond(mut self) -> ServiceOutcome {
        let expires_at = self.expires_at();
        let value = self
            .credentials
            .remove(&self.grant.credential)
            .filter(|value| !value.trim().is_empty());
        value.map_or_else(sign_in_required, |value| responded(value, expires_at))
    }
}

fn responded(value: String, expires_at: Option<u64>) -> ServiceOutcome {
    ServiceOutcome::answer::<contract::client::ReadEndpoint>(&contract::CredentialResponse {
        value,
        expires_at,
    })
}

fn sign_in_required() -> ServiceOutcome {
    ServiceOutcome::failed(
        "credential_unavailable",
        "the granted sign-in has no usable credential; sign in to it again",
    )
}

fn temporarily_unavailable() -> ServiceOutcome {
    ServiceOutcome::failed(
        "credential_temporarily_unavailable",
        "the granted sign-in could not be renewed; try again later",
    )
}

/// Store renewed credentials in the sign-in they came from.
fn store(
    config: &bcode_config::BcodeConfig,
    methods: &[AuthMethodContribution],
    sign_in: &SignIn,
) -> Result<(), &'static str> {
    const FAILED: &str = "renewed credentials could not be stored";
    let grant = &sign_in.grant;
    let runtime = bcode_config::try_load_runtime_auth_subscriptions().unwrap_or_default();
    let resolved = bcode_provider_auth::resolve_auth_provider_profile(
        config,
        &grant.provider_id,
        &grant.owner_plugin_id,
        Some(&grant.auth_profile),
        &runtime,
    )
    .map_err(|_| FAILED)?;
    let method = methods
        .iter()
        .find(|method| Some(method.method_id()) == sign_in.method_id.as_deref())
        .ok_or(FAILED)?;
    bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
        &resolved,
        &grant.provider_id,
        &grant.owner_plugin_id,
        method,
    )
    .and_then(|vault| vault.replace_owned(sign_in.credentials.clone()))
    .map(drop)
    .map_err(|_| FAILED)
}

/// Read one credential for `caller`, which MUST be the plugin the host admitted.
///
/// Do not cancel this: a renewal the service has performed but the host has not stored loses
/// the sign-in.
pub async fn resolve(
    plugins: bcode_plugin::PluginRuntimeHost,
    config: bcode_config::BcodeConfig,
    caller: String,
    call: NestedCall,
) -> ServiceOutcome {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let owner = plugins.clone();
    let methods = move |provider_id: &str, owner_plugin_id: &str| {
        plugins
            .auth_provider_registry()
            .get(provider_id)
            .filter(|registered| registered.plugin_id == owner_plugin_id)
            .map_or_default(|registered| registered.contribution.methods.clone())
    };
    resolve_with(
        config,
        &caller,
        call,
        now,
        methods,
        async |plugin_id, request| {
            owner
                .invoke_endpoint_scoped_with_timeout::<auth_contract::client::RenewEndpoint>(
                    &plugin_id,
                    &auth_contract::client::RenewRequest { request },
                    bcode_plugin::PluginInvocationScope::default(),
                    RENEWAL_TIMEOUT,
                )
                .await
                .ok()
        },
    )
    .await
}

async fn resolve_with(
    config: bcode_config::BcodeConfig,
    caller: &str,
    call: NestedCall,
    now: u64,
    methods: impl FnOnce(&str, &str) -> Vec<AuthMethodContribution>,
    renew: impl AsyncFnOnce(String, AuthRenewRequest) -> Option<AuthRenewResponse>,
) -> ServiceOutcome {
    if !call.names::<contract::client::ReadEndpoint>() {
        return ServiceOutcome::Unsupported;
    }
    let Some(contract::client::ReadRequest { request: input }) =
        call.read::<contract::client::ReadEndpoint>()
    else {
        return ServiceOutcome::failed("invalid_request", "invalid credential request");
    };
    let grant = config
        .plugins
        .config
        .get(caller)
        .and_then(|table| table.get(GRANTS))
        .and_then(|grants| grants.get(&input.grant))
        .and_then(|grant| grant.clone().try_into::<Source>().ok());
    let grant = match grant {
        Some(Source::SignIn(grant)) => grant,
        Some(Source::Variable(variable)) => {
            return std::env::var(variable.env)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map_or_else(sign_in_required, |value| responded(value, None));
        }
        Some(Source::File(file)) => {
            let value = tokio::task::spawn_blocking(move || file.read()).await;
            return (value.ok().flatten())
                .map_or_else(sign_in_required, |value| responded(value, None));
        }
        None => {
            return ServiceOutcome::failed(
                "credential_not_granted",
                "the credential is not granted to this plugin",
            );
        }
    };
    // One renewal of a sign-in at a time: a second exchange of the same rotating token would
    // invalidate the first.
    let _renewal = RENEWALS.lock().await;
    let config = Arc::new(config);
    let reading = Arc::clone(&config);
    let sign_in = tokio::task::spawn_blocking(move || SignIn::read(&reading, grant))
        .await
        .ok()
        .flatten();
    let Some(mut sign_in) = sign_in else {
        return sign_in_required();
    };
    if !sign_in.due(input.refused.as_deref(), now) {
        return sign_in.respond();
    }
    let Some(method_id) = sign_in.method_id.clone() else {
        return sign_in_required();
    };
    let request = AuthRenewRequest {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        provider_id: sign_in.grant.provider_id.clone(),
        method_id,
        credentials: sign_in.credentials.clone(),
    };
    let Some(renewed) = renew(sign_in.grant.owner_plugin_id.clone(), request).await else {
        return temporarily_unavailable();
    };
    match renewed.status {
        AuthRenewStatus::Unavailable => return temporarily_unavailable(),
        AuthRenewStatus::SignInRequired => return sign_in_required(),
        AuthRenewStatus::Renewed => {}
    }
    sign_in.credentials = renewed.credentials;
    let methods = methods(&sign_in.grant.provider_id, &sign_in.grant.owner_plugin_id);
    let stored =
        tokio::task::spawn_blocking(move || store(&config, &methods, &sign_in).map(|()| sign_in))
            .await;
    match stored {
        Ok(Ok(sign_in)) => sign_in.respond(),
        Ok(Err(error)) => {
            tracing::error!("{error}; the sign-in must be repeated");
            sign_in_required()
        }
        Err(_) => sign_in_required(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PATH` stands in for a credential, because tests cannot safely set variables.
    const CONFIG: &str = r#"
        [auth.profiles.work]
        backend = "env"
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        scheme = "api_key"
        [auth.profiles.work.map.api_key]
        env = "PATH"

        [plugins.config."bcode.auth-broker".credential_grants.openai]
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        auth_profile = "work"
        credential = "api_key"

        [plugins.config."bcode.auth-broker".credential_grants.missing]
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        auth_profile = "absent"
        credential = "api_key"

        [plugins.config."bcode.auth-broker".credential_grants.variable]
        env = "PATH"

        [plugins.config."bcode.auth-broker".credential_grants.unset]
        env = "BCODE_TEST_VARIABLE_THAT_IS_NEVER_SET"
    "#;

    fn request(grant: &str, refused: Option<&str>) -> NestedCall {
        NestedCall::new::<contract::client::ReadEndpoint>(&contract::client::ReadRequest {
            request: contract::CredentialRequest {
                grant: grant.to_owned(),
                refused: refused.map(str::to_owned),
            },
        })
        .expect("request encodes")
    }

    async fn read(caller: &str, grant: &str) -> ServiceOutcome {
        let config = toml::from_str(CONFIG).expect("config");
        // Refusing a stored key changes nothing: it cannot be exchanged.
        let refused = std::env::var("PATH").ok();
        resolve_with(
            config,
            caller,
            request(grant, refused.as_deref()),
            NOW,
            |_, _| Vec::new(),
            async |_, _| panic!("a stored key is never renewed"),
        )
        .await
    }

    fn code(resolution: &ServiceOutcome) -> &str {
        match resolution {
            ServiceOutcome::Failed { code, .. } => code,
            _ => "",
        }
    }

    const NOW: u64 = 1_800_000_000;

    fn method() -> AuthMethodContribution {
        AuthMethodContribution::Interactive {
            method_id: "app".into(),
            display_name: "App".into(),
            credentials: ["access_token", "refresh_token", "expires_at"]
                .map(|id| bcode_provider_auth_models::AuthCredentialStorage {
                    credential_id: id.into(),
                    storage_key: format!("TEST_{}", id.to_uppercase()),
                })
                .into(),
            supports_revocation: false,
        }
    }

    fn sign_in(access: &str, refresh: &str, expires_at: u64) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("access_token".into(), access.into()),
            ("refresh_token".into(), refresh.into()),
            ("expires_at".into(), expires_at.to_string()),
        ])
    }

    /// A stored sign-in in a vault of its own.
    struct Stored {
        config: bcode_config::BcodeConfig,
        _directory: tempfile::TempDir,
    }

    impl Stored {
        fn new(credentials: BTreeMap<String, String>) -> Self {
            let directory = tempfile::tempdir().expect("directory");
            let vault = directory.path().join("vault");
            let config = toml::from_str(&format!(
                r#"
                [auth.profiles.plan]
                backend = "sshenv"
                provider_id = "service"
                owner_plugin_id = "bcode.service"
                scheme = "app"
                [auth.profiles.plan.settings]
                vault = {vault:?}
                device_seal = "off"
                [auth.profiles.plan.map]
                access_token = {{ env = "TEST_ACCESS_TOKEN" }}
                refresh_token = {{ env = "TEST_REFRESH_TOKEN" }}
                expires_at = {{ env = "TEST_EXPIRES_AT" }}
                [plugins.config."bcode.auth-broker".credential_grants.plan]
                provider_id = "service"
                owner_plugin_id = "bcode.service"
                auth_profile = "plan"
                credential = "access_token"
                "#
            ))
            .expect("config");
            let grant = Grant {
                provider_id: "service".into(),
                owner_plugin_id: "bcode.service".into(),
                auth_profile: "plan".into(),
                credential: "access_token".into(),
            };
            let initial = SignIn {
                grant,
                method_id: Some("app".into()),
                credentials,
            };
            store(&config, &[method()], &initial).expect("stored");
            Self {
                config,
                _directory: directory,
            }
        }

        async fn read(
            &self,
            refused: Option<&str>,
            answer: Option<(AuthRenewStatus, BTreeMap<String, String>)>,
        ) -> (ServiceOutcome, Option<String>) {
            let mut exchanged = None;
            let resolution = resolve_with(
                self.config.clone(),
                "bcode.auth-broker",
                request("plan", refused),
                NOW,
                |_, _| vec![method()],
                async |owner, request| {
                    assert_eq!(owner, "bcode.service");
                    exchanged = request.credentials.get("refresh_token").cloned();
                    answer.map(|(status, credentials)| AuthRenewResponse {
                        schema_version: AUTH_FLOW_SCHEMA_VERSION,
                        status,
                        credentials,
                    })
                },
            )
            .await;
            (resolution, exchanged)
        }
    }

    fn value(outcome: &ServiceOutcome) -> String {
        let ServiceOutcome::Responded { response } = outcome else {
            panic!("no credential: {outcome:?}");
        };
        bcode_plugin_sdk::decode_endpoint_response_payload::<contract::client::ReadEndpoint>(
            response,
        )
        .expect("credential")
        .value
    }

    #[tokio::test]
    async fn an_expiring_or_refused_sign_in_is_renewed_and_stored() {
        let stored = Stored::new(sign_in("a1", "r1", NOW + 3600));
        let (current, exchanged) = stored.read(None, None).await;
        assert_eq!((value(&current).as_str(), exchanged), ("a1", None));

        let next = (AuthRenewStatus::Renewed, sign_in("a2", "r2", NOW + 60));
        let (renewed, exchanged) = stored.read(Some("a1"), Some(next)).await;
        assert_eq!(value(&renewed), "a2");
        assert_eq!(exchanged.as_deref(), Some("r1"));

        // The rotated token came back out of storage, and the new one is already expiring.
        let next = (AuthRenewStatus::Renewed, sign_in("a3", "r3", NOW + 3600));
        let (renewed, exchanged) = stored.read(None, Some(next)).await;
        assert_eq!(value(&renewed), "a3");
        assert_eq!(exchanged.as_deref(), Some("r2"));

        // A refusal of a token that has since been replaced renews nothing.
        let (current, exchanged) = stored.read(Some("a2"), None).await;
        assert_eq!((value(&current).as_str(), exchanged), ("a3", None));
    }

    #[tokio::test]
    async fn a_failed_renewal_keeps_the_stored_sign_in() {
        let stored = Stored::new(sign_in("a1", "r1", NOW));
        for answer in [None, Some((AuthRenewStatus::Unavailable, BTreeMap::new()))] {
            let (failed, _) = stored.read(None, answer).await;
            assert_eq!(code(&failed), "credential_temporarily_unavailable");
        }
        let refused = Some((AuthRenewStatus::SignInRequired, BTreeMap::new()));
        let (failed, exchanged) = stored.read(None, refused).await;
        assert_eq!(code(&failed), "credential_unavailable");
        assert_eq!(exchanged.as_deref(), Some("r1"));
    }

    #[tokio::test]
    async fn a_plugin_reads_only_the_credentials_granted_to_it() {
        for grant in ["openai", "variable"] {
            let granted = read("bcode.auth-broker", grant).await;
            assert_eq!(Some(value(&granted)), std::env::var("PATH").ok(), "{grant}");
        }
        assert_eq!(
            code(&read("bcode.other", "openai").await),
            "credential_not_granted"
        );
        assert_eq!(
            code(&read("bcode.auth-broker", "anthropic").await),
            "credential_not_granted"
        );
        for grant in ["missing", "unset"] {
            assert_eq!(
                code(&read("bcode.auth-broker", grant).await),
                "credential_unavailable",
                "{grant}"
            );
        }
    }

    #[tokio::test]
    async fn a_granted_file_is_read_each_time_and_only_when_it_is_private() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("key");
        let config = format!(
            "[plugins.config.\"bcode.auth-broker\".credential_grants.key]\nfile = {file:?}"
        );
        let read = async || {
            resolve_with(
                toml::from_str(&config).expect("config"),
                "bcode.auth-broker",
                request("key", None),
                NOW,
                |_, _| Vec::new(),
                async |_, _| panic!("a stored key is never renewed"),
            )
            .await
        };
        assert_eq!(code(&read().await), "credential_unavailable");
        for key in ["first", "second"] {
            let _ = std::fs::remove_file(&file);
            let options = bcode_confined_fs::OpenOptions::new()
                .write(true)
                .private(true)
                .creation(bcode_confined_fs::Creation::New);
            let mut created = bcode_confined_fs::open_file_path(&file, options).expect("file");
            std::io::Write::write_all(&mut created, format!("{key}\n").as_bytes()).expect("key");
            assert_eq!(value(&read().await), key);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let shared = std::fs::Permissions::from_mode(0o644);
            std::fs::set_permissions(&file, shared).expect("permissions");
            assert_eq!(code(&read().await), "credential_unavailable");
        }
    }

    #[test]
    fn only_a_plugin_with_grants_counts_as_granted() {
        let config = toml::from_str(CONFIG).expect("config");
        assert!(granted(&config, "bcode.auth-broker"));
        assert!(!granted(&config, "bcode.other"));
    }
}
