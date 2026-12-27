//! "Sign in with `ChatGPT`" for open-source apps, `OpenAI`'s documented way for an app to use the
//! owner's plan at `api.openai.com`.
//!
//! The auth broker uses this sign-in for the owner's machines. It is separate from the Codex
//! sign-in, which Bcode's own model turns use. Protocol:
//! <https://developers.openai.com/siwc/token-sharing-open-source/sign-in>.
use super::{
    OPENAI_BROWSER_MAX_POLLS, OPENAI_BROWSER_PROMPT_ID, OPENAI_BROWSER_WAIT_MILLIS,
    parse_oauth_callback_values, pct_encode, poll_oauth_listeners, random_urlsafe,
    unix_timestamp_secs,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bcode_provider_auth_models::{
    AUTH_FLOW_SCHEMA_VERSION, AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthCredentialStorage,
    AuthDiagnostic, AuthDiagnosticSeverity, AuthFlowEffect, AuthFlowOperation, AuthFlowRequest,
    AuthFlowResponse, AuthFlowStatus, AuthMethodContribution, AuthProviderContribution,
    AuthRenewRequest, AuthRenewResponse, AuthRenewStatus,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::Duration,
};

/// Auth provider this sign-in is registered as.
pub const PROVIDER: &str = "chatgpt";
/// Its only method.
pub const METHOD: &str = "app";

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const KEYS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Client identifier that asks for a registration; the callback returns the issued one.
const NEW_REGISTRATION: &str = "dynamic_agent_client";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const REGISTRATIONS_FILE: &str = "chatgpt-app-registrations.json";
/// Token endpoint errors that no retry can fix.
const REFUSALS: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// Whether a request is for this sign-in.
pub fn is_method(provider_id: &str, method_id: &str) -> bool {
    provider_id == PROVIDER && method_id == METHOD
}

/// The registered provider.
pub fn contribution() -> AuthProviderContribution {
    AuthProviderContribution {
        purpose: bcode_provider_auth_models::AuthProviderPurpose::AuthBroker,
        external_sources: Vec::new(),
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: PROVIDER.to_owned(),
        display_name: "ChatGPT plan for the auth broker".to_owned(),
        methods: vec![AuthMethodContribution::Interactive {
            method_id: METHOD.to_owned(),
            display_name: "Continue with ChatGPT".to_owned(),
            credentials: [
                ("access_token", "BCODE_CHATGPT_APP_ACCESS_TOKEN"),
                ("refresh_token", "BCODE_CHATGPT_APP_REFRESH_TOKEN"),
                ("id_token", "BCODE_CHATGPT_APP_ID_TOKEN"),
                ("expires_at", "BCODE_CHATGPT_APP_EXPIRES_AT"),
                ("client_id", "BCODE_CHATGPT_APP_CLIENT_ID"),
            ]
            .map(|(credential_id, storage_key)| AuthCredentialStorage {
                credential_id: credential_id.to_owned(),
                storage_key: storage_key.to_owned(),
            })
            .into(),
            supports_revocation: false,
        }],
    }
}

/// Non-secret identifiers `OpenAI` asks an app to reuse: one for this host, and the client issued
/// to each sign-in.
#[derive(Default, Serialize, Deserialize)]
struct Registrations {
    host_id: String,
    #[serde(default)]
    clients: BTreeMap<String, String>,
}

impl Registrations {
    fn load(file: &Path) -> Result<Self, String> {
        match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| format!("{} is damaged; remove it to register again", file.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut bytes = [0_u8; 16];
                bytes.copy_from_slice(
                    &URL_SAFE_NO_PAD
                        .decode(random_urlsafe(16)?)
                        .map_err(|error| error.to_string())?,
                );
                // UUID version 4, variant 1.
                bytes[6] = (bytes[6] & 0x0f) | 0x40;
                bytes[8] = (bytes[8] & 0x3f) | 0x80;
                let hex = format!("{:032x}", u128::from_be_bytes(bytes));
                let registrations = Self {
                    host_id: format!(
                        "urn:uuid:{}-{}-{}-{}-{}",
                        &hex[..8],
                        &hex[8..12],
                        &hex[12..16],
                        &hex[16..20],
                        &hex[20..]
                    ),
                    clients: BTreeMap::new(),
                };
                registrations.save(file)?;
                Ok(registrations)
            }
            Err(error) => Err(format!("{} is unreadable: {error}", file.display())),
        }
    }

    fn save(&self, file: &Path) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let staged = file.with_extension("new");
            std::fs::write(&staged, serde_json::to_vec(self)?)?;
            std::fs::rename(staged, file)
        };
        write().map_err(|error| format!("could not save {}: {error}", file.display()))
    }
}

/// Where the protocol's endpoints are; tests replace them.
#[derive(Clone)]
pub struct Endpoints {
    token: String,
    keys: String,
    registrations: PathBuf,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            token: TOKEN_URL.to_owned(),
            keys: KEYS_URL.to_owned(),
            registrations: bcode_config::default_state_dir().join(REGISTRATIONS_FILE),
        }
    }
}

/// A sign-in waiting for the browser.
pub struct Pending {
    profile: String,
    state: String,
    nonce: String,
    verifier: String,
    redirect_uri: String,
    /// The client this profile already has, if it signed in before.
    client_id: Option<String>,
    listener: Vec<TcpListener>,
    polls: u16,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    expires_in: u64,
}

enum TokenError {
    /// The service refused the grant itself.
    Refused,
    /// Anything a later attempt may get past.
    Unavailable,
}

fn client() -> Result<Client, String> {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("HTTP client unavailable: {error}"))
}

/// Post one grant to the token endpoint.
async fn exchange(endpoint: &str, grant: &[(&str, &str)]) -> Result<TokenResponse, TokenError> {
    let response = client()
        .map_err(|_| TokenError::Unavailable)?
        .post(endpoint)
        .form(grant)
        .send()
        .await
        .map_err(|_| TokenError::Unavailable)?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|_| TokenError::Unavailable)?;
    if status.is_success() {
        return serde_json::from_slice(&body).map_err(|_| TokenError::Unavailable);
    }
    // The code is either `error` itself or `error.code`.
    let body = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
    let refused = [&body["error"], &body["error"]["code"], &body["code"]]
        .into_iter()
        .filter_map(serde_json::Value::as_str)
        .any(|code| REFUSALS.contains(&code));
    Err(if refused {
        TokenError::Refused
    } else {
        TokenError::Unavailable
    })
}

impl TokenResponse {
    fn plan_granted(&self) -> bool {
        self.scope
            .as_deref()
            .is_some_and(|scope| scope.split(' ').any(|scope| scope == PLAN_SCOPE))
    }

    fn credentials(self, client_id: &str) -> BTreeMap<String, String> {
        let expires_at = unix_timestamp_secs().saturating_add(self.expires_in);
        let mut credentials = BTreeMap::from([
            ("access_token".to_owned(), self.access_token),
            ("refresh_token".to_owned(), self.refresh_token),
            ("expires_at".to_owned(), expires_at.to_string()),
            ("client_id".to_owned(), client_id.to_owned()),
        ]);
        if let Some(id_token) = self.id_token {
            credentials.insert("id_token".to_owned(), id_token);
        }
        credentials
    }
}

/// Check that the ID token is `OpenAI`'s, for this client and this attempt.
async fn verify_identity(
    keys_url: &str,
    id_token: &str,
    client_id: &str,
    nonce: &str,
) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Claims {
        nonce: Option<String>,
    }
    const INVALID: &str = "OpenAI returned an identity that could not be verified";
    let keys = async {
        client()
            .ok()?
            .get(keys_url)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<JwkSet>()
            .await
            .ok()
    }
    .await
    .ok_or("OpenAI's signing keys could not be fetched")?;
    let key = jsonwebtoken::decode_header(id_token)
        .ok()
        .and_then(|header| header.kid)
        .and_then(|kid| keys.find(&kid).cloned())
        .and_then(|key| DecodingKey::from_jwk(&key).ok())
        .ok_or(INVALID)?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[ISSUER]);
    validation.set_audience(&[client_id]);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    let claims = jsonwebtoken::decode::<Claims>(id_token, &key, &validation)
        .map_err(|_| INVALID)?
        .claims;
    if claims.nonce.as_deref() != Some(nonce) {
        return Err(INVALID.to_owned());
    }
    Ok(())
}

const fn response(status: AuthFlowStatus, state: Option<String>) -> AuthFlowResponse {
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status,
        state,
        effects: Vec::new(),
        credentials: BTreeMap::new(),
        diagnostics: Vec::new(),
    }
}

fn waiting(state_id: String, mut effects: Vec<AuthFlowEffect>) -> AuthFlowResponse {
    effects.push(AuthFlowEffect::PasteInput {
        prompt_id: OPENAI_BROWSER_PROMPT_ID.to_owned(),
        message: "Signing in from another computer? Approve there, then copy the address of the \
                  page it lands on (it starts with http://127.0.0.1 and will not load) and paste \
                  it here."
            .to_owned(),
    });
    effects.push(AuthFlowEffect::Wait {
        millis: OPENAI_BROWSER_WAIT_MILLIS,
    });
    AuthFlowResponse {
        effects,
        ..response(AuthFlowStatus::Pending, Some(state_id))
    }
}

/// What arrived for a sign-in since the last step.
enum Callback {
    /// The browser's answer. The sign-in is no longer in progress.
    Received(Pending, BTreeMap<String, String>),
    /// Nothing usable yet, with anything to tell the user.
    Waiting(Vec<AuthFlowEffect>),
}

/// Browser sign-ins in progress, by the opaque state the host hands back.
#[derive(Default)]
pub struct SignIns(BTreeMap<String, Pending>);

impl SignIns {
    /// Forget every sign-in in progress.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn begin(
        &mut self,
        profile: String,
        endpoints: &Endpoints,
    ) -> Result<AuthFlowResponse, String> {
        let registrations = Registrations::load(&endpoints.registrations)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|error| format!("could not listen for the browser: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("could not listen for the browser: {error}"))?
            .port();
        let pending = Pending {
            state: random_urlsafe(32)?,
            nonce: random_urlsafe(32)?,
            verifier: random_urlsafe(32)?,
            redirect_uri: format!("http://127.0.0.1:{port}/auth/callback"),
            client_id: registrations.clients.get(&profile).cloned(),
            listener: vec![listener],
            polls: 0,
            profile,
        };
        let url = pending.authorize_url(&registrations.host_id);
        let state_id = random_urlsafe(24)?;
        self.0.insert(state_id.clone(), pending);
        Ok(waiting(state_id, vec![AuthFlowEffect::OpenBrowser { url }]))
    }

    /// The callback of a sign-in, once the browser or the user delivered it.
    fn callback(&mut self, state_id: &str, pasted: Option<&str>) -> Result<Callback, String> {
        let pending = self
            .0
            .get_mut(state_id)
            .ok_or("this sign-in is unknown or has expired")?;
        pending.polls = pending.polls.saturating_add(1);
        if pending.polls > OPENAI_BROWSER_MAX_POLLS {
            self.0.remove(state_id);
            return Err("sign-in timed out".to_owned());
        }
        let received = match pasted.map(str::trim).filter(|value| !value.is_empty()) {
            // A mistaken paste must not end a sign-in that can still complete.
            Some(pasted) => match parse_oauth_callback_values(pasted, &pending.state) {
                Ok(values) => Some(values),
                Err(error) => {
                    return Ok(Callback::Waiting(vec![AuthFlowEffect::Message {
                        message: format!("That address did not complete sign-in ({error})."),
                    }]));
                }
            },
            None => match poll_oauth_listeners(&pending.listener, &pending.state) {
                Ok(values) => values,
                Err(error) => {
                    self.0.remove(state_id);
                    return Err(error);
                }
            },
        };
        let Some(values) = received else {
            return Ok(Callback::Waiting(Vec::new()));
        };
        let pending = self.0.remove(state_id).ok_or("this sign-in has expired")?;
        Ok(Callback::Received(pending, values))
    }
}

impl Pending {
    fn authorize_url(&self, host_id: &str) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()));
        let mut parameters = vec![
            (
                "client_id",
                self.client_id.as_deref().unwrap_or(NEW_REGISTRATION),
            ),
            ("ext_agent_host_id", host_id),
            ("response_type", "code"),
            ("redirect_uri", &self.redirect_uri),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", &self.state),
            ("nonce", &self.nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        if self.client_id.is_none() {
            parameters.push(("agent_name_hint", "Bcode"));
        }
        let query = parameters
            .into_iter()
            .map(|(name, value)| format!("{name}={}", pct_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{AUTHORIZE_URL}?{query}")
    }

    async fn complete(
        self,
        callback: &BTreeMap<String, String>,
        endpoints: &Endpoints,
    ) -> Result<AuthFlowResponse, String> {
        let issued = callback
            .get("client_id")
            .filter(|id| *id != NEW_REGISTRATION);
        let client_id = match (&self.client_id, issued) {
            (Some(known), Some(issued)) if known != issued => {
                return Err("OpenAI answered for a different registration".to_owned());
            }
            (Some(known), _) => known,
            (None, Some(issued)) => issued,
            (None, None) => return Err("OpenAI did not complete the registration".to_owned()),
        };
        let code = callback.get("code").ok_or("the callback has no code")?;
        let tokens = exchange(
            &endpoints.token,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect_uri),
                ("resource", RESOURCE),
            ],
        )
        .await
        .map_err(|error| match error {
            TokenError::Refused => "OpenAI refused the sign-in; try again",
            TokenError::Unavailable => "OpenAI could not be reached to finish the sign-in",
        })?;
        let id_token = tokens
            .id_token
            .as_deref()
            .ok_or("OpenAI sent no identity")?;
        verify_identity(&endpoints.keys, id_token, client_id, &self.nonce).await?;
        // Keep the registration even without the plan permission: the next attempt reuses it.
        let mut registrations = Registrations::load(&endpoints.registrations)?;
        registrations
            .clients
            .insert(self.profile, client_id.clone());
        registrations.save(&endpoints.registrations)?;
        if !tokens.plan_granted() {
            return Err(
                "sign-in worked, but using your ChatGPT plan was not allowed. Sign in \
                        again and allow it"
                    .to_owned(),
            );
        }
        Ok(AuthFlowResponse {
            effects: vec![AuthFlowEffect::Message {
                message: "Signed in with ChatGPT. App limits: https://chatgpt.com/settings/usage"
                    .to_owned(),
            }],
            credentials: tokens.credentials(client_id),
            ..response(AuthFlowStatus::Succeeded, None)
        })
    }
}

/// Run one step of the browser sign-in.
pub async fn flow(
    request: AuthFlowRequest,
    endpoints: &Endpoints,
    sign_ins: &Mutex<SignIns>,
) -> AuthFlowResponse {
    step(request, endpoints, sign_ins)
        .await
        .unwrap_or_else(|message| AuthFlowResponse {
            diagnostics: vec![AuthDiagnostic {
                code: "chatgpt_sign_in_failed".to_owned(),
                severity: AuthDiagnosticSeverity::Error,
                message,
                remediation: None,
            }],
            ..response(AuthFlowStatus::Failed, None)
        })
}

async fn step(
    request: AuthFlowRequest,
    endpoints: &Endpoints,
    sign_ins: &Mutex<SignIns>,
) -> Result<AuthFlowResponse, String> {
    const MISSING: &str = "missing sign-in state";
    let sign_ins = || sign_ins.lock().unwrap_or_else(PoisonError::into_inner);
    match request.operation {
        AuthFlowOperation::Begin => sign_ins().begin(request.profile, endpoints),
        AuthFlowOperation::Continue => {
            let state_id = request.state.ok_or(MISSING)?;
            let pasted = request
                .input
                .filter(|input| input.prompt_id == OPENAI_BROWSER_PROMPT_ID)
                .map(|input| input.value);
            let callback = sign_ins().callback(&state_id, pasted.as_deref())?;
            match callback {
                Callback::Received(pending, values) => pending.complete(&values, endpoints).await,
                Callback::Waiting(effects) => Ok(waiting(state_id, effects)),
            }
        }
        AuthFlowOperation::Cancel => {
            sign_ins().0.remove(&request.state.ok_or(MISSING)?);
            Ok(response(AuthFlowStatus::Cancelled, None))
        }
    }
}

/// Exchange the refresh token once.
pub async fn renew(request: &AuthRenewRequest, endpoints: &Endpoints) -> AuthRenewResponse {
    let answer = |status, credentials| AuthRenewResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status,
        credentials,
    };
    let credential = |id: &str| {
        request
            .credentials
            .get(id)
            .filter(|value| !value.is_empty())
    };
    let (Some(client_id), Some(refresh_token)) =
        (credential("client_id"), credential("refresh_token"))
    else {
        return answer(AuthRenewStatus::SignInRequired, BTreeMap::new());
    };
    let grant = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("refresh_token", refresh_token),
        ("resource", RESOURCE),
    ];
    match exchange(&endpoints.token, &grant).await {
        Ok(tokens) => {
            let mut credentials = tokens.credentials(client_id);
            // The ID token names the account at the next sign-in, and may not be sent again.
            if let Some(id_token) = credential("id_token") {
                credentials
                    .entry("id_token".to_owned())
                    .or_insert_with(|| id_token.clone());
            }
            answer(AuthRenewStatus::Renewed, credentials)
        }
        Err(TokenError::Refused) => answer(AuthRenewStatus::SignInRequired, BTreeMap::new()),
        Err(TokenError::Unavailable) => answer(AuthRenewStatus::Unavailable, BTreeMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use bcode_provider_auth_models::AuthFlowInput;
    use std::io::{Read as _, Write as _};

    /// A key made for these tests only.
    const KEY: &str = "MIIEpQIBAAKCAQEAtoheEvt7T1Ae1QDi4eBXSxv449CRbTb2H5DcHyCbOz9cdND5H78gN2/+KnMPZe1MWDzwb5x1\
         YWt6VZ5Kv8fozwERxx+1qT1aodvsJS6dQjA/Z0jIcMLav+60w9gQhiaETtMHlRPn7pGmx57oCC1zlRPWA0e9+FsA\
         L2ZMfPX99oacftTyPVnCuBfpr99oJ6oa0iJvZA60iWJGrGTmZaUHtXNC5PaT74XnDlwiQ40iiSkk/MKVU6QQvZLi\
         2Npzr7DcSOsOB9ouShd8JWeFkXf/HSDcf8xq/rqY41UW5eWPd1JcS9xhWT5x/dcng6lnZBLtXlnAfCvZcZNXJtqP\
         IF8vBQIDAQABAoIBAA4lAhk5eKQ8Qq9h2rMDNfCBkedhdat/a1Il4RDeb3kHX2xD91Ig9uek247BjMtquJRL4Jvd\
         hXEPqZKx6fvzi1RjMlP6XpLnSLsrNiDpfFExOPCRgMrQJrBh2Ismlp02peEP1FIWkU345nIom7VqhD7koxxs9kkl\
         EB4cMMgsLcppIX3LsJITbEjJDCy6lYg007wW6X7JpOedBAFtoSx18pFNhNcxZa3BxQZAfAzc8D0HwUqVA6MUiAXn\
         ZcDxMxDmFSvkdXS0WMuAJPDKGYboz9raV/Yd6qr6/eL+WnDWHVztSqH+f3yDqinSD0zF14VxxTqmhehDT7amxNkS\
         XKdAon8CgYEA2Dnei7NmSRRCMfMytN+nCceyOLPlmmYIzwN3VGfqIqUw6MeuEDjm3XiOWOVnoKUaF9nxa2Glgdzp\
         9tdOsCmKKZIkWRLdHXTpFAsgC2bvlaMxzAa8n+mbM3yu9o88bcvdvxBBgd1JdcID1aplWYmRJc/aHl/71935S30W\
         6NfELscCgYEA2Bve0OmtY5nWUxuH0DOAtoLbZzi1276WNCplSRiEH9o99ZBUMMiRvZfYToebr2lQcLN/3nQkDpDX\
         hEXz6FE9Z1RFcRLXIiFtZSg3FBaauOMAIxNeVzk7evoBnwfrbxhhdLcS/2RolqLMiKBFk6YRO82FlBt4hSUU8RSl\
         JBkBV9MCgYEAm/2jv8U9FZu35bE9858mMrgOqzmdezYBRNeLTylokHX8QvNLcAidBUnj594YVJzHpk1lDcL0VCu7\
         3oiWDCDru/HipyAkxQuC2yLri05HqfyCAF8b1YICpbJdxyKuxcc9wolHuRib1oiRm6PCWkYUoOLCyQcV+TX6k6s6\
         y+BdeCECgYEAlvn5kyf9ezzpL4xnOHwSqu8Girliy479bppDwmo/O+WDLcBUIPSuZK7lbg9tI4HGscWlSmsHGan0\
         9rLMMHw5EqwcC1/nLi/+NhJ/UChulUX5PYf1e6g/Nq3cXhbxUt7MjvarbgLe0oYPsE+P7BOzrHzrmkoKy7HZTIdo\
         y6wwdQMCgYEAuq7tJgJb2N1j8Gl+pKxP92xWfRkAleg3i0Bh9tmP+STMe5wB4O88cP0tac3zpedOfsD7hByEaWrA\
         W3RoI5km737HQPugHCvpI7NDq58KVWSYaUG7JFdQ9Txoo5plioOBQp3S6NmuR80eUImQT5thwpOnznMDoCu3qlEt\
         RjBgK4k=";
    const MODULUS: &str = "toheEvt7T1Ae1QDi4eBXSxv449CRbTb2H5DcHyCbOz9cdND5H78gN2_-KnMPZe1MWDzwb5x1YWt6VZ5Kv8fozwER\
         xx-1qT1aodvsJS6dQjA_Z0jIcMLav-60w9gQhiaETtMHlRPn7pGmx57oCC1zlRPWA0e9-FsAL2ZMfPX99oacftTy\
         PVnCuBfpr99oJ6oa0iJvZA60iWJGrGTmZaUHtXNC5PaT74XnDlwiQ40iiSkk_MKVU6QQvZLi2Npzr7DcSOsOB9ou\
         Shd8JWeFkXf_HSDcf8xq_rqY41UW5eWPd1JcS9xhWT5x_dcng6lnZBLtXlnAfCvZcZNXJtqPIF8vBQ";

    /// Answer each path with one body, and collect the forms posted to it.
    fn serve(
        answers: impl Fn(&str, &str) -> (u16, String) + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let origin = format!("http://{}", listener.local_addr().expect("address"));
        let (sender, forms) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("stream");
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                let (path, body) = loop {
                    let read = stream.read(&mut buffer).expect("read");
                    assert_ne!(read, 0, "the request ended early");
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, value)| value.trim().parse().expect("length"));
                    if body.len() >= length {
                        let path = head.split(' ').nth(1).expect("path").to_owned();
                        break (path, body.to_owned());
                    }
                };
                let (status, answer) = answers(&path, &body);
                let _ = sender.send(body);
                write!(
                    stream,
                    "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .expect("answer");
            }
        });
        (origin, forms)
    }

    fn id_token(audience: &str, nonce: &str) -> String {
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("test".into());
        let claims = serde_json::json!({
            "iss": ISSUER, "aud": audience, "sub": "user", "nonce": nonce,
            "exp": unix_timestamp_secs() + 600,
        });
        let key = jsonwebtoken::EncodingKey::from_rsa_der(&STANDARD.decode(KEY).expect("key"));
        jsonwebtoken::encode(&header, &claims, &key).expect("token")
    }

    fn keys() -> String {
        serde_json::json!({"keys": [{
            "kty": "RSA", "kid": "test", "alg": "RS256", "use": "sig", "n": MODULUS, "e": "AQAB",
        }]})
        .to_string()
    }

    fn request(operation: AuthFlowOperation, state: Option<String>) -> AuthFlowRequest {
        AuthFlowRequest {
            schema_version: AUTH_FLOW_SCHEMA_VERSION,
            provider_id: PROVIDER.into(),
            method_id: METHOD.into(),
            profile: "work".into(),
            operation,
            state,
            input: None,
            verify: false,
            revoke: false,
        }
    }

    fn parameters(url: &str) -> BTreeMap<String, String> {
        let url = reqwest::Url::parse(url).expect("url");
        url.query_pairs().into_owned().collect()
    }

    /// Sign in once. Returns what the browser was sent and the final response.
    async fn sign_in(
        endpoints: &Endpoints,
        issued: Option<&str>,
        paste: bool,
        nonce: &Mutex<String>,
    ) -> (BTreeMap<String, String>, AuthFlowResponse) {
        let sign_ins = Mutex::default();
        let begun = flow(
            request(AuthFlowOperation::Begin, None),
            endpoints,
            &sign_ins,
        )
        .await;
        begun.validate().expect("valid step");
        let AuthFlowEffect::OpenBrowser { url } = &begun.effects[0] else {
            panic!("browser first");
        };
        let sent = parameters(url);
        nonce.lock().expect("nonce").clone_from(&sent["nonce"]);
        let issued = issued.map_or_else(String::new, |id| format!("&client_id={id}"));
        let callback = format!(
            "{}?code=granted&state={}{issued}",
            sent["redirect_uri"], sent["state"]
        );
        let mut next = request(AuthFlowOperation::Continue, begun.state);
        if paste {
            next.input = Some(AuthFlowInput {
                prompt_id: OPENAI_BROWSER_PROMPT_ID.into(),
                value: callback,
            });
        } else {
            let waiting = flow(next.clone(), endpoints, &sign_ins).await;
            assert_eq!(waiting.status, AuthFlowStatus::Pending);
            let browser = tokio::spawn(reqwest::get(callback));
            // The host asks again until the browser has arrived.
            let done = loop {
                let step = flow(next.clone(), endpoints, &sign_ins).await;
                if step.status != AuthFlowStatus::Pending {
                    break step;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert!(browser.await.expect("browser").is_ok());
            return (sent, done);
        }
        (sent, flow(next, endpoints, &sign_ins).await)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signing_in_registers_once_and_then_reuses_the_registration() {
        let nonce = std::sync::Arc::new(Mutex::new(String::new()));
        let current = std::sync::Arc::clone(&nonce);
        let (origin, forms) = serve(move |path, _| {
            let body = if path == "/keys" {
                keys()
            } else {
                serde_json::json!({
                    "access_token": "access", "refresh_token": "refresh", "expires_in": 3600,
                    "id_token": id_token("oaiapp_1", &current.lock().expect("nonce")),
                    "scope": SCOPE,
                })
                .to_string()
            };
            (200, body)
        });
        let directory = tempfile::tempdir().expect("directory");
        let endpoints = Endpoints {
            token: format!("{origin}/token"),
            keys: format!("{origin}/keys"),
            registrations: directory.path().join("registrations.json"),
        };

        let (first, done) = sign_in(&endpoints, Some("oaiapp_1"), false, &nonce).await;
        done.validate().expect("valid result");
        assert_eq!(
            done.status,
            AuthFlowStatus::Succeeded,
            "{:?}",
            done.diagnostics
        );
        assert_eq!(done.credentials["client_id"], "oaiapp_1");
        assert_eq!(done.credentials["refresh_token"], "refresh");
        assert_eq!(first["client_id"], NEW_REGISTRATION);
        assert_eq!(first["agent_name_hint"], "Bcode");
        assert!(first["ext_agent_host_id"].starts_with("urn:uuid:"));
        let form = forms.recv().expect("form");
        for part in [
            "client_id=oaiapp_1",
            "code=granted",
            "code_verifier=",
            "resource=",
        ] {
            assert!(form.contains(part), "{part}");
        }

        let (second, done) = sign_in(&endpoints, None, true, &nonce).await;
        assert_eq!(
            done.status,
            AuthFlowStatus::Succeeded,
            "{:?}",
            done.diagnostics
        );
        assert_eq!(second["client_id"], "oaiapp_1");
        assert_eq!(second["ext_agent_host_id"], first["ext_agent_host_id"]);
        assert!(!second.contains_key("agent_name_hint"));

        let (_, foreign) = sign_in(&endpoints, Some("oaiapp_2"), true, &nonce).await;
        assert_eq!(foreign.status, AuthFlowStatus::Failed);
        assert!(foreign.credentials.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unverified_identity_or_missing_plan_permission_yields_no_credentials() {
        for (audience, scope) in [("another-client", SCOPE), ("oaiapp_1", "openid profile")] {
            let nonce = std::sync::Arc::new(Mutex::new(String::new()));
            let current = std::sync::Arc::clone(&nonce);
            let (origin, _forms) = serve(move |path, _| {
                let body = if path == "/keys" {
                    keys()
                } else {
                    serde_json::json!({
                        "access_token": "access", "refresh_token": "refresh", "expires_in": 3600,
                        "id_token": id_token(audience, &current.lock().expect("nonce")),
                        "scope": scope,
                    })
                    .to_string()
                };
                (200, body)
            });
            let directory = tempfile::tempdir().expect("directory");
            let endpoints = Endpoints {
                token: format!("{origin}/token"),
                keys: format!("{origin}/keys"),
                registrations: directory.path().join("registrations.json"),
            };
            let (_, done) = sign_in(&endpoints, Some("oaiapp_1"), true, &nonce).await;
            assert_eq!(done.status, AuthFlowStatus::Failed);
            assert!(done.credentials.is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renewal_replaces_the_tokens_and_tells_refusal_from_an_outage() {
        let answers = [
            (
                200,
                r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#,
                AuthRenewStatus::Renewed,
            ),
            (
                400,
                r#"{"error":"invalid_grant"}"#,
                AuthRenewStatus::SignInRequired,
            ),
            (
                401,
                r#"{"error":{"code":"refresh_token_reused"}}"#,
                AuthRenewStatus::SignInRequired,
            ),
            (503, "busy", AuthRenewStatus::Unavailable),
            (
                429,
                r#"{"error":"slow_down"}"#,
                AuthRenewStatus::Unavailable,
            ),
        ];
        for (status, body, expected) in answers {
            let (origin, forms) = serve(move |_, _| (status, body.to_owned()));
            let endpoints = Endpoints {
                token: origin,
                keys: String::new(),
                registrations: PathBuf::new(),
            };
            let request = AuthRenewRequest {
                schema_version: AUTH_FLOW_SCHEMA_VERSION,
                provider_id: PROVIDER.into(),
                method_id: METHOD.into(),
                credentials: BTreeMap::from([
                    ("client_id".into(), "oaiapp_1".into()),
                    ("refresh_token".into(), "old".into()),
                    ("id_token".into(), "identity".into()),
                ]),
            };
            let renewed = renew(&request, &endpoints).await;
            assert_eq!(renewed.status, expected, "{body}");
            let form = forms.recv().expect("form");
            assert!(form.contains("refresh_token=old") && !form.contains("scope="));
            if expected == AuthRenewStatus::Renewed {
                assert_eq!(renewed.credentials["refresh_token"], "rotated");
                assert_eq!(renewed.credentials["id_token"], "identity");
                assert_eq!(renewed.credentials["client_id"], "oaiapp_1");
            } else {
                assert!(renewed.credentials.is_empty());
            }
        }
    }
}
