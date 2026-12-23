//! Credentials the owner's configuration grants to one plugin.
//!
//! `plugins.config.<plugin>.credential_grants.<name>` names an exact sign-in and one credential
//! of it, or a variable of the host's environment. The host looks the grant up under the calling plugin's own configuration, so a plugin
//! can read only what the owner listed for it, and never learns of other sign-ins.
use bcode_provider_auth_models::{
    AUTH_FLOW_SCHEMA_VERSION, AuthMethodContribution, AuthRenewRequest, AuthRenewResponse,
    AuthRenewStatus, auth_contract, grants_contract as contract,
};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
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
}

/// A credential from the host's environment, for services Bcode has no sign-in for.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Variable {
    /// Name of the variable.
    env: String,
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

fn failed(code: &str, message: &str) -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: code.to_owned(),
        message: message.to_owned(),
    }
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

    fn respond(mut self) -> ToolInvocationServiceResolution {
        let expires_at = self.expires_at();
        let value = self
            .credentials
            .remove(&self.grant.credential)
            .filter(|value| !value.trim().is_empty());
        value.map_or_else(sign_in_required, |value| responded(value, expires_at))
    }
}

fn responded(value: String, expires_at: Option<u64>) -> ToolInvocationServiceResolution {
    serde_json::to_value(contract::CredentialResponse { value, expires_at }).map_or_else(
        |_| failed("response_encoding_failed", "credential response is invalid"),
        |payload| ToolInvocationServiceResolution::Responded { payload },
    )
}

fn sign_in_required() -> ToolInvocationServiceResolution {
    failed(
        "credential_unavailable",
        "the granted sign-in has no usable credential; sign in to it again",
    )
}

fn temporarily_unavailable() -> ToolInvocationServiceResolution {
    failed(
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

/// Read one credential for `caller`, which MUST come from the authenticated outer invocation.
///
/// Do not cancel this: a renewal the service has performed but the host has not stored loses
/// the sign-in.
pub async fn resolve(
    plugins: bcode_plugin::PluginRuntimeHost,
    config: bcode_config::BcodeConfig,
    caller: String,
    request: ToolInvocationServiceRequest,
) -> ToolInvocationServiceResolution {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let owner = plugins.clone();
    let methods = move |provider_id: &str, owner_plugin_id: &str| {
        plugins
            .auth_provider_registry()
            .get(provider_id)
            .filter(|registered| registered.plugin_id == owner_plugin_id)
            .map(|registered| registered.contribution.methods.clone())
            .unwrap_or_default()
    };
    resolve_with(
        config,
        &caller,
        request,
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
    request: ToolInvocationServiceRequest,
    now: u64,
    methods: impl FnOnce(&str, &str) -> Vec<AuthMethodContribution>,
    renew: impl AsyncFnOnce(String, AuthRenewRequest) -> Option<AuthRenewResponse>,
) -> ToolInvocationServiceResolution {
    if request.interface_id != contract::INTERFACE_ID_STR
        || request.operation != contract::OP_READ.as_str()
    {
        return ToolInvocationServiceResolution::Unsupported;
    }
    let Ok(contract::client::ReadRequest { request: input }) =
        serde_json::from_value(request.payload)
    else {
        return failed("invalid_request", "invalid credential request");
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
        None => {
            return failed(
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

    fn request(grant: &str, refused: Option<&str>) -> ToolInvocationServiceRequest {
        ToolInvocationServiceRequest {
            invocation_id: "serve".into(),
            request_id: "read".into(),
            route_id: None,
            interface_id: contract::INTERFACE_ID_STR.into(),
            operation: contract::OP_READ.as_str().into(),
            payload: serde_json::json!({ "request": { "grant": grant, "refused": refused } }),
        }
    }

    async fn read(caller: &str, grant: &str) -> ToolInvocationServiceResolution {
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

    fn code(resolution: &ToolInvocationServiceResolution) -> &str {
        match resolution {
            ToolInvocationServiceResolution::Failed { code, .. } => code,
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
        ) -> (ToolInvocationServiceResolution, Option<String>) {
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

    fn value(resolution: &ToolInvocationServiceResolution) -> &str {
        match resolution {
            ToolInvocationServiceResolution::Responded { payload } => {
                payload["value"].as_str().expect("value")
            }
            other => panic!("no credential: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_expiring_or_refused_sign_in_is_renewed_and_stored() {
        let stored = Stored::new(sign_in("a1", "r1", NOW + 3600));
        let (current, exchanged) = stored.read(None, None).await;
        assert_eq!((value(&current), exchanged), ("a1", None));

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
        assert_eq!((value(&current), exchanged), ("a3", None));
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
            assert_eq!(
                Some(value(&granted)),
                std::env::var("PATH").ok().as_deref(),
                "{grant}"
            );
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

    #[test]
    fn only_a_plugin_with_grants_counts_as_granted() {
        let config = toml::from_str(CONFIG).expect("config");
        assert!(granted(&config, "bcode.auth-broker"));
        assert!(!granted(&config, "bcode.other"));
    }
}
