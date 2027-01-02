//! HTTP client for a remote feedback service, with Ed25519 device sign-in and offline outbox
//! flushing.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationBatch, AdjudicationDelivery,
    AdjudicationDeliveryRequest, AdjudicationFailedRequest, AdjudicationStartedRequest,
    AdjudicationTurnEndedRequest, AnswerFeedbackRequest, AttachFeedbackRequest,
    ClaimIntakeSessionRequest, ClearRegressionRequest, DetachFeedbackRequest,
    DetachOccurrenceRequest, EditFeedbackRequest, FeedbackId, FeedbackItem, FeedbackPage,
    FeedbackQuery, FeedbackStats, GetTranscriptRequest, IntakeSession, LeaseAdjudicationRequest,
    LeaseDueTriageRequest, LeaseTriageRequest, LinkFeedbackRequest, MergeFeedbackRequest,
    NoteFeedbackRequest, NoticeQuery, NoticesShownRequest, OccurrenceTranscript, OutboxFlushResult,
    RecordFeedbackRequest, RecordForTriageRequest, ReportFeedbackRequest, ReportId, ReportNotice,
    ReportQuery, ReportReceipt, ResolveFeedbackRequest, SetFeedbackStatusRequest,
    StartedAdjudication, StartedTriage, StartedTriageQuery, StoredReport, TriageFailedRequest,
    TriageFeedbackRequest, TriageLease, TriageStartedRequest, TriageTurnEndedRequest,
    UnmergeFeedbackRequest, UpdateFeedbackRequest,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rand::TryRngCore as _;
use reqwest::{Client, Method, StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::FeedbackStore;

/// Run an async HTTP future synchronously with a Tokio reactor.
///
/// Inside a multi-thread Tokio runtime (such as `bcode server`), reuses the host runtime via
/// `block_in_place`; outside one (or inside a `current_thread` runtime), runs on a scoped thread
/// with its own `current_thread` runtime so reqwest I/O and timers always have a reactor and
/// dropping the runtime never panics inside an async context.
fn block_on<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(future))
        }
        _ => std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build remote feedback http runtime")
                        .block_on(future)
                })
                .join()
                .expect("remote feedback http thread panicked")
        }),
    }
}

const DEVICE_FILE_LIMIT: u64 = 4096;
const TOKEN_FILE_LIMIT: u64 = 4096;
const STATEMENT_SECONDS: u64 = 60;
const TOKEN_RENEW_BUFFER_SECONDS: u64 = 30;
const MAX_REMOTE_ATTACHMENT_BYTES: u64 = 1024 * 1024;
const OUTBOX_FLUSH_BATCH: usize = 64;
/// Maximum batches drained in a single outbox flush pass so permanent failures cannot starve
/// subsequent valid reports while keeping each pass bounded.
const OUTBOX_FLUSH_MAX_BATCHES: usize = 16;

/// PKCS #8 framing of a 32-byte Ed25519 seed (RFC 8410).
const ED25519_PKCS8: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// How the remote feedback client authenticates.
#[derive(Clone, PartialEq, Eq)]
pub enum RemoteFeedbackAuth {
    /// Ed25519 device identity JSON file (same format created by `bcode auth-broker init`).
    DeviceFile(PathBuf),
    /// Owner-only file containing a static bearer token.
    TokenFile(PathBuf),
    /// In-memory bearer token (secret-safe Debug).
    BearerToken(String),
}

impl std::fmt::Debug for RemoteFeedbackAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceFile(path) => f.debug_tuple("DeviceFile").field(path).finish(),
            Self::TokenFile(path) => f.debug_tuple("TokenFile").field(path).finish(),
            Self::BearerToken(_) => f.write_str("BearerToken([redacted])"),
        }
    }
}

/// Configuration for connecting to a remote feedback service.
#[derive(Clone, Debug)]
pub struct RemoteFeedbackConfig {
    /// Service origin (`https://...`, or `http://127.0.0.1:...` / `http://[::1]:...`).
    pub url: String,
    /// Authentication method.
    pub auth: RemoteFeedbackAuth,
    /// Optional explicit machine name hint.
    pub machine: Option<String>,
}

/// Failure talking to a remote feedback service.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteFeedbackError {
    /// Invalid remote configuration or unreadable credential file.
    #[error("remote feedback configuration error: {0}")]
    InvalidConfig(String),
    /// Network failure, timeout, or 5xx response — callers may queue reports offline.
    #[error("remote feedback service unavailable: {0}")]
    Offline(String),
    /// Authoritative client-side error returned by the service (`4xx`).
    #[error("{message} ({code})")]
    Service {
        /// Stable service error code.
        code: String,
        /// Explanation.
        message: String,
    },
}

impl RemoteFeedbackError {
    /// Whether this failure represents a transient connectivity or server outage where reports
    /// should be queued in the local offline outbox.
    #[must_use]
    pub const fn is_offline(&self) -> bool {
        matches!(self, Self::Offline(_))
    }

    /// Stable error code for plugin service responses.
    #[must_use]
    pub const fn code(&self) -> &str {
        match self {
            Self::InvalidConfig(_) => "invalid_request",
            Self::Offline(_) => "store_unavailable",
            Self::Service { code, .. } => code.as_str(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceFile {
    #[allow(dead_code)]
    broker_url: String,
    name: String,
    seed: [u8; 32],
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
struct TokenResponse {
    token: String,
    expires_at: u64,
}

#[derive(Serialize)]
struct AttachUploadBody<'a> {
    name: &'a str,
    media_type: &'a str,
    description: &'a Option<String>,
    sensitive: bool,
    actor: Actor,
    content_base64: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct CallerCapabilitiesResponse {
    can_manage: bool,
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: u64,
}

#[derive(Default)]
struct OutboxDrainState {
    sent: u32,
    failed: u32,
    last_error: Option<String>,
    stopped: bool,
}

/// Client for a remote feedback HTTP service.
pub struct RemoteFeedbackClient {
    origin: String,
    auth: RemoteFeedbackAuth,
    machine_hint: Option<String>,
    http: Client,
    cached_token: Mutex<Option<CachedToken>>,
    can_manage: Mutex<Option<bool>>,
}

impl std::fmt::Debug for RemoteFeedbackClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteFeedbackClient")
            .field("origin", &self.origin)
            .field("auth", &self.auth)
            .field("machine_hint", &self.machine_hint)
            .finish_non_exhaustive()
    }
}

/// Normalize and validate a remote feedback service origin.
///
/// Accepts `https://...`, or `http://127.0.0.1:...` / `http://[::1]:...` for loopback/tunnel use.
///
/// # Errors
/// Returns [`RemoteFeedbackError::InvalidConfig`] for an invalid or insecure URL.
pub fn validate_origin(raw: &str) -> Result<String, RemoteFeedbackError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| RemoteFeedbackError::InvalidConfig("invalid remote feedback url".into()))?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    let secure = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !secure
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(RemoteFeedbackError::InvalidConfig(
            "remote feedback url must be an HTTPS origin (or HTTP on 127.0.0.1 / [::1]) without path or credentials"
                .into(),
        ));
    }
    Ok(url.origin().ascii_serialization())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_device_file(path: &Path) -> Result<DeviceFile, RemoteFeedbackError> {
    let options = bcode_confined_fs::OpenOptions::new().read(true);
    let input = bcode_confined_fs::open_file_path(path, options).map_err(|_| {
        RemoteFeedbackError::InvalidConfig(format!("device file unavailable: {}", path.display()))
    })?;
    if !bcode_confined_fs::is_private(&input).unwrap_or(false) {
        return Err(RemoteFeedbackError::InvalidConfig(format!(
            "device file is not private (mode must be 0600): {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    input
        .take(DEVICE_FILE_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            RemoteFeedbackError::InvalidConfig(format!(
                "device file unreadable: {}",
                path.display()
            ))
        })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        RemoteFeedbackError::InvalidConfig(format!("device file invalid: {}", path.display()))
    })
}

fn read_token_file(path: &Path) -> Result<String, RemoteFeedbackError> {
    let options = bcode_confined_fs::OpenOptions::new().read(true);
    let input = bcode_confined_fs::open_file_path(path, options).map_err(|_| {
        RemoteFeedbackError::InvalidConfig(format!("token file unavailable: {}", path.display()))
    })?;
    if !bcode_confined_fs::is_private(&input).unwrap_or(false) {
        return Err(RemoteFeedbackError::InvalidConfig(format!(
            "token file is not private (mode must be 0600): {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    input
        .take(TOKEN_FILE_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            RemoteFeedbackError::InvalidConfig(format!("token file unreadable: {}", path.display()))
        })?;
    let token = String::from_utf8(bytes)
        .map_err(|_| RemoteFeedbackError::InvalidConfig("token file is not valid UTF-8".into()))?
        .trim()
        .to_owned();
    if token.is_empty() {
        return Err(RemoteFeedbackError::InvalidConfig(
            "token file is empty".into(),
        ));
    }
    Ok(token)
}

impl RemoteFeedbackClient {
    /// Construct a validated remote client.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError::InvalidConfig`] when the origin or HTTP client cannot be built.
    pub fn new(config: RemoteFeedbackConfig) -> Result<Self, RemoteFeedbackError> {
        let origin = validate_origin(&config.url)?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| RemoteFeedbackError::InvalidConfig(error.to_string()))?;
        Ok(Self {
            origin,
            auth: config.auth,
            machine_hint: config.machine,
            http,
            cached_token: Mutex::new(None),
            can_manage: Mutex::new(None),
        })
    }

    /// The validated origin URL.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Canonical machine identity from an authenticated Ed25519 device file, when present.
    ///
    /// Direct machine reports are stamped with this identity by the remote feedback service, so
    /// callers should prefer it over any local `machine` display alias when storing offline outbox
    /// entries.
    #[must_use]
    pub fn authenticated_machine_name(&self) -> Option<String> {
        match &self.auth {
            RemoteFeedbackAuth::DeviceFile(path) => {
                read_device_file(path).ok().map(|device| device.name)
            }
            RemoteFeedbackAuth::BearerToken(_) | RemoteFeedbackAuth::TokenFile(_) => None,
        }
    }

    /// Canonicalize a direct (non-imported) report's machine provenance to this client's
    /// authenticated Ed25519 device identity when present.
    ///
    /// Direct reports delivered with a `DeviceFile` are stamped with that authenticated identity
    /// by the remote feedback service (with `collected_by` cleared). Applying the same
    /// canonicalization before offline outbox queueing keeps `(machine, delivery_id)` identical
    /// across collector pull imports and direct source flushes, even if a caller supplied a
    /// configured alias or an explicitly different machine name. Imported reports
    /// (`request.imported == true`) are never modified.
    pub fn canonicalize_direct_report(&self, request: &mut ReportFeedbackRequest) {
        if request.imported {
            return;
        }
        if let Some(auth_name) = self.authenticated_machine_name() {
            request.reporter.machine = Some(auth_name);
            request.reporter.collected_by = None;
        }
    }

    /// Canonical sender machine name: prefers the authenticated Ed25519 device identity over any
    /// local `machine` config hint so outbox storage, collector export, and direct delivery share
    /// one consistent identity.
    #[must_use]
    pub fn machine_name(&self) -> Option<String> {
        self.resolve_sender_machine().ok().flatten()
    }

    fn resolve_sender_machine(&self) -> Result<Option<String>, RemoteFeedbackError> {
        if let RemoteFeedbackAuth::DeviceFile(path) = &self.auth {
            return read_device_file(path).map(|device| Some(device.name));
        }
        if let Some(name) = &self.machine_hint {
            return Ok(Some(name.clone()));
        }
        Ok(None)
    }

    async fn bearer_token(&self, force_refresh: bool) -> Result<String, RemoteFeedbackError> {
        match &self.auth {
            RemoteFeedbackAuth::BearerToken(token) => Ok(token.clone()),
            RemoteFeedbackAuth::TokenFile(path) => read_token_file(path),
            RemoteFeedbackAuth::DeviceFile(path) => {
                let now = now_secs();
                if !force_refresh {
                    let cached = self
                        .cached_token
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let Some(cached) = cached
                        && cached.expires_at > now.saturating_add(TOKEN_RENEW_BUFFER_SECONDS)
                    {
                        return Ok(cached.token);
                    }
                }
                let device = read_device_file(path)?;
                let mut nonce = [0u8; 16];
                rand::rngs::OsRng.try_fill_bytes(&mut nonce).map_err(|_| {
                    RemoteFeedbackError::InvalidConfig("random source failed".into())
                })?;
                let mut header = Header::new(Algorithm::EdDSA);
                header.kid = Some(device.name.clone());
                let statement = Statement {
                    iss: &device.name,
                    aud: &self.origin,
                    iat: now,
                    exp: now.saturating_add(STATEMENT_SECONDS),
                    jti: format!("{:032x}", u128::from_be_bytes(nonce)),
                };
                let key =
                    EncodingKey::from_ed_der(&[ED25519_PKCS8.as_slice(), &device.seed].concat());
                let assertion = jsonwebtoken::encode(&header, &statement, &key)
                    .map_err(|_| RemoteFeedbackError::InvalidConfig("device key invalid".into()))?;
                let response = self
                    .http
                    .post(format!("{}/v1/token", self.origin))
                    .bearer_auth(assertion)
                    .send()
                    .await
                    .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
                if !response.status().is_success() {
                    return Err(decode_http_error(response).await);
                }
                let issued: TokenResponse = response
                    .json()
                    .await
                    .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
                *self
                    .cached_token
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedToken {
                    token: issued.token.clone(),
                    expires_at: issued.expires_at,
                });
                Ok(issued.token)
            }
        }
    }

    async fn send_json<Req: Serialize + Sync, Res: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Req>,
    ) -> Result<Res, RemoteFeedbackError> {
        let mut refreshed = false;
        loop {
            let token = self.bearer_token(refreshed).await?;
            let mut request = self
                .http
                .request(method.clone(), format!("{}{path}", self.origin))
                .bearer_auth(token);
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request
                .send()
                .await
                .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
            if response.status() == StatusCode::UNAUTHORIZED
                && !refreshed
                && matches!(self.auth, RemoteFeedbackAuth::DeviceFile(_))
            {
                refreshed = true;
                continue;
            }
            if !response.status().is_success() {
                return Err(decode_http_error(response).await);
            }
            return response
                .json::<Res>()
                .await
                .map_err(|error| RemoteFeedbackError::Offline(error.to_string()));
        }
    }

    /// File a report against the remote feedback service.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub async fn report_async(
        &self,
        request: &ReportFeedbackRequest,
    ) -> Result<ReportReceipt, RemoteFeedbackError> {
        self.send_json(Method::POST, "/v1/feedback/reports", Some(request))
            .await
    }

    /// Synchronous wrapper for [`Self::report_async`].
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn report(
        &self,
        request: &ReportFeedbackRequest,
    ) -> Result<ReportReceipt, RemoteFeedbackError> {
        block_on(self.report_async(request))
    }

    /// Whether this client's credentials have owner-level management access on the remote service.
    ///
    /// Queries `GET /v1/feedback/capabilities` once and caches the result so machine-scoped
    /// background workers never poll owner-only endpoints. Returns `false` if the service is
    /// currently unreachable (without caching the transient offline result).
    pub async fn has_owner_access_async(&self) -> bool {
        let cached = *self
            .can_manage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cached {
            return cached;
        }
        match self
            .send_json::<(), CallerCapabilitiesResponse>(
                Method::GET,
                "/v1/feedback/capabilities",
                None,
            )
            .await
        {
            Ok(caps) => {
                *self
                    .can_manage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(caps.can_manage);
                caps.can_manage
            }
            Err(RemoteFeedbackError::Service { code, .. }) if code == "not_found" => {
                // Older server without `/capabilities`: avoid owner polling on device credentials.
                let fallback = !matches!(self.auth, RemoteFeedbackAuth::DeviceFile(_));
                *self
                    .can_manage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fallback);
                fallback
            }
            Err(_) => false,
        }
    }

    /// Synchronous wrapper for [`Self::has_owner_access_async`].
    #[must_use]
    pub fn has_owner_access(&self) -> bool {
        block_on(self.has_owner_access_async())
    }

    /// Flush locally queued offline reports from `local` bound to this remote origin (and machine
    /// identity when set), using the current wall-clock time.
    ///
    /// * Reports queued for a different remote origin remain pending untouched.
    /// * Transient offline/auth failures apply exponential backoff and stop the pass.
    /// * Permanent `4xx` service rejections are quarantined so they never starve valid reports
    ///   queued behind them.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`] only if reading the local outbox fails.
    pub async fn flush_outbox_async(
        &self,
        local: &FeedbackStore,
    ) -> Result<OutboxFlushResult, RemoteFeedbackError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self.flush_outbox_at_async(local, now_ms).await
    }

    /// Deterministic-clock version of [`Self::flush_outbox_async`].
    ///
    /// * Legacy or unbound outbox rows (`target_origin IS NULL`) are quarantined with an
    ///   actionable status rather than auto-forwarded or left permanently pending.
    /// * Local credential or configuration failures (`InvalidConfig`) stop the pass with a
    ///   recoverable diagnostic and leave all pending rows untouched so fixing credentials allows
    ///   an immediate sync.
    /// * Transient offline, `401 unauthorized`, and `429 rate_limited` errors apply exponential
    ///   backoff and stop the pass.
    /// * Authoritative permanent `4xx` service rejections quarantine only the rejected row so
    ///   valid rows queued behind it still drain.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`] only if reading the local outbox fails.
    pub async fn flush_outbox_at_async(
        &self,
        local: &FeedbackStore,
        now_ms: u64,
    ) -> Result<OutboxFlushResult, RemoteFeedbackError> {
        let _ = local.quarantine_unbound_outbox();
        let sender_machine = match self.resolve_sender_machine() {
            Ok(name) => name,
            Err(error) => {
                let (pending, quarantined, stored_error) =
                    local.outbox_summary().unwrap_or((0, 0, None));
                return Ok(OutboxFlushResult {
                    sent: 0,
                    pending,
                    failed: u32::from(pending > 0),
                    quarantined,
                    last_error: Some(error.to_string()).or(stored_error),
                    owner_access: false,
                });
            }
        };

        let mut drain = OutboxDrainState::default();

        self.drain_outbox_batches(local, sender_machine.as_deref(), false, now_ms, &mut drain)
            .await?;

        let owner_access = if drain.stopped {
            false
        } else {
            self.has_owner_access_async().await
        };
        if !drain.stopped && owner_access && sender_machine.is_some() {
            // An owner using a named device file on this origin can also deliver cross-target rows
            // previously preserved locally for this exact origin (`sender_machine IS NULL`).
            self.drain_outbox_batches(local, sender_machine.as_deref(), true, now_ms, &mut drain)
                .await?;
        }

        let (pending, quarantined, stored_error) = local.outbox_summary().unwrap_or((0, 0, None));
        Ok(OutboxFlushResult {
            sent: drain.sent,
            pending,
            failed: drain.failed,
            quarantined,
            last_error: drain.last_error.or(stored_error),
            owner_access,
        })
    }

    async fn drain_outbox_batches(
        &self,
        local: &FeedbackStore,
        sender_machine: Option<&str>,
        include_unbound_sender: bool,
        now_ms: u64,
        drain: &mut OutboxDrainState,
    ) -> Result<(), RemoteFeedbackError> {
        for _ in 0..OUTBOX_FLUSH_MAX_BATCHES {
            let entries = local
                .pending_outbox_for_target_with_owner(
                    &self.origin,
                    sender_machine,
                    include_unbound_sender,
                    now_ms,
                    OUTBOX_FLUSH_BATCH,
                )
                .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
            if entries.is_empty() {
                break;
            }
            let batch_len = entries.len();
            let mut progressed = false;
            for entry in entries {
                match self.report_async(&entry.request).await {
                    Ok(_) => {
                        if local.mark_outbox_sent(entry.id).is_ok() {
                            drain.sent = drain.sent.saturating_add(1);
                            progressed = true;
                        }
                    }
                    Err(RemoteFeedbackError::InvalidConfig(reason)) => {
                        // Local credential or config problem: never quarantine valid queued rows
                        // and do not defer retry backoff so immediate sync succeeds once fixed.
                        drain.failed = drain.failed.saturating_add(1);
                        drain.last_error =
                            Some(format!("remote feedback configuration error: {reason}"));
                        drain.stopped = true;
                        break;
                    }
                    Err(RemoteFeedbackError::Offline(reason)) => {
                        let _ = local.mark_outbox_retry(entry.id, &reason, now_ms);
                        drain.failed = drain.failed.saturating_add(1);
                        drain.last_error = Some(reason);
                        drain.stopped = true;
                        break;
                    }
                    Err(RemoteFeedbackError::Service { code, message })
                        if code == "unauthorized" || code == "rate_limited" =>
                    {
                        let text = format!("{message} ({code})");
                        let _ = local.mark_outbox_retry(entry.id, &text, now_ms);
                        drain.failed = drain.failed.saturating_add(1);
                        drain.last_error = Some(text);
                        drain.stopped = true;
                        break;
                    }
                    Err(RemoteFeedbackError::Service { code, message }) => {
                        let text = format!("{message} ({code})");
                        let _ = local.mark_outbox_quarantined(entry.id, &text);
                        drain.failed = drain.failed.saturating_add(1);
                        drain.last_error = Some(text);
                        progressed = true;
                    }
                }
            }
            if drain.stopped || !progressed || batch_len < OUTBOX_FLUSH_BATCH {
                break;
            }
        }
        Ok(())
    }

    /// Synchronous wrapper for [`Self::flush_outbox_async`].
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn flush_outbox(
        &self,
        local: &FeedbackStore,
    ) -> Result<OutboxFlushResult, RemoteFeedbackError> {
        block_on(self.flush_outbox_async(local))
    }

    /// Search/list items on the remote feedback service.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn list(&self, query: &FeedbackQuery) -> Result<FeedbackPage, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/items/search", Some(query)))
    }

    /// Read one item from the remote feedback service.
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn get(&self, id: FeedbackId) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(Method::GET, &format!("/v1/feedback/items/{id}"), None))
    }

    /// Read the captured transcript of an occurrence (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`], including `forbidden` for machine credentials.
    pub fn get_transcript(
        &self,
        request: &GetTranscriptRequest,
    ) -> Result<OccurrenceTranscript, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(
            Method::GET,
            &format!(
                "/v1/feedback/items/{}/occurrences/{}/transcript",
                request.item, request.occurrence
            ),
            None,
        ))
    }

    /// Record a new item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn record(
        &self,
        request: &RecordFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/items", Some(request)))
    }

    /// Record an item together with its triage decision (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn record_for_triage(
        &self,
        request: &RecordForTriageRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/items/triage-record",
            Some(request),
        ))
    }

    /// Triage an item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn triage(
        &self,
        request: &TriageFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/triage", request.id),
            Some(request),
        ))
    }

    /// Request triage for an item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn request_triage(&self, id: FeedbackId) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(
            Method::POST,
            &format!("/v1/feedback/items/{id}/request-triage"),
            None,
        ))
    }

    /// Change an item's status (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn set_status(
        &self,
        request: &SetFeedbackStatusRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/status", request.id),
            Some(request),
        ))
    }

    /// Mark an item resolved by an agent (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn resolve(
        &self,
        request: &ResolveFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/resolve", request.id),
            Some(request),
        ))
    }

    /// Link two items (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn link_as(
        &self,
        request: &LinkFeedbackRequest,
        actor: Actor,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        #[derive(Serialize)]
        struct Body<'a> {
            request: &'a LinkFeedbackRequest,
            actor: Actor,
        }
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/link", request.from),
            Some(&Body { request, actor }),
        ))
    }

    /// Attach a local regular file to a remote item (owner-only, up to 1 MiB).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn attach_as(
        &self,
        request: &AttachFeedbackRequest,
        actor: Actor,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        request
            .validate()
            .map_err(|error| RemoteFeedbackError::Service {
                code: "invalid_request".into(),
                message: error.to_string(),
            })?;
        let path = Path::new(&request.source);
        let meta =
            std::fs::symlink_metadata(path).map_err(|error| RemoteFeedbackError::Service {
                code: "attachment_rejected".into(),
                message: format!("cannot inspect {}: {error}", path.display()),
            })?;
        if !meta.is_file() {
            return Err(RemoteFeedbackError::Service {
                code: "attachment_rejected".into(),
                message: "remote feedback attachments support regular files only".into(),
            });
        }
        if meta.len() > MAX_REMOTE_ATTACHMENT_BYTES {
            return Err(RemoteFeedbackError::Service {
                code: "attachment_rejected".into(),
                message: format!(
                    "remote feedback attachment exceeds {MAX_REMOTE_ATTACHMENT_BYTES} bytes"
                ),
            });
        }
        let bytes = std::fs::read(path).map_err(|error| RemoteFeedbackError::Service {
            code: "attachment_rejected".into(),
            message: format!("cannot read {}: {error}", path.display()),
        })?;
        let body = AttachUploadBody {
            name: &request.name,
            media_type: &request.media_type,
            description: &request.description,
            sensitive: request.sensitive,
            actor,
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/attach", request.id),
            Some(&body),
        ))
    }

    /// Edit an item's text (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn edit(&self, request: &EditFeedbackRequest) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/edit", request.id),
            Some(request),
        ))
    }

    /// Add a note to an item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn note(&self, request: &NoteFeedbackRequest) -> Result<FeedbackItem, RemoteFeedbackError> {
        let suffix = match request.actor {
            Actor::User => "note",
            Actor::Agent => "agent-note",
        };
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/{suffix}", request.id),
            Some(request),
        ))
    }

    /// Answer a triage question (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn answer(
        &self,
        request: &AnswerFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/answer", request.id),
            Some(request),
        ))
    }

    /// Update fields and facets on an item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn update(
        &self,
        request: &UpdateFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/update", request.id),
            Some(request),
        ))
    }

    /// Detach an attachment (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn detach(
        &self,
        request: &DetachFeedbackRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/detach", request.id),
            Some(request),
        ))
    }

    /// Merge items (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn merge(
        &self,
        request: &MergeFeedbackRequest,
        actor: Actor,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        #[derive(Serialize)]
        struct Body<'a> {
            request: &'a MergeFeedbackRequest,
            actor: Actor,
        }
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/items/merge",
            Some(&Body { request, actor }),
        ))
    }

    /// Undo a merge (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn unmerge(
        &self,
        request: &UnmergeFeedbackRequest,
        actor: Actor,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        #[derive(Serialize)]
        struct Body<'a> {
            request: &'a UnmergeFeedbackRequest,
            actor: Actor,
        }
        block_on(self.send_json(
            Method::POST,
            &format!("/v1/feedback/items/{}/unmerge", request.item),
            Some(&Body { request, actor }),
        ))
    }

    /// Detach an occurrence (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn detach_occurrence(
        &self,
        request: &DetachOccurrenceRequest,
        actor: Actor,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        #[derive(Serialize)]
        struct Body<'a> {
            request: &'a DetachOccurrenceRequest,
            actor: Actor,
        }
        block_on(self.send_json(
            Method::POST,
            &format!(
                "/v1/feedback/items/{}/occurrences/{}/detach",
                request.item, request.occurrence
            ),
            Some(&Body { request, actor }),
        ))
    }

    /// Clear a suspected regression (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn clear_regression(
        &self,
        request: &ClearRegressionRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(
            Method::POST,
            &format!("/v1/feedback/items/{}/clear-regression", request.item),
            None,
        ))
    }

    /// Query stored reports (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn reports(&self, query: &ReportQuery) -> Result<Vec<StoredReport>, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/reports/query", Some(query)))
    }

    /// Read one stored report (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn stored_report(&self, id: ReportId) -> Result<StoredReport, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(Method::GET, &format!("/v1/feedback/reports/{id}"), None))
    }

    /// Settle received/held reports (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn settle_received(&self) -> Result<Vec<ReportReceipt>, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(Method::POST, "/v1/feedback/reports/settle", None))
    }

    /// Settle an adjudicated report (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn adjudicate(
        &self,
        request: &AdjudicateReportRequest,
    ) -> Result<ReportReceipt, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/reports/adjudicate",
            Some(request),
        ))
    }

    /// Read report statistics (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn stats(&self) -> Result<FeedbackStats, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(Method::GET, "/v1/feedback/stats", None))
    }

    /// Read the intake session (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn intake_session(&self) -> Result<IntakeSession, RemoteFeedbackError> {
        block_on(self.send_json::<(), _>(Method::GET, "/v1/feedback/intake/session", None))
    }

    /// Claim the intake session (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn claim_intake_session(
        &self,
        request: &ClaimIntakeSessionRequest,
    ) -> Result<IntakeSession, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/intake/session", Some(request)))
    }

    /// Lease triage for one item (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn lease_triage(
        &self,
        request: &LeaseTriageRequest,
    ) -> Result<Option<TriageLease>, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/triage/lease", Some(request)))
    }

    /// Lease due triage items (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn lease_due_triage(
        &self,
        request: &LeaseDueTriageRequest,
    ) -> Result<Vec<TriageLease>, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/triage/lease-due", Some(request)))
    }

    /// Record triage started (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn triage_started(
        &self,
        request: &TriageStartedRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/triage/started", Some(request)))
    }

    /// Record triage delivery failed (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn triage_failed(
        &self,
        request: &TriageFailedRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/triage/failed", Some(request)))
    }

    /// List started triages (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn started_triages(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedTriage>, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/triage/started-list",
            Some(query),
        ))
    }

    /// Record triage turn ended (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn triage_turn_ended(
        &self,
        request: &TriageTurnEndedRequest,
    ) -> Result<FeedbackItem, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/triage/turn-ended",
            Some(request),
        ))
    }

    /// Lease a report adjudication batch (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn lease_adjudication(
        &self,
        request: &LeaseAdjudicationRequest,
    ) -> Result<Option<AdjudicationBatch>, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/lease",
            Some(request),
        ))
    }

    /// Record adjudication started (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn adjudication_started(
        &self,
        request: &AdjudicationStartedRequest,
    ) -> Result<(), RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/started",
            Some(request),
        ))
    }

    /// Record adjudication delivery failed (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn adjudication_failed(
        &self,
        request: &AdjudicationFailedRequest,
    ) -> Result<(), RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/failed",
            Some(request),
        ))
    }

    /// List started adjudications (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn started_adjudications(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedAdjudication>, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/started-list",
            Some(query),
        ))
    }

    /// Check an adjudication delivery (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn adjudication_delivery(
        &self,
        request: &AdjudicationDeliveryRequest,
    ) -> Result<Option<AdjudicationDelivery>, RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/delivery",
            Some(request),
        ))
    }

    /// Record adjudication turn ended (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn adjudication_turn_ended(
        &self,
        request: &AdjudicationTurnEndedRequest,
    ) -> Result<(), RemoteFeedbackError> {
        block_on(self.send_json(
            Method::POST,
            "/v1/feedback/adjudication/turn-ended",
            Some(request),
        ))
    }

    /// List pending report notices (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn pending_notices(
        &self,
        query: &NoticeQuery,
    ) -> Result<Vec<ReportNotice>, RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/notices/pending", Some(query)))
    }

    /// Mark report notices shown (owner-only).
    ///
    /// # Errors
    /// Returns [`RemoteFeedbackError`].
    pub fn notices_shown(&self, request: &NoticesShownRequest) -> Result<(), RemoteFeedbackError> {
        block_on(self.send_json(Method::POST, "/v1/feedback/notices/shown", Some(request)))
    }
}

async fn decode_http_error(response: reqwest::Response) -> RemoteFeedbackError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return RemoteFeedbackError::Offline(format!("HTTP {status}"));
    }
    if let Ok(parsed) = serde_json::from_str::<ErrorBody>(&body) {
        let message = if parsed.message.is_empty() {
            parsed.code.clone()
        } else {
            parsed.message
        };
        return RemoteFeedbackError::Service {
            code: parsed.code,
            message,
        };
    }
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::BAD_REQUEST => "invalid_request",
        _ => "remote_error",
    };
    RemoteFeedbackError::Service {
        code: code.into(),
        message: format!("HTTP {status}"),
    }
}

/// Request a standalone server to register a machine (owner-only helper).
///
/// # Errors
/// Returns [`RemoteFeedbackError`].
pub async fn register_machine(
    owner_client: &RemoteFeedbackClient,
    machine_id: &str,
    public_key: &str,
    expires_at: Option<u64>,
) -> Result<(), RemoteFeedbackError> {
    let token = owner_client.bearer_token(false).await?;
    let response = owner_client
        .http
        .put(format!("{}/v1/machines/{machine_id}", owner_client.origin))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "public_key": public_key,
            "expires_at": expires_at,
        }))
        .send()
        .await
        .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
    if !response.status().is_success() {
        return Err(decode_http_error(response).await);
    }
    Ok(())
}

/// Request a standalone server to remove a machine and revoke its tokens (owner-only helper).
///
/// # Errors
/// Returns [`RemoteFeedbackError`].
pub async fn remove_machine(
    owner_client: &RemoteFeedbackClient,
    machine_id: &str,
) -> Result<(), RemoteFeedbackError> {
    let token = owner_client.bearer_token(false).await?;
    let response = owner_client
        .http
        .delete(format!("{}/v1/machines/{machine_id}", owner_client.origin))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| RemoteFeedbackError::Offline(error.to_string()))?;
    if !response.status().is_success() {
        return Err(decode_http_error(response).await);
    }
    Ok(())
}

/// Create a private Ed25519 device file at `path` and return its base64url public key.
///
/// # Errors
/// Returns [`RemoteFeedbackError::InvalidConfig`] if the file cannot be created or the key fails.
pub fn write_device_file(
    path: &Path,
    broker_url: &str,
    name: &str,
) -> Result<String, RemoteFeedbackError> {
    use jsonwebtoken::jwk::{AlgorithmParameters, Jwk};
    use std::io::Write as _;

    let origin = validate_origin(broker_url)?;
    let mut seed = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut seed)
        .map_err(|_| RemoteFeedbackError::InvalidConfig("random source failed".into()))?;
    let key = EncodingKey::from_ed_der(&[ED25519_PKCS8.as_slice(), &seed].concat());
    let public_key = match Jwk::from_encoding_key(&key, Algorithm::EdDSA).map(|jwk| jwk.algorithm) {
        Ok(AlgorithmParameters::OctetKeyPair(okp)) => okp.x,
        _ => {
            return Err(RemoteFeedbackError::InvalidConfig(
                "device key invalid".into(),
            ));
        }
    };
    let options = bcode_confined_fs::OpenOptions::new()
        .write(true)
        .private(true)
        .creation(bcode_confined_fs::Creation::New);
    let mut output = bcode_confined_fs::open_file_path(path, options).map_err(|_| {
        RemoteFeedbackError::InvalidConfig(format!(
            "cannot create private device file {}",
            path.display()
        ))
    })?;
    let bytes = serde_json::to_vec(&serde_json::json!({
        "broker_url": origin,
        "name": name,
        "seed": seed,
    }))
    .map_err(|error| RemoteFeedbackError::InvalidConfig(error.to_string()))?;
    output
        .write_all(&bytes)
        .and_then(|()| output.sync_all())
        .map_err(|error| RemoteFeedbackError::InvalidConfig(error.to_string()))?;
    Ok(public_key)
}
