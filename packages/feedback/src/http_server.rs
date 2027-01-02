//! HTTP server for a shared remote feedback store.
//!
//! The router created by [`router`] serves `/v1/feedback/...` over any [`FeedbackAuthorizer`]:
//!
//! * Inside Bcode's auth broker, the broker's existing machine registry authorizes owners and
//!   machines granted the `feedback` credential, so revoking a machine ends its access at once.
//! * Hosted standalone via [`standalone_router`], [`StandaloneAuth`] verifies the exact same
//!   Ed25519 signed-assertion token flow (`POST /v1/token`, `PUT`/`DELETE /v1/machines/{id}`)
//!   and optional owner bearer token, so the shared store can run anywhere.
//!
//! Access control is least-privilege:
//!
//! * [`FeedbackCaller::Owner`] may perform every store operation, including reading transcripts
//!   and resolving or curating items.
//! * [`FeedbackCaller::Machine`] may only file reports (with the server stamping
//!   `reporter.machine` to its authenticated identity) and search/read redacted items without
//!   transcripts. All other routes fail closed with `403 Forbidden`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationDeliveryRequest, AdjudicationFailedRequest,
    AdjudicationStartedRequest, AdjudicationTurnEndedRequest, AnswerFeedbackRequest,
    AttachFeedbackRequest, ClaimIntakeSessionRequest, ClearRegressionRequest,
    DetachFeedbackRequest, DetachOccurrenceRequest, EditFeedbackRequest, FeedbackId, FeedbackQuery,
    GetTranscriptRequest, LeaseAdjudicationRequest, LeaseDueTriageRequest, LeaseTriageRequest,
    LinkFeedbackRequest, MergeFeedbackRequest, NoteFeedbackRequest, NoticeQuery,
    NoticesShownRequest, RecordFeedbackRequest, RecordForTriageRequest, ReportFeedbackRequest,
    ReportId, ReportPolicy, ReportQuery, ResolveFeedbackRequest, SetFeedbackStatusRequest,
    StartedTriageQuery, TriageFailedRequest, TriageFeedbackRequest, TriageStartedRequest,
    TriageTurnEndedRequest, UnmergeFeedbackRequest, UpdateFeedbackRequest,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use rand::TryRngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{FeedbackStore, FeedbackStoreError};

/// Maximum HTTP request body accepted by feedback endpoints (2 MiB, covering 512 KiB transcripts
/// plus metadata or bounded single-file attachments).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum raw decoded file size accepted for remote single-file attachment upload (1 MiB).
const MAX_REMOTE_ATTACHMENT_BYTES: usize = 1024 * 1024;
/// Short-lived token lifetime in seconds for standalone Ed25519 sign-in.
const TOKEN_SECONDS: u64 = 900;
/// Maximum validity of a signed assertion in seconds.
const MAX_ASSERTION_SECONDS: u64 = 120;
/// Clock skew tolerance in seconds.
const CLOCK_SKEW_SECONDS: u64 = 30;
/// Maximum assertion bytes.
const MAX_ASSERTION_BYTES: usize = 4096;
/// Maximum registered machines in standalone mode.
const MAX_MACHINES: usize = 1024;
/// Maximum concurrent tokens per subject in standalone mode.
const MAX_TOKENS_PER_SUBJECT: usize = 64;
/// Standalone registry file format version.
const REGISTRY_VERSION: u32 = 1;

/// Authenticated caller of the remote feedback HTTP service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackCaller {
    /// Full access: the owner device or administrator.
    Owner {
        /// Owner identifier.
        id: String,
    },
    /// Least-privilege per-machine access: may report and search/read redacted items only.
    Machine {
        /// Registered machine identifier, stamped on every report it files.
        id: String,
    },
}

/// Reason an HTTP request was denied authentication or authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthDenied {
    /// Missing, malformed, expired, or revoked credentials (`401`).
    Unauthenticated,
    /// Authenticated caller lacks rights for this operation (`403`).
    Forbidden,
    /// Caller holds too many live tokens (`429`).
    TooManyTokens,
}

/// Authorizes incoming HTTP requests for the feedback service.
pub trait FeedbackAuthorizer: Send + Sync {
    /// Verify the caller's credentials and return their role.
    ///
    /// # Errors
    /// Returns [`AuthDenied::Unauthenticated`] or [`AuthDenied::Forbidden`].
    fn authorize(&self, headers: &HeaderMap) -> Result<FeedbackCaller, AuthDenied>;
}

/// Server options for `/v1/feedback/...`.
#[derive(Debug, Clone, Default)]
pub struct FeedbackHttpOptions {
    /// Report deduplication and cap policy applied by this server.
    pub policy: ReportPolicy,
    /// Whether agent resolution via `/resolve` is disabled.
    pub agent_resolution_disabled: bool,
}

/// Clock returning current Unix milliseconds.
pub type ClockMs = Arc<dyn Fn() -> u64 + Send + Sync>;

/// System clock in Unix milliseconds.
#[must_use]
pub fn system_clock_ms() -> ClockMs {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    })
}

struct FeedbackHttpState {
    store: Arc<Mutex<FeedbackStore>>,
    options: FeedbackHttpOptions,
    authorizer: Arc<dyn FeedbackAuthorizer>,
    clock_ms: ClockMs,
}

impl FeedbackHttpState {
    fn now_ms(&self) -> u64 {
        (self.clock_ms)()
    }

    fn require_any(&self, headers: &HeaderMap) -> Result<FeedbackCaller, Response> {
        self.authorizer.authorize(headers).map_err(auth_error)
    }

    fn require_owner(&self, headers: &HeaderMap) -> Result<String, Response> {
        match self.require_any(headers)? {
            FeedbackCaller::Owner { id } => Ok(id),
            FeedbackCaller::Machine { .. } => Err(json_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "owner access required",
            )),
        }
    }

    async fn run_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&FeedbackStore) -> Result<T, FeedbackStoreError> + Send + 'static,
    ) -> Result<T, Response> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
            work(&guard)
        })
        .await
        .map_err(|_| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_unavailable",
                "feedback store task failed",
            )
        })?
        .map_err(|error| store_error_response(&error))
    }
}

/// Build an Axum router serving `/v1/feedback/...` against `store` using `authorizer`.
pub fn router(
    store: Arc<Mutex<FeedbackStore>>,
    options: FeedbackHttpOptions,
    authorizer: Arc<dyn FeedbackAuthorizer>,
    clock_ms: ClockMs,
) -> Router {
    let state = Arc::new(FeedbackHttpState {
        store,
        options,
        authorizer,
        clock_ms,
    });
    Router::new()
        // Machine + owner routes
        .route("/v1/feedback/capabilities", get(caller_capabilities))
        .route("/v1/feedback/reports", post(file_report))
        .route("/v1/feedback/items/search", post(list_items))
        .route("/v1/feedback/items/{id}", get(get_item))
        // Owner-only transcript route
        .route(
            "/v1/feedback/items/{id}/occurrences/{occurrence}/transcript",
            get(get_transcript),
        )
        // Owner-only item curation and lifecycle routes
        .route("/v1/feedback/items", post(record_item))
        .route("/v1/feedback/items/triage-record", post(record_for_triage))
        .route("/v1/feedback/items/{id}/triage", post(triage_item))
        .route(
            "/v1/feedback/items/{id}/request-triage",
            post(request_triage),
        )
        .route("/v1/feedback/items/{id}/status", post(set_status))
        .route("/v1/feedback/items/{id}/resolve", post(resolve_item))
        .route("/v1/feedback/items/{id}/link", post(link_item))
        .route("/v1/feedback/items/{id}/attach", post(attach_item))
        .route("/v1/feedback/items/{id}/edit", post(edit_item))
        .route("/v1/feedback/items/{id}/note", post(note_item))
        .route("/v1/feedback/items/{id}/agent-note", post(agent_note_item))
        .route("/v1/feedback/items/{id}/answer", post(answer_item))
        .route("/v1/feedback/items/{id}/update", post(update_item))
        .route("/v1/feedback/items/{id}/detach", post(detach_item))
        .route("/v1/feedback/items/merge", post(merge_items))
        .route("/v1/feedback/items/{id}/unmerge", post(unmerge_item))
        .route(
            "/v1/feedback/items/{id}/occurrences/{occurrence}/detach",
            post(detach_occurrence),
        )
        .route(
            "/v1/feedback/items/{id}/clear-regression",
            post(clear_regression),
        )
        // Owner-only report & stats routes
        .route("/v1/feedback/reports/query", post(query_reports))
        .route("/v1/feedback/reports/{id}", get(get_report))
        .route("/v1/feedback/reports/settle", post(settle_reports))
        .route("/v1/feedback/reports/adjudicate", post(adjudicate_report))
        .route("/v1/feedback/stats", get(stats))
        // Owner-only intake / dispatch / adjudication / notices routes
        .route(
            "/v1/feedback/intake/session",
            get(intake_session).post(claim_intake_session),
        )
        .route("/v1/feedback/triage/lease", post(lease_triage))
        .route("/v1/feedback/triage/lease-due", post(lease_due_triage))
        .route("/v1/feedback/triage/started", post(triage_started))
        .route("/v1/feedback/triage/failed", post(triage_failed))
        .route("/v1/feedback/triage/started-list", post(started_triages))
        .route("/v1/feedback/triage/turn-ended", post(triage_turn_ended))
        .route("/v1/feedback/adjudication/lease", post(lease_adjudication))
        .route(
            "/v1/feedback/adjudication/started",
            post(adjudication_started),
        )
        .route(
            "/v1/feedback/adjudication/failed",
            post(adjudication_failed),
        )
        .route(
            "/v1/feedback/adjudication/started-list",
            post(started_adjudications),
        )
        .route(
            "/v1/feedback/adjudication/delivery",
            post(adjudication_delivery),
        )
        .route(
            "/v1/feedback/adjudication/turn-ended",
            post(adjudication_turn_ended),
        )
        .route("/v1/feedback/notices/pending", post(pending_notices))
        .route("/v1/feedback/notices/shown", post(notices_shown))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

fn json_error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorBody {
            code,
            message: message.into(),
        }),
    )
        .into_response()
}

fn auth_error(denied: AuthDenied) -> Response {
    match denied {
        AuthDenied::Unauthenticated => {
            json_error(StatusCode::UNAUTHORIZED, "unauthorized", "not signed in")
        }
        AuthDenied::Forbidden => json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "insufficient permissions",
        ),
        AuthDenied::TooManyTokens => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_tokens",
            "too many active tokens",
        ),
    }
}

fn store_error_response(error: &FeedbackStoreError) -> Response {
    match error {
        FeedbackStoreError::Invalid(_) => json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            error.to_string(),
        ),
        FeedbackStoreError::NotFound(_) | FeedbackStoreError::ReportNotFound(_) => {
            json_error(StatusCode::NOT_FOUND, "not_found", error.to_string())
        }
        FeedbackStoreError::Forbidden(_) => {
            json_error(StatusCode::FORBIDDEN, "forbidden", error.to_string())
        }
        FeedbackStoreError::Conflict(_) | FeedbackStoreError::DeliveryConflict(_) => {
            json_error(StatusCode::CONFLICT, "conflict", error.to_string())
        }
        FeedbackStoreError::AttachmentRejected(_) => json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "attachment_rejected",
            error.to_string(),
        ),
        FeedbackStoreError::UnsupportedSchema(_) => {
            eprintln!("feedback http: unsupported feedback store schema: {error}");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "maintenance_required",
                "feedback store requires maintenance",
            )
        }
        FeedbackStoreError::Path(..)
        | FeedbackStoreError::Corrupt(_)
        | FeedbackStoreError::Database(_) => {
            eprintln!("feedback http: store error: {error}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_unavailable",
                "feedback store is temporarily unavailable",
            )
        }
    }
}

fn parse_feedback_id(raw: &str) -> Result<FeedbackId, Response> {
    raw.parse()
        .map_err(|error: bcode_feedback_models::FeedbackValidationError| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                error.to_string(),
            )
        })
}

fn parse_report_id(raw: &str) -> Result<ReportId, Response> {
    raw.parse()
        .map_err(|error: bcode_feedback_models::FeedbackValidationError| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                error.to_string(),
            )
        })
}

#[derive(Serialize)]
struct CallerCapabilities {
    can_manage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
}

async fn caller_capabilities(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
) -> Result<Json<CallerCapabilities>, Response> {
    let caller = state.require_any(&headers)?;
    let capabilities = match caller {
        FeedbackCaller::Owner { .. } => CallerCapabilities {
            can_manage: true,
            machine: None,
        },
        FeedbackCaller::Machine { id } => CallerCapabilities {
            can_manage: false,
            machine: Some(id),
        },
    };
    Ok(Json(capabilities))
}

async fn file_report(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(mut request): Json<ReportFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::ReportReceipt>, Response> {
    let caller = state.require_any(&headers)?;
    if let FeedbackCaller::Machine { id } = caller {
        if request.imported {
            // Preserve originating source machine provenance for imported reports while stamping
            // the unforgeable authenticated sender identity so anti-spoofing is retained.
            request.reporter.collected_by = Some(id.clone());
            if request.reporter.machine.is_none() {
                request.reporter.machine = Some(id);
            }
        } else {
            // Direct machine report: server stamps machine provenance and clears collector field
            // so a machine cannot spoof another machine.
            request.reporter.machine = Some(id);
            request.reporter.collected_by = None;
        }
    }
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.report(&request, &policy, now))
        .await
        .map(Json)
}

async fn list_items(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(query): Json<FeedbackQuery>,
) -> Result<Json<bcode_feedback_models::FeedbackPage>, Response> {
    let caller = state.require_any(&headers)?;
    let mut page = state.run_store(move |store| store.list(&query)).await?;
    if matches!(caller, FeedbackCaller::Machine { .. }) {
        for item in &mut page.items {
            *item = item.redacted();
        }
    }
    Ok(Json(page))
}

async fn get_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let caller = state.require_any(&headers)?;
    let id = parse_feedback_id(&id)?;
    let item = state.run_store(move |store| store.get(id)).await?;
    let item = match caller {
        FeedbackCaller::Owner { .. } => item,
        FeedbackCaller::Machine { .. } => item.redacted(),
    };
    Ok(Json(item))
}

async fn get_transcript(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath((id, occurrence)): AxumPath<(String, u64)>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::OccurrenceTranscript>, Response> {
    let _owner = state.require_owner(&headers)?;
    let item = parse_feedback_id(&id)?;
    state
        .run_store(move |store| store.get_transcript(&GetTranscriptRequest { item, occurrence }))
        .await
        .map(Json)
}

async fn record_item(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<RecordFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.record(&request, now))
        .await
        .map(Json)
}

async fn record_for_triage(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<RecordForTriageRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.record_for_triage(&request, now))
        .await
        .map(Json)
}

async fn triage_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<TriageFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.triage(&request, now))
        .await
        .map(Json)
}

async fn request_triage(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.request_triage(id, now))
        .await
        .map(Json)
}

async fn set_status(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<SetFeedbackStatusRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.set_status(&request, now))
        .await
        .map(Json)
}

async fn resolve_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<ResolveFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    if state.options.agent_resolution_disabled {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "agent resolution is disabled by configuration; record a note instead",
        ));
    }
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.set_status(&request.status_request(), now))
        .await
        .map(Json)
}

/// Request body for linking items remotely with an explicit actor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteLinkRequest {
    /// Link request payload.
    pub request: LinkFeedbackRequest,
    /// Actor performing the link.
    #[serde(default = "default_user_actor")]
    pub actor: Actor,
}

const fn default_user_actor() -> Actor {
    Actor::User
}

async fn link_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut body): Json<RemoteLinkRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    body.request.from = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.link_as(&body.request, body.actor, now))
        .await
        .map(Json)
}

/// Request body for uploading a single file attachment to a remote feedback server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAttachRequest {
    /// Plain file name for the stored copy.
    pub name: String,
    /// Media type, such as `text/plain`.
    pub media_type: String,
    /// Optional description of the attachment.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether to withhold its location from models.
    #[serde(default)]
    pub sensitive: bool,
    /// Actor attaching the file.
    #[serde(default = "default_user_actor")]
    pub actor: Actor,
    /// Standard base64-encoded file bytes.
    pub content_base64: String,
}

async fn attach_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<RemoteAttachRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let id = parse_feedback_id(&id)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.as_bytes())
        .map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "invalid base64 attachment content",
            )
        })?;
    if bytes.len() > MAX_REMOTE_ATTACHMENT_BYTES {
        return Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "attachment_rejected",
            format!("remote attachment exceeds {MAX_REMOTE_ATTACHMENT_BYTES} bytes"),
        ));
    }
    let now = state.now_ms();
    state
        .run_store(move |store| {
            let staging = store
                .root
                .join(".staging")
                .join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir_all(&staging)
                .map_err(|error| FeedbackStoreError::Path(staging.clone(), error.to_string()))?;
            let staged_file = staging.join("upload");
            let write_result = std::fs::write(&staged_file, &bytes)
                .map_err(|error| FeedbackStoreError::Path(staged_file.clone(), error.to_string()));
            let result = write_result.and_then(|()| {
                let request = AttachFeedbackRequest {
                    id,
                    source: staged_file.to_string_lossy().into_owned(),
                    name: body.name,
                    media_type: body.media_type,
                    description: body.description,
                    sensitive: body.sensitive,
                };
                store.attach_as(&request, body.actor, now)
            });
            let _ = std::fs::remove_dir_all(&staging);
            result
        })
        .await
        .map(Json)
}

async fn edit_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<EditFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.edit(&request, now))
        .await
        .map(Json)
}

async fn note_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<NoteFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    request.actor = Actor::User;
    let now = state.now_ms();
    state
        .run_store(move |store| store.note(&request, now))
        .await
        .map(Json)
}

async fn agent_note_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<NoteFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    request.actor = Actor::Agent;
    let now = state.now_ms();
    state
        .run_store(move |store| store.note(&request, now))
        .await
        .map(Json)
}

async fn answer_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<AnswerFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.answer(&request, now))
        .await
        .map(Json)
}

async fn update_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<UpdateFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.update(&request, now))
        .await
        .map(Json)
}

async fn detach_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut request): Json<DetachFeedbackRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    request.id = parse_feedback_id(&id)?;
    request.actor = Actor::User;
    let now = state.now_ms();
    state
        .run_store(move |store| store.detach(&request, now))
        .await
        .map(Json)
}

/// Request body for merging items with an explicit actor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteMergeRequest {
    /// Merge payload.
    pub request: MergeFeedbackRequest,
    /// Actor performing the merge.
    #[serde(default = "default_user_actor")]
    pub actor: Actor,
}

async fn merge_items(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(body): Json<RemoteMergeRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.merge(&body.request, body.actor, now))
        .await
        .map(Json)
}

/// Request body for unmerging an item with an explicit actor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteUnmergeRequest {
    /// Unmerge payload.
    pub request: UnmergeFeedbackRequest,
    /// Actor undoing the merge.
    #[serde(default = "default_user_actor")]
    pub actor: Actor,
}

async fn unmerge_item(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(mut body): Json<RemoteUnmergeRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    body.request.item = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.unmerge(&body.request, body.actor, now))
        .await
        .map(Json)
}

/// Request body for detaching an occurrence with an explicit actor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDetachOccurrenceRequest {
    /// Detach occurrence payload.
    pub request: DetachOccurrenceRequest,
    /// Actor detaching the occurrence.
    #[serde(default = "default_user_actor")]
    pub actor: Actor,
}

async fn detach_occurrence(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath((id, occurrence)): AxumPath<(String, u64)>,
    headers: HeaderMap,
    Json(mut body): Json<RemoteDetachOccurrenceRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    body.request.item = parse_feedback_id(&id)?;
    body.request.occurrence = occurrence;
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.detach_occurrence(&body.request, body.actor, &policy, now))
        .await
        .map(Json)
}

async fn clear_regression(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let item = parse_feedback_id(&id)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.clear_regression(&ClearRegressionRequest { item }, now))
        .await
        .map(Json)
}

async fn query_reports(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(query): Json<ReportQuery>,
) -> Result<Json<Vec<bcode_feedback_models::StoredReport>>, Response> {
    let _owner = state.require_owner(&headers)?;
    state
        .run_store(move |store| store.reports(&query))
        .await
        .map(Json)
}

async fn get_report(
    State(state): State<Arc<FeedbackHttpState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::StoredReport>, Response> {
    let _owner = state.require_owner(&headers)?;
    let id = parse_report_id(&id)?;
    state
        .run_store(move |store| store.stored_report(id))
        .await
        .map(Json)
}

async fn settle_reports(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<bcode_feedback_models::ReportReceipt>>, Response> {
    let _owner = state.require_owner(&headers)?;
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.settle_received(&policy, now))
        .await
        .map(Json)
}

async fn adjudicate_report(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<AdjudicateReportRequest>,
) -> Result<Json<bcode_feedback_models::ReportReceipt>, Response> {
    let _owner = state.require_owner(&headers)?;
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.adjudicate(&request, &policy, now))
        .await
        .map(Json)
}

async fn stats(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::FeedbackStats>, Response> {
    let _owner = state.require_owner(&headers)?;
    state.run_store(FeedbackStore::stats).await.map(Json)
}

async fn intake_session(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
) -> Result<Json<bcode_feedback_models::IntakeSession>, Response> {
    let _owner = state.require_owner(&headers)?;
    state
        .run_store(FeedbackStore::intake_session)
        .await
        .map(Json)
}

async fn claim_intake_session(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<ClaimIntakeSessionRequest>,
) -> Result<Json<bcode_feedback_models::IntakeSession>, Response> {
    let _owner = state.require_owner(&headers)?;
    state
        .run_store(move |store| store.claim_intake_session(&request))
        .await
        .map(Json)
}

async fn lease_triage(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<LeaseTriageRequest>,
) -> Result<Json<Option<bcode_feedback_models::TriageLease>>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.lease_triage(&request, now))
        .await
        .map(Json)
}

async fn lease_due_triage(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<LeaseDueTriageRequest>,
) -> Result<Json<Vec<bcode_feedback_models::TriageLease>>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.lease_due_triage(&request, now))
        .await
        .map(Json)
}

fn require_session_authority(authority: Option<&str>) -> Result<(), Response> {
    if authority.is_none() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "session_authority is required for remote intake and notice operations",
        ));
    }
    Ok(())
}

async fn triage_started(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<TriageStartedRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(request.session_authority.as_deref())?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.triage_started(&request, now))
        .await
        .map(Json)
}

async fn triage_failed(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<TriageFailedRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.triage_failed(&request, now))
        .await
        .map(Json)
}

async fn started_triages(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(query): Json<StartedTriageQuery>,
) -> Result<Json<Vec<bcode_feedback_models::StartedTriage>>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(query.session_authority.as_deref())?;
    state
        .run_store(move |store| store.started_triages(&query))
        .await
        .map(Json)
}

async fn triage_turn_ended(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<TriageTurnEndedRequest>,
) -> Result<Json<bcode_feedback_models::FeedbackItem>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(request.session_authority.as_deref())?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.triage_turn_ended(&request, now))
        .await
        .map(Json)
}

async fn lease_adjudication(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<LeaseAdjudicationRequest>,
) -> Result<Json<Option<bcode_feedback_models::AdjudicationBatch>>, Response> {
    let _owner = state.require_owner(&headers)?;
    let now = state.now_ms();
    state
        .run_store(move |store| store.lease_adjudication(&request, now))
        .await
        .map(Json)
}

async fn adjudication_started(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<AdjudicationStartedRequest>,
) -> Result<Json<()>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(request.session_authority.as_deref())?;
    state
        .run_store(move |store| store.adjudication_started(&request))
        .await
        .map(Json)
}

async fn adjudication_failed(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<AdjudicationFailedRequest>,
) -> Result<Json<()>, Response> {
    let _owner = state.require_owner(&headers)?;
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.adjudication_failed(&request, &policy, now))
        .await
        .map(Json)
}

async fn started_adjudications(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(query): Json<StartedTriageQuery>,
) -> Result<Json<Vec<bcode_feedback_models::StartedAdjudication>>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(query.session_authority.as_deref())?;
    state
        .run_store(move |store| store.started_adjudications(&query))
        .await
        .map(Json)
}

async fn adjudication_delivery(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<AdjudicationDeliveryRequest>,
) -> Result<Json<Option<bcode_feedback_models::AdjudicationDelivery>>, Response> {
    let _owner = state.require_owner(&headers)?;
    state
        .run_store(move |store| store.adjudication_delivery(&request))
        .await
        .map(Json)
}

async fn adjudication_turn_ended(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<AdjudicationTurnEndedRequest>,
) -> Result<Json<()>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(request.session_authority.as_deref())?;
    let policy = state.options.policy;
    let now = state.now_ms();
    state
        .run_store(move |store| store.adjudication_turn_ended(&request, &policy, now))
        .await
        .map(Json)
}

async fn pending_notices(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(query): Json<NoticeQuery>,
) -> Result<Json<Vec<bcode_feedback_models::ReportNotice>>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(query.session_authority.as_deref())?;
    state
        .run_store(move |store| store.pending_notices(&query))
        .await
        .map(Json)
}

async fn notices_shown(
    State(state): State<Arc<FeedbackHttpState>>,
    headers: HeaderMap,
    Json(request): Json<NoticesShownRequest>,
) -> Result<Json<()>, Response> {
    let _owner = state.require_owner(&headers)?;
    require_session_authority(request.session_authority.as_deref())?;
    state
        .run_store(move |store| store.notices_shown(&request))
        .await
        .map(Json)
}

/// Extract a single `Bearer <token>` from `Authorization`. Duplicate headers fail closed.
#[must_use]
pub fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let first = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    first
        .strip_prefix("Bearer ")
        .filter(|token| !token.is_empty() && !token.bytes().any(|b| b.is_ascii_whitespace()))
}

// ---------------------------------------------------------------------------
// Standalone Ed25519 + optional static-token authorizer for hosting anywhere
// ---------------------------------------------------------------------------

/// A machine registered on a standalone feedback server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandaloneMachine {
    /// Ed25519 public key, base64url without padding.
    pub public_key: String,
    /// Optional Unix-seconds expiry of the machine registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct StandaloneRegistryFile {
    version: u32,
    machines: BTreeMap<String, StandaloneMachine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertion {
    iss: String,
    aud: String,
    iat: u64,
    exp: u64,
    jti: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Subject {
    Owner(String),
    Machine(String),
}

struct IssuedToken {
    subject: Subject,
    expires_at: u64,
}

struct AuthInner {
    audience: String,
    owners: BTreeMap<String, String>,
    owner_bearer_digest: Option<[u8; 32]>,
    registry_file: Option<PathBuf>,
    machines: BTreeMap<String, StandaloneMachine>,
    /// Machines revoked in memory whose removal has not yet been durably saved to disk.
    /// They are immediately denied authentication and re-attempted on retry of `remove_machine`.
    revoked_machines: BTreeSet<String>,
    tokens: BTreeMap<[u8; 32], IssuedToken>,
    used_assertions: BTreeMap<(String, String), u64>,
}

/// Standalone authorizer supporting Ed25519 device sign-in (`POST /v1/token`), per-machine
/// registration/revocation (`PUT`/`DELETE /v1/machines/{id}`), and an optional owner bearer token.
pub struct StandaloneAuth {
    inner: Mutex<AuthInner>,
    clock_secs: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl std::fmt::Debug for StandaloneAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneAuth").finish_non_exhaustive()
    }
}

fn sha256(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn valid_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_public_key(key: &str) -> bool {
    key.len() == 43 && DecodingKey::from_ed_components(key).is_ok()
}

fn random_token() -> Result<String, AuthDenied> {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| AuthDenied::Unauthenticated)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn read_registry_file(path: &Path) -> Result<BTreeMap<String, StandaloneMachine>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let parsed: StandaloneRegistryFile = serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid machine registry {}: {error}", path.display()))?;
            if parsed.version != REGISTRY_VERSION {
                return Err(format!(
                    "unsupported machine registry version {}",
                    parsed.version
                ));
            }
            Ok(parsed.machines)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(format!(
            "cannot read machine registry {}: {error}",
            path.display()
        )),
    }
}

fn write_registry_file(
    path: &Path,
    machines: &BTreeMap<String, StandaloneMachine>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(&StandaloneRegistryFile {
        version: REGISTRY_VERSION,
        machines: machines.clone(),
    })?;
    let staged = path.with_extension("new");
    let mut file = std::fs::File::create(&staged)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&staged, path)?;
    Ok(())
}

impl StandaloneAuth {
    /// Build a standalone authorizer for `audience` (the service's public origin).
    ///
    /// # Errors
    /// Returns an error if any owner id/key is malformed or the existing registry file cannot be
    /// decoded.
    pub fn open(
        audience: String,
        owners: BTreeMap<String, String>,
        owner_bearer_token: Option<&str>,
        registry_file: Option<PathBuf>,
        clock_secs: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Result<Self, String> {
        for (id, key) in &owners {
            if !valid_name(id) || !valid_public_key(key) {
                return Err(format!("invalid owner entry {id:?}"));
            }
        }
        let machines = match &registry_file {
            Some(path) => read_registry_file(path)?,
            None => BTreeMap::new(),
        };
        let owner_bearer_digest = owner_bearer_token
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(sha256);
        Ok(Self {
            inner: Mutex::new(AuthInner {
                audience,
                owners,
                owner_bearer_digest,
                registry_file,
                machines,
                revoked_machines: BTreeSet::new(),
                tokens: BTreeMap::new(),
                used_assertions: BTreeMap::new(),
            }),
            clock_secs,
        })
    }

    /// Register or replace a machine's public key, ending any prior tokens it held.
    ///
    /// # Errors
    /// Returns a reason string when the name/key is invalid, capacity is exceeded, or saving fails.
    pub fn register_machine(
        &self,
        id: &str,
        machine: StandaloneMachine,
    ) -> Result<(), &'static str> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if !valid_name(id)
            || inner.owners.contains_key(id)
            || !valid_public_key(&machine.public_key)
        {
            return Err("invalid_machine");
        }
        let active_count = inner
            .machines
            .keys()
            .filter(|name| !inner.revoked_machines.contains(*name))
            .count();
        let is_active = inner.machines.contains_key(id) && !inner.revoked_machines.contains(id);
        if !is_active && active_count >= MAX_MACHINES {
            return Err("too_many_machines");
        }
        let mut updated: BTreeMap<_, _> = inner
            .machines
            .iter()
            .filter(|(name, _)| !inner.revoked_machines.contains(*name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        updated.insert(id.to_owned(), machine);
        if let Some(path) = &inner.registry_file {
            write_registry_file(path, &updated).map_err(|_| "registry_not_saved")?;
        }
        inner.machines = updated;
        inner.revoked_machines.clear();
        inner
            .tokens
            .retain(|_, token| !matches!(&token.subject, Subject::Machine(name) if name == id));
        drop(inner);
        Ok(())
    }

    /// Remove a machine and immediately revoke all tokens it holds.
    ///
    /// If persisting the updated registry fails, the machine remains immediately revoked in memory
    /// and tracked as an unsaved removal so retrying `remove_machine` commits the deletion to disk.
    ///
    /// # Errors
    /// Returns an error if saving the registry fails (in-memory revocation still takes effect).
    pub fn remove_machine(&self, id: &str) -> Result<bool, &'static str> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .tokens
            .retain(|_, token| !matches!(&token.subject, Subject::Machine(name) if name == id));
        if !inner.machines.contains_key(id) && !inner.revoked_machines.contains(id) {
            return Ok(false);
        }
        inner.revoked_machines.insert(id.to_owned());
        let persisted: BTreeMap<_, _> = inner
            .machines
            .iter()
            .filter(|(name, _)| !inner.revoked_machines.contains(*name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(path) = &inner.registry_file {
            write_registry_file(path, &persisted).map_err(|_| "registry_not_saved")?;
        }
        inner.machines = persisted;
        inner.revoked_machines.clear();
        drop(inner);
        Ok(true)
    }

    /// List registered active machines (excluding unsaved revocations).
    #[must_use]
    pub fn list_machines(&self) -> BTreeMap<String, StandaloneMachine> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let machines = inner
            .machines
            .iter()
            .filter(|(name, _)| !inner.revoked_machines.contains(*name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        drop(inner);
        machines
    }

    /// Exchange a signed Ed25519 assertion for a short-lived bearer token.
    ///
    /// # Errors
    /// Returns [`AuthDenied::Unauthenticated`] or [`AuthDenied::TooManyTokens`].
    pub fn sign_in(&self, assertion: &str) -> Result<(String, u64), AuthDenied> {
        let now = (self.clock_secs)();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tokens.retain(|_, token| token.expires_at > now);
        inner
            .used_assertions
            .retain(|_, exp| exp.saturating_add(CLOCK_SKEW_SECONDS) > now);
        let (subject, claims) = verify_assertion(&inner, assertion, now)?;
        let registration_end = match &subject {
            Subject::Machine(id) => inner.machines.get(id).and_then(|m| m.expires_at),
            Subject::Owner(_) => None,
        };
        let expires_at = registration_end
            .unwrap_or(u64::MAX)
            .min(now.saturating_add(TOKEN_SECONDS));
        if inner
            .tokens
            .values()
            .filter(|token| token.subject == subject)
            .count()
            >= MAX_TOKENS_PER_SUBJECT
        {
            return Err(AuthDenied::TooManyTokens);
        }
        let token = random_token()?;
        inner
            .used_assertions
            .insert((claims.iss, claims.jti), claims.exp);
        inner.tokens.insert(
            sha256(&token),
            IssuedToken {
                subject,
                expires_at,
            },
        );
        drop(inner);
        Ok((token, expires_at))
    }
}

fn verify_assertion(
    inner: &AuthInner,
    assertion: &str,
    now: u64,
) -> Result<(Subject, Assertion), AuthDenied> {
    if assertion.len() > MAX_ASSERTION_BYTES {
        return Err(AuthDenied::Unauthenticated);
    }
    let header = decode_header(assertion).map_err(|_| AuthDenied::Unauthenticated)?;
    let id = header.kid.ok_or(AuthDenied::Unauthenticated)?;
    if header.alg != Algorithm::EdDSA {
        return Err(AuthDenied::Unauthenticated);
    }
    let (public_key, subject) = if let Some(key) = inner.owners.get(&id) {
        (key, Subject::Owner(id.clone()))
    } else {
        if inner.revoked_machines.contains(&id) {
            return Err(AuthDenied::Unauthenticated);
        }
        inner
            .machines
            .get(&id)
            .filter(|machine| machine.expires_at.is_none_or(|exp| exp > now))
            .map(|machine| (&machine.public_key, Subject::Machine(id.clone())))
            .ok_or(AuthDenied::Unauthenticated)?
    };
    let key =
        DecodingKey::from_ed_components(public_key).map_err(|_| AuthDenied::Unauthenticated)?;
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.validate_exp = false;
    validation.set_audience(&[inner.audience.as_str()]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    let claims = decode::<Assertion>(assertion, &key, &validation)
        .map_err(|_| AuthDenied::Unauthenticated)?
        .claims;
    if claims.iss != id
        || claims.aud != inner.audience
        || claims.exp.saturating_add(CLOCK_SKEW_SECONDS) <= now
        || claims.iat > now.saturating_add(CLOCK_SKEW_SECONDS)
        || claims.exp <= claims.iat
        || claims.exp - claims.iat > MAX_ASSERTION_SECONDS
        || !valid_name(&claims.jti)
        || inner
            .used_assertions
            .contains_key(&(id.clone(), claims.jti.clone()))
    {
        return Err(AuthDenied::Unauthenticated);
    }
    Ok((subject, claims))
}

impl FeedbackAuthorizer for StandaloneAuth {
    fn authorize(&self, headers: &HeaderMap) -> Result<FeedbackCaller, AuthDenied> {
        let token = extract_bearer(headers).ok_or(AuthDenied::Unauthenticated)?;
        let digest = sha256(token);
        let now = (self.clock_secs)();
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.owner_bearer_digest == Some(digest) {
            return Ok(FeedbackCaller::Owner {
                id: "owner".to_owned(),
            });
        }
        let issued = inner
            .tokens
            .get(&digest)
            .filter(|entry| entry.expires_at > now)
            .ok_or(AuthDenied::Unauthenticated)?;
        match &issued.subject {
            Subject::Owner(id) => Ok(FeedbackCaller::Owner { id: id.clone() }),
            Subject::Machine(id) => {
                let id = id.clone();
                let active = !inner.revoked_machines.contains(&id)
                    && inner
                        .machines
                        .get(&id)
                        .is_some_and(|m| m.expires_at.is_none_or(|exp| exp > now));
                drop(inner);
                if active {
                    Ok(FeedbackCaller::Machine { id })
                } else {
                    Err(AuthDenied::Unauthenticated)
                }
            }
        }
    }
}

/// Build a complete standalone Axum router serving both `/v1/token` + `/v1/machines/...` and
/// `/v1/feedback/...`, so a feedback store can be hosted anywhere independently of the auth broker.
pub fn standalone_router(
    store: Arc<Mutex<FeedbackStore>>,
    options: FeedbackHttpOptions,
    auth: Arc<StandaloneAuth>,
    clock_ms: ClockMs,
) -> Router {
    let feedback = router(
        store,
        options,
        Arc::clone(&auth) as Arc<dyn FeedbackAuthorizer>,
        clock_ms,
    );
    Router::new()
        .route("/v1/token", post(standalone_sign_in))
        .route("/v1/machines", get(standalone_list_machines))
        .route(
            "/v1/machines/{id}",
            put(standalone_register_machine).delete(standalone_remove_machine),
        )
        .with_state(auth)
        .merge(feedback)
}

/// Serve [`standalone_router`] on an already-bound TCP listener.
///
/// # Errors
/// Returns any underlying I/O error from serving the listener.
pub async fn serve_standalone(
    listener: tokio::net::TcpListener,
    store: Arc<Mutex<FeedbackStore>>,
    options: FeedbackHttpOptions,
    auth: Arc<StandaloneAuth>,
    clock_ms: ClockMs,
) -> std::io::Result<()> {
    axum::serve(listener, standalone_router(store, options, auth, clock_ms)).await
}

async fn standalone_sign_in(
    State(auth): State<Arc<StandaloneAuth>>,
    headers: HeaderMap,
) -> Response {
    let Some(assertion) = extract_bearer(&headers) else {
        return auth_error(AuthDenied::Unauthenticated);
    };
    match auth.sign_in(assertion) {
        Ok((token, expires_at)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "token": token, "expires_at": expires_at })),
        )
            .into_response(),
        Err(denied) => auth_error(denied),
    }
}

async fn standalone_list_machines(
    State(auth): State<Arc<StandaloneAuth>>,
    headers: HeaderMap,
) -> Response {
    match auth.authorize(&headers) {
        Ok(FeedbackCaller::Owner { .. }) => Json(auth.list_machines()).into_response(),
        Ok(FeedbackCaller::Machine { .. }) => auth_error(AuthDenied::Forbidden),
        Err(denied) => auth_error(denied),
    }
}

async fn standalone_register_machine(
    State(auth): State<Arc<StandaloneAuth>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(machine): Json<StandaloneMachine>,
) -> Response {
    match auth.authorize(&headers) {
        Ok(FeedbackCaller::Owner { .. }) => match auth.register_machine(&id, machine) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err("too_many_machines") => json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_machines",
                "machine capacity reached",
            ),
            Err(code) => json_error(StatusCode::BAD_REQUEST, code, code),
        },
        Ok(FeedbackCaller::Machine { .. }) => auth_error(AuthDenied::Forbidden),
        Err(denied) => auth_error(denied),
    }
}

async fn standalone_remove_machine(
    State(auth): State<Arc<StandaloneAuth>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    match auth.authorize(&headers) {
        Ok(FeedbackCaller::Owner { .. }) => match auth.remove_machine(&id) {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => json_error(StatusCode::NOT_FOUND, "not_found", "machine not registered"),
            Err(code) => json_error(StatusCode::INTERNAL_SERVER_ERROR, code, code),
        },
        Ok(FeedbackCaller::Machine { .. }) => auth_error(AuthDenied::Forbidden),
        Err(denied) => auth_error(denied),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn store_error_response_hides_paths_and_internals_on_5xx() {
        let cases = [
            (
                FeedbackStoreError::Path(
                    PathBuf::from("/sentinel-host-secret/feedback.db"),
                    "permission denied".into(),
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_unavailable",
                "feedback store is temporarily unavailable",
            ),
            (
                FeedbackStoreError::Corrupt("sqlite corrupt btree page 7".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_unavailable",
                "feedback store is temporarily unavailable",
            ),
            (
                FeedbackStoreError::Database("SQLITE_CANTOPEN /sentinel-host-secret/db".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_unavailable",
                "feedback store is temporarily unavailable",
            ),
            (
                FeedbackStoreError::UnsupportedSchema(999),
                StatusCode::SERVICE_UNAVAILABLE,
                "maintenance_required",
                "feedback store requires maintenance",
            ),
        ];
        for (error, expected_status, expected_code, expected_msg) in cases {
            let response = store_error_response(&error);
            assert_eq!(response.status(), expected_status);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let raw = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(!raw.contains("sentinel-host-secret"), "{raw}");
            assert!(!raw.contains("feedback.db"), "{raw}");
            assert!(!raw.contains("sqlite"), "{raw}");
            assert!(!raw.contains("SQLITE"), "{raw}");
            assert!(!raw.contains("999"), "{raw}");
            let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(body["code"], expected_code);
            assert_eq!(body["message"], expected_msg);
        }
    }
}
