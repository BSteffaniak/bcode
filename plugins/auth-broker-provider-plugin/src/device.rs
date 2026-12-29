//! This device's own identity at the owner's broker.
//!
//! One private file holds the broker's address, the device's name and its signing key. The device
//! exchanges a signed statement for a token lasting minutes, which works against the relay in
//! place of the real credential.
use crate::{Failure, now};
use jsonwebtoken::{
    Algorithm, EncodingKey, Header,
    jwk::{AlgorithmParameters, Jwk},
};
use rand::TryRngCore as _;
use reqwest::{Client, Method, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Write as _},
    path::Path,
    time::Duration,
};

const FILE_LIMIT: u64 = 4096;
const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
/// Longer than most tools wait for a token.
const LONGEST_WAIT: Duration = Duration::from_mins(10);
const STATEMENT_SECONDS: u64 = 60;
/// PKCS #8 framing of a 32-byte Ed25519 seed (RFC 8410).
const ED25519_PKCS8: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// A device identity. The seed is secret.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    broker_url: String,
    name: String,
    seed: [u8; 32],
    #[serde(skip)]
    waits: bool,
}

#[derive(Serialize)]
struct Statement<'a> {
    iss: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
    jti: String,
}

#[derive(Deserialize)]
struct Token {
    token: String,
}

/// Requests and tokens.
#[derive(Serialize, Deserialize)]
pub struct Used {
    pub requests: u64,
    /// Without `cached_input`.
    pub input: u64,
    /// Input tokens read from a cache.
    pub cached_input: u64,
    pub output: u64,
}

type ByName<T> = BTreeMap<String, T>;
/// By UTC date, machine, credential and model.
pub type Usage = ByName<ByName<ByName<ByName<Used>>>>;

/// How the broker uses one of several keys for a service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyLook {
    /// What the owner calls it.
    pub name: String,
    /// `used` now, `ready` when others are used up, `rests`, or `off` when switching is.
    pub state: String,
    /// Why it rests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Until when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until_unix: Option<u64>,
}

/// A registration as the broker's administration endpoint takes it.
#[derive(Serialize)]
pub struct Registration {
    /// The machine's public key, as its `init` printed it.
    pub public_key: String,
    /// Credentials it may use.
    pub credentials: BTreeSet<String>,
    /// Absolute UNIX-seconds end of its access; `None` for no end.
    pub expires_at: Option<u64>,
    /// Input and output tokens it may use in one UTC day, without cached input; `None` for no
    /// limit.
    pub daily_tokens: Option<u64>,
}

/// The broker's origin without a trailing slash. Plain HTTP is accepted for `127.0.0.1` only.
fn broker_origin(value: &str) -> Result<String, Failure> {
    let url = Url::parse(value).map_err(|_| "invalid_broker_url")?;
    let secure =
        url.scheme() == "https" || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1"));
    if !secure
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid_broker_url");
    }
    Ok(url.origin().ascii_serialization())
}

fn random<const N: usize>() -> Result<[u8; N], Failure> {
    let mut bytes = [0; N];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| "random_source_failed")?;
    Ok(bytes)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// Whether [`Device::relay_url`] could have made this address.
pub(crate) fn is_relay_url(address: &str) -> bool {
    (address.split_once("/v1/relay/")).is_some_and(|(origin, credential)| {
        broker_origin(origin).is_ok_and(|valid| valid == origin) && valid_name(credential)
    })
}

impl Device {
    /// Create the identity in a new private file. An existing file is never replaced.
    ///
    /// # Errors
    /// * The broker URL is not an HTTPS origin (or HTTP on `127.0.0.1`), or the name is invalid
    /// * The file exists or cannot be written
    /// * The system's random source fails
    pub fn create(file: &Path, broker_url: &str, name: &str) -> Result<Self, Failure> {
        if !valid_name(name) {
            return Err("invalid_device_name");
        }
        let device = Self {
            broker_url: broker_origin(broker_url)?,
            name: name.to_owned(),
            seed: random()?,
            waits: false,
        };
        let options = bcode_confined_fs::OpenOptions::new()
            .write(true)
            .private(true)
            .creation(bcode_confined_fs::Creation::New);
        let mut output = bcode_confined_fs::open_file_path(file, options)
            .map_err(|_| "device_file_exists_or_unwritable")?;
        let bytes = serde_json::to_vec(&device).map_err(|_| "device_file_write_failed")?;
        output
            .write_all(&bytes)
            .and_then(|()| output.sync_all())
            .map_err(|_| "device_file_write_failed")?;
        Ok(device)
    }

    /// Read the identity from its private file.
    ///
    /// # Errors
    /// * The file is missing, a symbolic link, damaged, or readable by other users
    pub fn open(file: &Path) -> Result<Self, Failure> {
        let options = bcode_confined_fs::OpenOptions::new().read(true);
        let input = bcode_confined_fs::open_file_path(file, options)
            .map_err(|_| "device_file_unavailable")?;
        if !bcode_confined_fs::is_private(&input).unwrap_or(false) {
            return Err("device_file_not_private");
        }
        let mut bytes = Vec::new();
        input
            .take(FILE_LIMIT)
            .read_to_end(&mut bytes)
            .map_err(|_| "device_file_unavailable")?;
        serde_json::from_slice(&bytes).map_err(|_| "device_file_invalid")
    }

    /// Whether the broker is at a port of this device, which may lead anywhere.
    pub(crate) fn is_local(&self) -> bool {
        self.broker_url.starts_with("http://")
    }

    /// Wait for a broker that this device reaches at a port of its own, for as long as the port is
    /// held and nothing answers there: the computer that leads to the broker may sleep.
    #[must_use]
    pub fn waiting(mut self) -> Self {
        self.waits = self.is_local();
        self
    }

    fn key(&self) -> EncodingKey {
        EncodingKey::from_ed_der(&[ED25519_PKCS8.as_slice(), &self.seed].concat())
    }

    /// The public key an owner registers, base64url without padding.
    ///
    /// # Errors
    /// * The key is unusable
    pub fn public_key(&self) -> Result<String, Failure> {
        match Jwk::from_encoding_key(&self.key(), Algorithm::EdDSA).map(|key| key.algorithm) {
            Ok(AlgorithmParameters::OctetKeyPair(key)) => Ok(key.x),
            _ => Err("device_key_invalid"),
        }
    }

    /// Where the broker relays requests that use `credential`.
    ///
    /// # Errors
    /// * The name is not a valid credential name
    pub fn relay_url(&self, credential: &str) -> Result<String, Failure> {
        if !valid_name(credential) {
            return Err("invalid_credential_name");
        }
        Ok(format!("{}/v1/relay/{credential}", self.broker_url))
    }

    fn statement(&self, now: u64) -> Result<String, Failure> {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(self.name.clone());
        let statement = Statement {
            iss: &self.name,
            aud: &self.broker_url,
            iat: now,
            exp: now + STATEMENT_SECONDS,
            jti: format!("{:032x}", u128::from_be_bytes(random()?)),
        };
        jsonwebtoken::encode(&header, &statement, &self.key()).map_err(|_| "device_key_invalid")
    }

    /// Exchange the device's signature for a short-lived broker token.
    ///
    /// # Errors
    /// * The broker is unreachable or does not admit this device
    /// * The statement cannot be signed
    /// * The broker's answer is another failure, invalid or too large
    pub async fn token(&self) -> Result<String, Failure> {
        let begin = std::time::Instant::now();
        let response = loop {
            // A statement is valid for a short time, so each attempt has its own.
            let request = client()?
                .post(format!("{}/v1/token", self.broker_url))
                .bearer_auth(self.statement(now())?);
            match request.send().await {
                Ok(response) => break response,
                // Without anybody at the port, the connection is refused at once.
                Err(error)
                    if self.waits && error.is_timeout() && begin.elapsed() < LONGEST_WAIT => {}
                Err(_) => return Err("broker_unreachable"),
            }
        };
        let body = accepted(response).await?;
        serde_json::from_slice::<Token>(&body)
            .map(|token| token.token)
            .map_err(|_| "broker_response_invalid")
    }

    /// A short-lived token of a service that needs the real one, such as GitHub.
    ///
    /// # Errors
    /// * The broker is unreachable, or this device may not use `credential`
    /// * The owner must sign in to the service again
    /// * The credential name is invalid or unknown to the broker
    /// * No broker token can be obtained (see [`Self::token`]), or the answer is another failure,
    ///   invalid or too large
    pub async fn service_token(&self, credential: &str) -> Result<String, Failure> {
        if !valid_name(credential) {
            return Err("invalid_credential_name");
        }
        let response = client()?
            .post(format!(
                "{}/v1/credentials/{credential}/token",
                self.broker_url
            ))
            .bearer_auth(self.token().await?)
            .send()
            .await
            .map_err(|_| "broker_unreachable")?;
        if response.status() == StatusCode::FORBIDDEN {
            return Err("broker_does_not_allow_this_credential_or_owner_must_sign_in");
        }
        let body = accepted(response).await?;
        serde_json::from_slice::<Token>(&body)
            .map(|token| token.token)
            .map_err(|_| "broker_response_invalid")
    }

    /// Ask the owner for a credential this device may not use yet.
    ///
    /// # Errors
    /// * The broker is unreachable, or does not offer `credential`
    /// * The credential name is invalid
    /// * No broker token can be obtained (see [`Self::token`]), or the broker refuses the request
    pub async fn request(&self, credential: &str) -> Result<(), Failure> {
        if !valid_name(credential) {
            return Err("invalid_credential_name");
        }
        let path = format!("credentials/{credential}/request");
        self.administer(Method::POST, &path, None).await.map(drop)
    }

    /// Let a machine use one more credential.
    ///
    /// # Errors
    /// * The machine or the credential is unknown, or its name is invalid
    /// * The broker is unreachable, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`]), or the broker refuses the request
    pub async fn allow(&self, name: &str, credential: &str) -> Result<(), Failure> {
        if !valid_name(name) || !valid_name(credential) {
            return Err("invalid_device_or_credential_name");
        }
        let path = format!("machines/{name}/credentials/{credential}");
        self.administer(Method::PUT, &path, None).await.map(drop)
    }

    /// What every machine used, by day, machine, credential and model. The broker keeps the latest
    /// 62 days that had any use.
    ///
    /// # Errors
    /// * The broker is unreachable, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`])
    /// * The broker's answer is another failure, invalid or too large
    pub async fn usage(&self) -> Result<Usage, Failure> {
        #[derive(Deserialize)]
        struct Report {
            days: Usage,
        }
        let body = self.administer(Method::GET, "usage", None).await?;
        serde_json::from_slice::<Report>(&body)
            .map(|report| report.days)
            .map_err(|_| "broker_response_invalid")
    }

    /// How the keys for each service are, the preferred one first. Never any part of a key.
    ///
    /// # Errors
    /// * The broker is unreachable, too old, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`])
    /// * The broker's answer is another failure, invalid or too large
    pub async fn keys(&self) -> Result<BTreeMap<String, Vec<KeyLook>>, Failure> {
        #[derive(Deserialize)]
        struct Report {
            keys: BTreeMap<String, Vec<KeyLook>>,
        }
        let body = self.administer(Method::GET, "keys", None).await?;
        serde_json::from_slice::<Report>(&body)
            .map(|report| report.keys)
            .map_err(|_| "broker_response_invalid")
    }

    async fn administer(
        &self,
        method: Method,
        path: &str,
        body: Option<&Registration>,
    ) -> Result<Vec<u8>, Failure> {
        let mut request = client()?
            .request(method, format!("{}/v1/{path}", self.broker_url))
            .bearer_auth(self.token().await?);
        if let Some(body) = body {
            request = request.json(body);
        }
        accepted(request.send().await.map_err(|_| "broker_unreachable")?).await
    }

    /// The broker's machines, as JSON.
    ///
    /// # Errors
    /// * The broker is unreachable, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`])
    /// * The broker's answer is another failure, invalid or too large
    pub async fn machines(&self) -> Result<String, Failure> {
        let body = self.administer(Method::GET, "machines", None).await?;
        serde_json::from_slice::<serde_json::Value>(&body)
            .and_then(|value| serde_json::to_string_pretty(&value["machines"]))
            .map_err(|_| "broker_response_invalid")
    }

    /// Register a machine, or replace its registration, which ends its current tokens.
    ///
    /// # Errors
    /// * The name or registration is invalid, or names a credential the broker does not offer
    /// * The broker is unreachable, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`]), or the broker's answer is another
    ///   failure
    pub async fn register(&self, name: &str, machine: &Registration) -> Result<(), Failure> {
        if !valid_name(name) {
            return Err("invalid_device_name");
        }
        self.administer(Method::PUT, &format!("machines/{name}"), Some(machine))
            .await
            .map(drop)
    }

    /// End a machine's access at once.
    ///
    /// # Errors
    /// * The machine is unknown, or its name is invalid
    /// * The broker is unreachable, or this device is not an owner
    /// * No broker token can be obtained (see [`Self::token`]), or the broker refuses the request
    pub async fn remove(&self, name: &str) -> Result<(), Failure> {
        if !valid_name(name) {
            return Err("invalid_device_name");
        }
        self.administer(Method::DELETE, &format!("machines/{name}"), None)
            .await
            .map(drop)
    }
}

fn client() -> Result<Client, Failure> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .no_proxy()
        .build()
        .map_err(|_| "broker_transport_failed")
}

async fn accepted(mut response: Response) -> Result<Vec<u8>, Failure> {
    match response.status() {
        StatusCode::OK | StatusCode::NO_CONTENT => {}
        StatusCode::UNAUTHORIZED => return Err("broker_does_not_know_this_device"),
        StatusCode::FORBIDDEN => return Err("broker_owner_required"),
        StatusCode::NOT_FOUND => return Err("broker_name_unknown"),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            return Err("broker_rejected_the_request");
        }
        _ => return Err("broker_unavailable"),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "broker_transport_failed")?
    {
        if body.len() + chunk.len() > RESPONSE_LIMIT {
            return Err("broker_response_too_large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_is_private_and_never_replaced() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("device.json");
        let created = Device::create(&file, "https://broker.example/", "vm-a").expect("device");
        assert!(Device::create(&file, "https://broker.example", "vm-b").is_err());
        let opened = Device::open(&file).expect("open");
        assert_eq!(opened.name, "vm-a");
        assert_eq!(opened.broker_url, "https://broker.example");
        assert_eq!(opened.public_key(), created.public_key());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let shared = std::fs::Permissions::from_mode(0o644);
            std::fs::set_permissions(&file, shared).expect("permissions");
            assert_eq!(Device::open(&file).err(), Some("device_file_not_private"));
        }
    }

    #[test]
    fn statements_verify_with_the_printed_public_key() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("device.json");
        let device = Device::create(&file, "http://127.0.0.1:8080", "vm-a").expect("device");
        let public_key = device.public_key().expect("public key");
        let key = jsonwebtoken::DecodingKey::from_ed_components(&public_key).expect("key");
        let mut validation = jsonwebtoken::Validation::new(Algorithm::EdDSA);
        validation.set_audience(&["http://127.0.0.1:8080"]);
        validation.set_issuer(&["vm-a"]);
        let statement = device.statement(now()).expect("statement");
        let other = device.statement(now()).expect("statement");
        assert_ne!(statement, other, "each statement is used once");
        let claims = jsonwebtoken::decode::<serde_json::Value>(&statement, &key, &validation)
            .expect("verified");
        assert_eq!(claims.header.kid.as_deref(), Some("vm-a"));
    }

    #[test]
    fn brokers_need_https_except_on_loopback() {
        for url in [
            "http://broker.example",
            "http://localhost.example:80",
            "https://user@broker.example",
            "https://broker.example/path",
            "https://broker.example/?a=1",
        ] {
            assert!(broker_origin(url).is_err(), "{url}");
        }
    }
}
