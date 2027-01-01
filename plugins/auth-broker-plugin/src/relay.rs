//! Forwards a machine's API requests, adding a credential the machine never sees.
use crate::{
    keys::{Keys, Refused},
    machines::{Denied, Machine, Machines},
    shared_access::{AccessError, SharedAccess},
    usage::{Meter, Usage, until_tomorrow},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
};
use futures_util::StreamExt as _;
use reqwest::Url;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// Large enough for long conversations that carry images.
/// Each request is held until its answer begins, so that it can be repeated.
const MAXIMUM_REQUEST_BYTES: usize = 64 * 1024 * 1024;
/// A refusal about a key is short. A longer one passes unread.
const MAXIMUM_REFUSAL_BYTES: usize = 64 * 1024;
const RELAY_PREFIX: &str = "/v1/relay/";
const API_KEY: HeaderName = HeaderName::from_static("x-api-key");

/// Headers that describe one connection rather than the request, plus the framing that the next
/// hop recomputes.
const CONNECTION_HEADERS: [&str; 10] = [
    "connection",
    "content-length",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// With these a machine would choose whose account pays, or say that a browser asks. The credential
/// decides that.
const ACCOUNT_HEADERS: [HeaderName; 3] = [
    header::ORIGIN,
    HeaderName::from_static("openai-organization"),
    HeaderName::from_static("openai-project"),
];
/// Anthropic needs this one beside a key for several workspaces, so it is passed on. What is then
/// refused may be true of that workspace only.
const WORKSPACE: HeaderName = HeaderName::from_static("anthropic-workspace-id");

/// How an upstream expects its credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialHeader {
    /// `Authorization: Bearer <credential>`.
    Bearer,
    /// `x-api-key: <credential>`.
    ApiKey,
}

/// One kind of request a machine may make.
#[derive(Clone, Debug)]
pub struct Route {
    /// Every method when absent.
    method: Option<reqwest::Method>,
    segments: Vec<String>,
}

impl Route {
    /// Parse a route such as `GET /v1/things/*`.
    ///
    /// The method may be `*` for any method. The path is below the upstream's base; in it, `*` is
    /// any one part and `{machine}` the calling machine's own name.
    ///
    /// # Errors
    /// * The route has no method or no path from `/`
    /// * The method is neither `*` nor made of uppercase ASCII letters
    /// * The path has an empty part
    pub fn parse(route: &str) -> Result<Self, &'static str> {
        const INVALID: &str = "invalid relay route";
        let (method, path) = route.split_once(' ').ok_or(INVALID)?;
        let method = match method {
            "*" => None,
            // Any word would be accepted as a method; a lowercase one would never match.
            method if method.bytes().all(|byte| byte.is_ascii_uppercase()) => {
                Some(method.parse().map_err(|_| INVALID)?)
            }
            _ => return Err(INVALID),
        };
        let path = path.strip_prefix('/').ok_or(INVALID)?;
        let segments: Vec<_> = path.split('/').map(str::to_owned).collect();
        if segments.iter().any(String::is_empty) {
            return Err(INVALID);
        }
        Ok(Self { method, segments })
    }

    fn admits(&self, method: &reqwest::Method, path: &str, machine: &str) -> bool {
        let segments: Vec<_> = path.split('/').collect();
        self.method.as_ref().is_none_or(|allowed| allowed == method)
            && segments.len() == self.segments.len()
            && self
                .segments
                .iter()
                .zip(segments)
                .all(|(allowed, segment)| match allowed.as_str() {
                    "*" => true,
                    "{machine}" => segment == machine,
                    allowed => segment == allowed,
                })
    }
}

/// One API reachable through the relay.
#[derive(Clone)]
pub struct Upstream {
    base: Url,
    header: CredentialHeader,
    keys: Keys,
    routes: Vec<Route>,
}

impl Upstream {
    /// Relay to `base`, an origin with an optional path prefix.
    ///
    /// # Errors
    /// * `base` is not a URL that uses HTTPS, or HTTP to `127.0.0.1` or `[::1]`
    /// * `base` contains credentials, a query or a fragment
    pub fn new(
        base: &str,
        header: CredentialHeader,
        keys: impl Into<Keys>,
    ) -> Result<Self, &'static str> {
        let base = Url::parse(base).map_err(|_| "invalid_upstream")?;
        let loopback = matches!(base.host_str(), Some("127.0.0.1" | "[::1]"));
        if !(base.scheme() == "https" || base.scheme() == "http" && loopback)
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err("invalid_upstream");
        }
        Ok(Self {
            base,
            header,
            keys: keys.into(),
            routes: Vec::new(),
        })
    }

    /// Admit only these requests, or every request when there are none.
    #[must_use]
    pub fn with_routes(mut self, routes: Vec<Route>) -> Self {
        self.routes = routes;
        self
    }

    fn admits(&self, method: &reqwest::Method, path: &str, machine: &str) -> bool {
        self.routes.is_empty()
            || self
                .routes
                .iter()
                .any(|route| route.admits(method, path, machine))
    }

    fn url(&self, path: &str, query: Option<&str>) -> Option<Url> {
        let encoded = path.to_ascii_lowercase();
        // An encoded separator or dot segment could leave the upstream's path prefix.
        if ["%2e", "%2f", "%5c", "\\"]
            .iter()
            .any(|part| encoded.contains(part))
            || path
                .split('/')
                .any(|segment| matches!(segment, "" | "." | ".."))
        {
            return None;
        }
        let mut url = self.base.clone();
        url.set_path(&format!(
            "{}/{path}",
            self.base.path().trim_end_matches('/')
        ));
        url.set_query(query);
        Some(url)
    }
}

enum RelayFeedback {
    Disabled,
    Ready {
        store: Arc<Mutex<bcode_feedback::FeedbackStore>>,
        options: bcode_feedback::http_server::FeedbackHttpOptions,
    },
    Unavailable {
        status: StatusCode,
        code: &'static str,
        message: String,
    },
}

/// Serves registered machines and relays their requests.
pub struct Relay {
    client: reqwest::Client,
    machines: Mutex<Machines>,
    upstreams: BTreeMap<String, Upstream>,
    tokens: BTreeMap<String, SharedAccess>,
    usage: Usage,
    feedback: RelayFeedback,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
}

fn failure(status: StatusCode, code: &'static str) -> Response {
    (status, Json(serde_json::json!({ "code": code }))).into_response()
}

fn denied(denied: Denied) -> Response {
    match denied {
        Denied::Unauthenticated => failure(StatusCode::UNAUTHORIZED, "machine_not_signed_in"),
        Denied::Forbidden => failure(StatusCode::FORBIDDEN, "credential_not_granted"),
        Denied::TooManyTokens => failure(StatusCode::TOO_MANY_REQUESTS, "too_many_tokens"),
    }
}

fn access_failure(error: AccessError) -> Response {
    match error {
        AccessError::Unavailable {
            retry_after_seconds,
        } => {
            let mut response = failure(StatusCode::SERVICE_UNAVAILABLE, "credential_unavailable");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry_after_seconds));
            response
        }
        AccessError::SignInRequired => failure(StatusCode::FORBIDDEN, "owner_sign_in_required"),
        AccessError::Refused => failure(StatusCode::FORBIDDEN, "credential_refused"),
    }
}

/// The machine token. Some clients send the same token in both supported headers.
fn machine_token(headers: &HeaderMap) -> Option<&str> {
    let mut tokens = BTreeSet::new();
    for value in headers.get_all(header::AUTHORIZATION) {
        tokens.insert(value.to_str().ok()?.strip_prefix("Bearer ")?);
    }
    for value in headers.get_all(API_KEY) {
        tokens.insert(value.to_str().ok()?);
    }
    let token = tokens.pop_first()?;
    tokens.is_empty().then_some(token)
}

/// Copy the headers that belong to the message, not to one connection or to the caller's identity.
fn forwarded_headers(headers: &HeaderMap) -> HeaderMap {
    let named = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    headers
        .iter()
        .filter(|(name, _)| {
            let name = name.as_str();
            !CONNECTION_HEADERS.contains(&name)
                && !named.contains(name)
                && !matches!(
                    name,
                    "authorization" | "x-api-key" | "cookie" | "set-cookie" | "forwarded" | "via"
                )
                && !name.starts_with("x-forwarded-")
                && !name.starts_with("fly-")
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

impl Relay {
    /// Relay to `upstreams` and hand out `tokens`, keyed by credential name. `clock` returns UNIX
    /// seconds.
    ///
    /// # Errors
    /// * The HTTP client cannot be built
    pub fn new(
        machines: Machines,
        upstreams: BTreeMap<String, Upstream>,
        tokens: BTreeMap<String, SharedAccess>,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        let client = reqwest::Client::builder()
            // A redirect could carry the credential to another host.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            // Bounds silence rather than the whole response: model output can stream for long.
            .read_timeout(Duration::from_mins(10))
            .build()
            .map_err(|_| "relay_client_unavailable")?;
        Ok(Self {
            client,
            machines: Mutex::new(machines),
            upstreams,
            tokens,
            usage: Usage::default(),
            feedback: RelayFeedback::Disabled,
            clock: Box::new(clock),
        })
    }

    /// Record what machines use in `usage`.
    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    /// Serve a shared feedback store on `/v1/feedback/...` with default options.
    #[must_use]
    pub fn with_feedback(self, store: bcode_feedback::FeedbackStore) -> Self {
        self.with_feedback_options(
            store,
            bcode_feedback::http_server::FeedbackHttpOptions::default(),
        )
    }

    /// Serve a shared feedback store on `/v1/feedback/...` with explicit `options`.
    #[must_use]
    pub fn with_feedback_options(
        mut self,
        store: bcode_feedback::FeedbackStore,
        options: bcode_feedback::http_server::FeedbackHttpOptions,
    ) -> Self {
        self.feedback = RelayFeedback::Ready {
            store: Arc::new(Mutex::new(store)),
            options,
        };
        self
    }

    /// Isolate a feedback store startup failure so unrelated broker capabilities keep serving
    /// while `/v1/feedback/...` fails closed with an actionable maintenance/unavailable error.
    #[must_use]
    pub fn with_feedback_unavailable(
        mut self,
        status: StatusCode,
        code: &'static str,
        message: String,
    ) -> Self {
        self.feedback = RelayFeedback::Unavailable {
            status,
            code,
            message,
        };
        self
    }

    fn offers(&self, credential: &str) -> bool {
        self.upstreams.contains_key(credential)
            || self.tokens.contains_key(credential)
            || (!matches!(self.feedback, RelayFeedback::Disabled)
                && credential == bcode_feedback_models::FEEDBACK_CREDENTIAL_NAME)
    }

    /// The registered machines, for administration.
    pub fn machines(&self) -> MutexGuard<'_, Machines> {
        // Every mutation leaves the registry consistent, so a poisoned lock is still usable.
        self.machines.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The machine or owner making a request, when it may use `credential`.
    fn machine(&self, headers: &HeaderMap, credential: &str) -> Result<String, Denied> {
        let token = machine_token(headers).ok_or(Denied::Unauthenticated)?;
        let now = (self.clock)();
        self.machines()
            .authorize(token, credential, now)
            .map(str::to_owned)
    }

    fn owner(&self, headers: &HeaderMap) -> Result<(), Denied> {
        let token = machine_token(headers).ok_or(Denied::Unauthenticated)?;
        let now = (self.clock)();
        self.machines().authorize_owner(token, now)
    }

    /// Routes for sign-in, owner administration, relayed requests, issued tokens and machines
    /// asking for credentials, plus `/v1/feedback/...` when a feedback store is enabled.
    pub fn router(self: Arc<Self>) -> Router {
        let feedback = match &self.feedback {
            RelayFeedback::Disabled => None,
            RelayFeedback::Ready { store, options } => {
                let authorizer = Arc::new(RelayFeedbackAuthorizer(Arc::clone(&self)));
                let clock_relay = Arc::clone(&self);
                let clock_ms = Arc::new(move || (clock_relay.clock)().saturating_mul(1000));
                Some(bcode_feedback::http_server::router(
                    Arc::clone(store),
                    options.clone(),
                    authorizer,
                    clock_ms,
                ))
            }
            RelayFeedback::Unavailable {
                status,
                code,
                message,
            } => {
                let status = *status;
                let code = *code;
                let message = message.clone();
                let handler = move || {
                    let message = message.clone();
                    async move {
                        (
                            status,
                            Json(serde_json::json!({
                                "code": code,
                                "message": message,
                            })),
                        )
                            .into_response()
                    }
                };
                Some(Router::new().route("/v1/feedback/{*rest}", any(handler)))
            }
        };
        let router = Router::new()
            .route("/v1/credentials", get(credentials))
            .route("/v1/credentials/{credential}/token", post(token))
            .route("/v1/credentials/{credential}/request", post(ask))
            .route("/v1/machines", get(list_machines))
            .route("/v1/machines/{id}", put(register).delete(remove))
            .route("/v1/machines/{id}/credentials/{credential}", put(allow))
            .route("/v1/usage", get(usage))
            .route("/v1/keys", get(keys))
            .route("/v1/token", post(sign_in))
            .route("/v1/relay/{credential}/{*path}", any(relay))
            .layer(DefaultBodyLimit::max(MAXIMUM_REQUEST_BYTES))
            .with_state(self);
        match feedback {
            Some(feedback) => router.merge(feedback),
            None => router,
        }
    }

    async fn send(
        &self,
        upstream: &Upstream,
        message: &Message,
        credential: &str,
    ) -> Result<reqwest::Response, Response> {
        let mut headers = message.headers.clone();
        // Usage is read from the answer as it passes.
        headers.remove(header::ACCEPT_ENCODING);
        let (name, value) = match upstream.header {
            CredentialHeader::Bearer => (header::AUTHORIZATION, format!("Bearer {credential}")),
            CredentialHeader::ApiKey => (API_KEY, credential.to_owned()),
        };
        let mut value = HeaderValue::from_str(&value)
            .map_err(|_| failure(StatusCode::BAD_GATEWAY, "credential_invalid"))?;
        value.set_sensitive(true);
        headers.insert(name, value);
        self.client
            .request(message.method.clone(), message.url.clone())
            .headers(headers)
            .body(message.body.clone())
            .send()
            .await
            .map_err(|_| failure(StatusCode::BAD_GATEWAY, "upstream_unavailable"))
    }

    /// Send `message` with the first key that the service does not refuse. Refusals come before the
    /// service did anything, so repeating the message cannot duplicate work.
    async fn forward(
        &self,
        upstream: &Upstream,
        message: &Message,
        meter: impl FnOnce(bool) -> Meter + Send,
    ) -> Result<Response, Response> {
        let keys = &upstream.keys;
        let mut turns = keys.turns();
        // Refusals that the message itself may have caused, until another key serves it.
        let mut doubtful = Vec::new();
        let mut refusal: Option<Result<Answer, Response>> = None;
        let mut unready = None;
        while let Some(turn) = turns.next((self.clock)()) {
            match self.attempt(upstream, message, &turn.access).await? {
                Attempt::Answered(answer) => {
                    let status = answer.response.status();
                    // Such as that the first key's workspace is unknown to this one. The refusal of the
                    // key that was to be used tells more.
                    if status.is_client_error()
                        && status != StatusCode::TOO_MANY_REQUESTS
                        && let Some(Ok(refusal)) = refusal
                    {
                        return Ok(refusal.pass(meter));
                    }
                    if answer.response.status().is_success() {
                        keys.works(&turn);
                        for (turn, why) in doubtful {
                            keys.rest(&turn, why, (self.clock)());
                        }
                    }
                    return Ok(answer.pass(meter));
                }
                Attempt::Unready(answer) => unready = unready.or(Some(answer)),
                Attempt::Refused(why, answer) => {
                    // A machine can cause a 401 at will, such as by a path that takes other keys.
                    if answer.is_err() || message.headers.contains_key(WORKSPACE) {
                        keys.doubt(&turn, &why);
                        doubtful.push((turn, why));
                    } else {
                        keys.rest(&turn, why, (self.clock)());
                    }
                    // What the service says about an account tells more than that a key is refused.
                    if refusal
                        .as_ref()
                        .is_none_or(|it| answer.is_ok() && it.is_err())
                    {
                        refusal = Some(answer);
                    }
                }
            }
        }
        // That passes within seconds, so the machine had better ask again than give up.
        if let Some(answer) = unready {
            return Err(answer);
        }
        refusal
            .unwrap_or_else(|| Err(access_failure(AccessError::SignInRequired)))
            .map(|answer| answer.pass(meter))
    }

    /// Send `message` with one key, and once more when that was replaced meanwhile.
    async fn attempt(
        &self,
        upstream: &Upstream,
        message: &Message,
        shared: &SharedAccess,
    ) -> Result<Attempt, Response> {
        let access = match shared.acquire().await {
            Ok(access) => access,
            Err(error) => return Ok(missing(error)),
        };
        let first = self.send(upstream, message, &access.access.token).await?;
        let first = Answer::read(first, &upstream.keys).await?;
        if first.response.status() != StatusCode::UNAUTHORIZED {
            return Ok(first.judged(&upstream.keys));
        }
        let access = match shared.replace_rejected(access.generation).await {
            Ok(access) => access,
            Err(error @ AccessError::Unavailable { .. }) => {
                return Ok(Attempt::Unready(access_failure(error)));
            }
            Err(error) => {
                return Ok(match first.judged(&upstream.keys) {
                    Attempt::Refused(why, _) => Attempt::Refused(why, Err(access_failure(error))),
                    other => other,
                });
            }
        };
        let second = self.send(upstream, message, &access.access.token).await?;
        let second = Answer::read(second, &upstream.keys).await?;
        Ok(second.judged(&upstream.keys))
    }
}

/// What became of a message with one key.
enum Attempt {
    /// For the machine.
    Answered(Answer),
    /// Another key may help. Otherwise the machine gets this.
    Refused(Refused, Result<Answer, Response>),
    /// The key cannot be read or renewed for the moment.
    Unready(Response),
}

/// The broker has no such key now.
fn missing(error: AccessError) -> Attempt {
    let reason = match error {
        AccessError::Unavailable { .. } => return Attempt::Unready(access_failure(error)),
        AccessError::SignInRequired => "missing, or its owner has to sign in again",
        AccessError::Refused => "the service refuses it",
    };
    Attempt::Refused(Refused::key_ended(reason), Err(access_failure(error)))
}

/// An answer of which nothing has reached the machine.
struct Answer {
    response: reqwest::Response,
    /// The beginning of its body, when that was needed.
    begin: Vec<u8>,
}

impl Answer {
    /// Read what may be a refusal of the key.
    async fn read(mut response: reqwest::Response, keys: &Keys) -> Result<Self, Response> {
        let mut begin = Vec::new();
        if keys.may_refuse(response.status().as_u16()) {
            while begin.len() <= MAXIMUM_REFUSAL_BYTES {
                let chunk = (response.chunk().await)
                    .map_err(|_| failure(StatusCode::BAD_GATEWAY, "upstream_interrupted"))?;
                let Some(chunk) = chunk else { break };
                begin.extend_from_slice(&chunk);
            }
        }
        Ok(Self { response, begin })
    }

    fn judged(self, keys: &Keys) -> Attempt {
        let status = self.response.status();
        let refused = (keys.may_refuse(status.as_u16()))
            .then(|| keys.refused(status.as_u16(), &self.begin))
            .flatten();
        match refused {
            None => Attempt::Answered(self),
            // Passing this on would tell the machine that its own token is invalid.
            Some(why) if status == StatusCode::UNAUTHORIZED => {
                Attempt::Refused(why, Err(access_failure(AccessError::Refused)))
            }
            Some(why) => Attempt::Refused(why, Ok(self)),
        }
    }

    fn pass(self, meter: impl FnOnce(bool) -> Meter) -> Response {
        let Self { response, begin } = self;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return access_failure(AccessError::Refused);
        }
        let headers = forwarded_headers(response.headers());
        let events = headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
        // Dropped with the stream, however that ends.
        let meter = status.is_success().then(|| meter(events));
        let rest = futures_util::stream::unfold(Some((response, meter)), |state| async move {
            let (mut response, mut meter) = state?;
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if let Some(meter) = &mut meter {
                        meter.read(&chunk);
                    }
                    Some((Ok(chunk), Some((response, meter))))
                }
                Ok(None) => None,
                // Ending the stream with an error keeps a cut-off answer from looking complete.
                Err(_) => Some((Err(std::io::Error::other("upstream_interrupted")), None)),
            }
        });
        let begin = (!begin.is_empty()).then(|| Ok(Bytes::from(begin)));
        let chunks = futures_util::stream::iter(begin).chain(rest);
        (status, headers, Body::from_stream(chunks)).into_response()
    }
}

struct Message {
    method: reqwest::Method,
    url: Url,
    headers: HeaderMap,
    body: Bytes,
}

async fn sign_in(State(relay): State<Arc<Relay>>, headers: HeaderMap) -> Response {
    let now = (relay.clock)();
    let Some(assertion) = machine_token(&headers) else {
        return denied(Denied::Unauthenticated);
    };
    let signed_in = relay.machines().sign_in(assertion, now);
    match signed_in {
        Ok((token, expires_at)) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "token": token, "expires_at": expires_at })),
        )
            .into_response(),
        Err(error) => denied(error),
    }
}

/// Credential names an owner may grant.
async fn credentials(State(relay): State<Arc<Relay>>, headers: HeaderMap) -> Response {
    match relay.owner(&headers) {
        Ok(()) => {
            let mut names = relay
                .upstreams
                .keys()
                .chain(relay.tokens.keys())
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !matches!(relay.feedback, RelayFeedback::Disabled)
                && !names.contains(&bcode_feedback_models::FEEDBACK_CREDENTIAL_NAME)
            {
                names.push(bcode_feedback_models::FEEDBACK_CREDENTIAL_NAME);
            }
            Json(serde_json::json!({ "credentials": names })).into_response()
        }
        Err(error) => denied(error),
    }
}

/// Authorizes `/v1/feedback/...` requests using the relay's owners and registered machines.
struct RelayFeedbackAuthorizer(Arc<Relay>);

impl bcode_feedback::http_server::FeedbackAuthorizer for RelayFeedbackAuthorizer {
    fn authorize(
        &self,
        headers: &HeaderMap,
    ) -> Result<bcode_feedback::http_server::FeedbackCaller, bcode_feedback::http_server::AuthDenied>
    {
        use bcode_feedback::http_server::{AuthDenied, FeedbackCaller};
        let token = machine_token(headers).ok_or(AuthDenied::Unauthenticated)?;
        let now = (self.0.clock)();
        let machines = self.0.machines();
        if machines.authorize_owner(token, now).is_ok() {
            return Ok(FeedbackCaller::Owner {
                id: "owner".to_owned(),
            });
        }
        match machines.authorize(token, bcode_feedback_models::FEEDBACK_CREDENTIAL_NAME, now) {
            Ok(id) => Ok(FeedbackCaller::Machine { id: id.to_owned() }),
            Err(Denied::Unauthenticated) => Err(AuthDenied::Unauthenticated),
            Err(Denied::Forbidden) => Err(AuthDenied::Forbidden),
            Err(Denied::TooManyTokens) => Err(AuthDenied::TooManyTokens),
        }
    }
}

/// A short-lived token, for tools that must hold one.
async fn token(
    State(relay): State<Arc<Relay>>,
    Path(credential): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = relay.machine(&headers, &credential) {
        return denied(error);
    }
    let Some(shared) = relay.tokens.get(&credential) else {
        return failure(StatusCode::NOT_FOUND, "credential_unknown");
    };
    match shared.acquire().await {
        Ok(access) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({
                "token": access.access.token,
                "expires_at": access.access.expires_at,
            })),
        )
            .into_response(),
        Err(error) => access_failure(error),
    }
}

/// A machine asks its owner for a credential it was not granted.
async fn ask(
    State(relay): State<Arc<Relay>>,
    Path(credential): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = machine_token(&headers) else {
        return denied(Denied::Unauthenticated);
    };
    let asked = {
        let now = (relay.clock)();
        let mut machines = relay.machines();
        machines.active_machine(token, now).map(|id| {
            relay
                .offers(&credential)
                .then(|| machines.request(&id, &credential))
        })
    };
    match asked {
        Ok(Some(saved)) => changed(saved),
        Ok(None) => failure(StatusCode::NOT_FOUND, "credential_unknown"),
        Err(error) => denied(error),
    }
}

/// The owner grants a machine one more credential.
async fn allow(
    State(relay): State<Arc<Relay>>,
    Path((id, credential)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = relay.owner(&headers) {
        return denied(error);
    }
    if !relay.offers(&credential) {
        return failure(StatusCode::NOT_FOUND, "credential_unknown");
    }
    let granted = relay.machines().grant(&id, &credential);
    changed(granted)
}

/// Report a change to one registration.
fn changed(saved: Result<bool, &'static str>) -> Response {
    match saved {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => failure(StatusCode::NOT_FOUND, "machine_unknown"),
        Err(code) => failure(StatusCode::INTERNAL_SERVER_ERROR, code),
    }
}

async fn usage(State(relay): State<Arc<Relay>>, headers: HeaderMap) -> Response {
    match relay.owner(&headers) {
        Ok(()) => relay.usage.report().map_or_else(
            |_| failure(StatusCode::INTERNAL_SERVER_ERROR, "usage_unavailable"),
            |days| Json(serde_json::json!({ "days": days })).into_response(),
        ),
        Err(error) => denied(error),
    }
}

/// How the owner's keys are, by name.
async fn keys(State(relay): State<Arc<Relay>>, headers: HeaderMap) -> Response {
    match relay.owner(&headers) {
        Ok(()) => {
            let now = (relay.clock)();
            let keys: BTreeMap<_, _> = (relay.upstreams.iter())
                .map(|(name, upstream)| (name, upstream.keys.look(now)))
                .collect();
            Json(serde_json::json!({ "keys": keys })).into_response()
        }
        Err(error) => denied(error),
    }
}

async fn list_machines(State(relay): State<Arc<Relay>>, headers: HeaderMap) -> Response {
    match relay.owner(&headers) {
        Ok(()) => Json(serde_json::json!({ "machines": relay.machines().list() })).into_response(),
        Err(error) => denied(error),
    }
}

async fn register(
    State(relay): State<Arc<Relay>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(machine): Json<Machine>,
) -> Response {
    if let Err(error) = relay.owner(&headers) {
        return denied(error);
    }
    // A misspelled name would otherwise only fail later, on the machine.
    if !machine.credentials.iter().all(|name| relay.offers(name)) {
        return failure(StatusCode::NOT_FOUND, "credential_unknown");
    }
    let registered = relay.machines().register(&id, machine);
    match registered {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err("registry_not_saved") => {
            failure(StatusCode::INTERNAL_SERVER_ERROR, "registry_not_saved")
        }
        Err(code) => failure(StatusCode::BAD_REQUEST, code),
    }
}

async fn remove(
    State(relay): State<Arc<Relay>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = relay.owner(&headers) {
        return denied(error);
    }
    let removed = relay.machines().remove(&id);
    changed(removed)
}

/// Coding tools show their user this message at once. They repeat a 403 or 429 for up to minutes, or
/// hide its message.
fn limit_reached(now: u64) -> Response {
    let minutes = until_tomorrow(now).div_ceil(60);
    let message = format!(
        "This machine has used its daily tokens at the auth broker. They start over in {} h {} min, \
         or its owner can raise the limit.",
        minutes / 60,
        minutes % 60
    );
    let error = serde_json::json!({ "type": "invalid_request_error", "message": message });
    let body =
        serde_json::json!({ "type": "error", "code": "daily_limit_reached", "error": error });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn relay(
    State(relay): State<Arc<Relay>>,
    Path((credential, _)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let machine = match relay.machine(&parts.headers, &credential) {
        Ok(machine) => machine,
        Err(error) => return denied(error),
    };
    let Some(upstream) = relay.upstreams.get(&credential) else {
        return failure(StatusCode::NOT_FOUND, "credential_unknown");
    };
    // The undecoded path keeps an encoded separator visible to the check in `Upstream::url`.
    let target = parts
        .uri
        .path()
        .strip_prefix(RELAY_PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(_, path)| Some((path, upstream.url(path, parts.uri.query())?)));
    let Some((path, url)) = target else {
        return failure(StatusCode::BAD_REQUEST, "invalid_path");
    };
    if !upstream.admits(&parts.method, path, &machine) {
        return failure(StatusCode::FORBIDDEN, "request_not_allowed");
    }
    let now = (relay.clock)();
    let limit = relay.machines().daily_tokens(&machine);
    if limit.is_some_and(|limit| relay.usage.today(&machine, now) >= limit) {
        return limit_reached(now);
    }
    let Ok(body) = axum::body::to_bytes(body, MAXIMUM_REQUEST_BYTES).await else {
        return failure(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    };
    let mut headers = forwarded_headers(&parts.headers);
    for name in ACCOUNT_HEADERS {
        headers.remove(name);
    }
    let message = Message {
        method: parts.method,
        url,
        headers,
        body,
    };
    let meter = |events| Meter::new(relay.usage.clone(), machine, credential, now, events);
    relay
        .forward(upstream, &message, meter)
        .await
        .unwrap_or_else(|response| response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contract::RelayStrategy,
        keys::{Choice, Rests},
        machines::tests::{AUDIENCE, assertion, machine, owned},
        shared_access::{AccessToken, Renewal, Renewer},
    };
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    const NOW: u64 = 10_000;

    async fn listen(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}")
    }

    /// Reports what the upstream received.
    async fn echo(request: Request) -> Json<serde_json::Value> {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1024).await.expect("body");
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().expect("text").to_owned()))
            .collect::<BTreeMap<_, _>>();
        Json(serde_json::json!({
            "uri": parts.uri.to_string(),
            "headers": headers,
            "body": String::from_utf8_lossy(&body),
        }))
    }

    /// A credential that never changes.
    fn key(value: &'static str) -> SharedAccess {
        struct Fixed(&'static str);
        impl Renewer for Fixed {
            fn renew(&self, _refused: Option<String>) -> Renewal {
                let token = self.0.to_owned();
                Box::pin(async move {
                    Ok(AccessToken {
                        token,
                        expires_at: NOW + 3600,
                    })
                })
            }
        }
        let unread = AccessToken {
            token: String::new(),
            expires_at: 0,
        };
        SharedAccess::new(unread, Fixed(value), || NOW)
    }

    async fn broker(upstream: Upstream) -> (String, Arc<Relay>) {
        let mut machines = Machines::new(AUDIENCE.into());
        for id in ["vm-a", "vm-b"] {
            machines
                .register(id, machine(&["ai", "git"]))
                .expect("register");
        }
        let upstreams = BTreeMap::from([
            ("ai".to_owned(), upstream.clone()),
            ("private".to_owned(), upstream),
        ]);
        let tokens = BTreeMap::from([
            ("git".to_owned(), key("short-lived")),
            ("secret-git".to_owned(), key("other")),
        ]);
        let relay = Arc::new(Relay::new(machines, upstreams, tokens, || NOW).expect("relay"));
        (listen(Arc::clone(&relay).router()).await, relay)
    }

    async fn sign_in(origin: &str, id: &str) -> String {
        let response = reqwest::Client::new()
            .post(format!("{origin}/v1/token"))
            .bearer_auth(assertion(id, "one", NOW))
            .send()
            .await
            .expect("sign in");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.json::<serde_json::Value>().await.expect("body");
        body["token"].as_str().expect("token").to_owned()
    }

    #[tokio::test]
    async fn the_upstream_gets_the_real_key_and_the_machine_never_does() {
        let origin = listen(Router::new().fallback(echo)).await;
        let upstream = Upstream::new(
            &format!("{origin}/api"),
            CredentialHeader::ApiKey,
            key("real-key"),
        )
        .expect("api");
        let (broker, _) = broker(upstream).await;
        let token = sign_in(&broker, "vm-a").await;
        let response = reqwest::Client::new()
            .post(format!("{broker}/v1/relay/ai/v1/messages?beta=true"))
            // Claude Code sends a helper's token in both headers.
            .bearer_auth(&token)
            .header("x-api-key", &token)
            .header("anthropic-beta", "feature")
            .header("cookie", "session=1")
            .header("x-forwarded-for", "192.0.2.1")
            .header("origin", "https://example.com")
            .header("openai-organization", "another")
            .header("openai-project", "another")
            .header("anthropic-workspace-id", "one")
            .body("question")
            .send()
            .await
            .expect("relayed");
        assert_eq!(response.status(), StatusCode::OK);
        let seen = response.json::<serde_json::Value>().await.expect("body");
        assert_eq!(seen["uri"], "/api/v1/messages?beta=true");
        assert_eq!(seen["body"], "question");
        assert_eq!(seen["headers"]["x-api-key"], "real-key");
        assert_eq!(seen["headers"]["anthropic-beta"], "feature");
        assert_eq!(seen["headers"]["anthropic-workspace-id"], "one");
        for name in [
            "authorization",
            "cookie",
            "x-forwarded-for",
            "origin",
            "openai-organization",
            "openai-project",
        ] {
            assert!(seen["headers"][name].is_null(), "{name}");
        }
        assert!(!seen.to_string().contains(&token));
    }

    #[tokio::test]
    async fn access_needs_a_signed_in_machine_with_that_credential() {
        let origin = listen(Router::new().fallback(echo)).await;
        let upstream =
            Upstream::new(&origin, CredentialHeader::Bearer, key("real-key")).expect("upstream");
        let (broker, relay) = broker(upstream).await;
        let token = sign_in(&broker, "vm-a").await;
        let client = reqwest::Client::new();
        let status = async |path: &str, token: &str| {
            client
                .get(format!("{broker}/v1/relay/{path}"))
                .bearer_auth(token)
                .send()
                .await
                .expect("response")
                .status()
        };
        assert_eq!(status("ai/v1/models", &token).await, StatusCode::OK);
        assert_eq!(
            status("private/v1/models", &token).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status("ai/v1/models", "unknown").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status("ai/a%2f..%2fb", &token).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(relay.machines().remove("vm-a"), Ok(true));
        assert_eq!(
            status("ai/v1/models", &token).await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// Issues `fresh` and counts how often it was asked to.
    struct Counting(Arc<AtomicUsize>);
    impl Renewer for Counting {
        fn renew(&self, _refused: Option<String>) -> Renewal {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(AccessToken {
                    token: "fresh".into(),
                    expires_at: NOW + 3600,
                })
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_machines_share_a_revoked_login_through_one_renewal() {
        async fn only_fresh(headers: HeaderMap) -> StatusCode {
            if headers[header::AUTHORIZATION] == "Bearer fresh" {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }
        let origin = listen(Router::new().fallback(only_fresh)).await;
        let renewals = Arc::new(AtomicUsize::new(0));
        let shared = SharedAccess::new(
            AccessToken {
                token: "revoked".into(),
                expires_at: NOW + 3600,
            },
            Counting(Arc::clone(&renewals)),
            || NOW,
        );
        let upstream = Upstream::new(&origin, CredentialHeader::Bearer, shared).expect("upstream");
        let (broker, _) = broker(upstream).await;
        let mut requests = Vec::new();
        for id in ["vm-a", "vm-b"] {
            let token = sign_in(&broker, id).await;
            for _ in 0..20 {
                let (url, token) = (format!("{broker}/v1/relay/ai/v1/responses"), token.clone());
                requests.push(tokio::spawn(async move {
                    let request = reqwest::Client::new().post(url).bearer_auth(token);
                    request.send().await.expect("response").status()
                }));
            }
        }
        for request in requests {
            assert_eq!(request.await.expect("request"), StatusCode::OK);
        }
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn output_reaches_the_machine_while_the_upstream_is_still_writing() {
        let gate = Arc::new(Semaphore::new(0));
        let upstream_gate = Arc::clone(&gate);
        let stream = move || {
            let gate = Arc::clone(&upstream_gate);
            async move {
                Body::from_stream(futures_util::stream::unfold(0, move |part| {
                    let gate = Arc::clone(&gate);
                    async move {
                        match part {
                            0 => Some((Ok::<_, std::io::Error>("first"), 1)),
                            1 => {
                                gate.acquire().await.expect("gate").forget();
                                Some((Ok("second"), 2))
                            }
                            _ => None,
                        }
                    }
                }))
            }
        };
        let origin = listen(Router::new().fallback(stream)).await;
        let upstream =
            Upstream::new(&origin, CredentialHeader::Bearer, key("real-key")).expect("upstream");
        let (broker, _) = broker(upstream).await;
        let token = sign_in(&broker, "vm-a").await;
        let request = reqwest::Client::new()
            .get(format!("{broker}/v1/relay/ai/v1/stream"))
            .bearer_auth(token);
        let mut response = request.send().await.expect("response");
        let first = tokio::time::timeout(Duration::from_secs(10), response.chunk()).await;
        assert_eq!(
            first.expect("streamed").expect("chunk").expect("data"),
            "first"
        );
        gate.add_permits(1);
        assert_eq!(
            response.chunk().await.expect("chunk").expect("data"),
            "second"
        );
    }

    #[tokio::test]
    async fn an_owner_administers_machines_and_a_machine_cannot() {
        let origin = listen(Router::new().fallback(echo)).await;
        let upstream = Upstream::new(&origin, CredentialHeader::Bearer, key("real-key"));
        let directory = tempfile::tempdir().expect("directory");
        let relay = Relay::new(
            owned(directory.path().join("machines.json")),
            BTreeMap::from([("ai".to_owned(), upstream.expect("upstream"))]),
            BTreeMap::new(),
            || NOW,
        );
        let broker = listen(Arc::new(relay.expect("relay")).router()).await;
        let owner = sign_in(&broker, "laptop").await;
        let client = reqwest::Client::new();
        let send = async |request: reqwest::RequestBuilder, token: &str| {
            request.bearer_auth(token).send().await.expect("response")
        };
        let machines = format!("{broker}/v1/machines");
        let vm = format!("{machines}/vm-a");

        let unknown = client.put(&vm).json(&machine(&["missing"]));
        assert_eq!(send(unknown, &owner).await.status(), StatusCode::NOT_FOUND);
        let added = client.put(&vm).json(&machine(&["ai"]));
        assert_eq!(send(added, &owner).await.status(), StatusCode::NO_CONTENT);
        let listed = send(client.get(&machines), &owner).await;
        let listed = listed.json::<serde_json::Value>().await.expect("body");
        assert_eq!(listed["machines"]["vm-a"]["credentials"][0], "ai");

        let token = sign_in(&broker, "vm-a").await;
        for request in [
            client.get(&machines),
            client.get(format!("{broker}/v1/credentials")),
            client.put(&vm).json(&machine(&["ai"])),
            client.delete(&vm),
        ] {
            assert_eq!(send(request, &token).await.status(), StatusCode::FORBIDDEN);
        }

        let used = client.get(format!("{broker}/v1/relay/ai/v1/models"));
        assert_eq!(
            send(used.try_clone().expect("request"), &token)
                .await
                .status(),
            StatusCode::OK
        );
        let removed = send(client.delete(&vm), &owner).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
        assert_eq!(send(used, &token).await.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_machine_gets_only_the_tokens_it_was_granted() {
        let origin = listen(Router::new().fallback(echo)).await;
        let upstream =
            Upstream::new(&origin, CredentialHeader::Bearer, key("real-key")).expect("upstream");
        let (broker, _) = broker(upstream).await;
        let machine = sign_in(&broker, "vm-a").await;
        let client = reqwest::Client::new();
        let get = async |name: &str, token: &str| {
            client
                .post(format!("{broker}/v1/credentials/{name}/token"))
                .bearer_auth(token)
                .send()
                .await
                .expect("response")
        };
        let issued = get("git", &machine).await;
        assert_eq!(issued.headers()[header::CACHE_CONTROL], "no-store");
        let issued = issued.json::<serde_json::Value>().await.expect("body");
        assert_eq!(issued["token"], "short-lived");
        for (name, token, expected) in [
            ("secret-git", machine.as_str(), StatusCode::FORBIDDEN),
            ("git", "unknown", StatusCode::UNAUTHORIZED),
            // A relayed credential is never handed out.
            ("ai", machine.as_str(), StatusCode::NOT_FOUND),
        ] {
            assert_eq!(get(name, token).await.status(), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn routes_limit_what_a_machine_may_ask() {
        let origin = listen(Router::new().fallback(echo)).await;
        let routes = ["GET /things/*", "POST /machines/{machine}/extend"]
            .map(|route| Route::parse(route).expect("route"));
        let upstream = Upstream::new(&origin, CredentialHeader::Bearer, key("real-key"))
            .expect("upstream")
            .with_routes(routes.into());
        let (broker, _) = broker(upstream).await;
        let token = sign_in(&broker, "vm-a").await;
        let client = reqwest::Client::new();
        for (method, path, allowed) in [
            ("GET", "things/1", true),
            ("GET", "things", false),
            ("GET", "things/1/2", false),
            ("DELETE", "things/1", false),
            ("POST", "machines/vm-a/extend", true),
            ("POST", "machines/vm-b/extend", false),
            ("POST", "machines/%76m-b/extend", false),
        ] {
            let response = client
                .request(
                    method.parse().expect("method"),
                    format!("{broker}/v1/relay/ai/{path}"),
                )
                .bearer_auth(&token)
                .send()
                .await
                .expect("response");
            let expected = if allowed {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(response.status(), expected, "{method} {path}");
        }
        for route in ["/things", "GET things", "get /things", "GET /a//b", "GET /"] {
            assert!(Route::parse(route).is_err(), "{route}");
        }
    }

    #[tokio::test]
    async fn a_machine_over_its_daily_tokens_is_stopped_and_others_are_not() {
        let answer = r#"{"model":"m","usage":{"input_tokens":6,"output_tokens":5}}"#;
        let origin = listen(Router::new().fallback(async move || answer)).await;
        let upstream =
            Upstream::new(&origin, CredentialHeader::Bearer, key("real-key")).expect("upstream");
        let (broker, relay) = broker(upstream).await;
        let mut limited = machine(&["ai"]);
        limited.daily_tokens = Some(20);
        relay.machines().register("vm-a", limited).expect("limited");
        let tokens = [
            sign_in(&broker, "vm-a").await,
            sign_in(&broker, "vm-b").await,
        ];
        let send = async |token: &str| {
            let response = reqwest::Client::new()
                .get(format!("{broker}/v1/relay/ai/v1/models"))
                .bearer_auth(token)
                .send()
                .await
                .expect("response");
            (response.status(), response.text().await.expect("body"))
        };
        for _ in 0..2 {
            assert_eq!(send(&tokens[0]).await, (StatusCode::OK, answer.to_owned()));
        }
        // The last use is counted just after its answer ends.
        while relay.usage.today("vm-a", NOW) < 22 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (status, body) = send(&tokens[0]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("daily_limit_reached"), "{body}");
        assert_eq!(send(&tokens[1]).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_machine_asks_and_only_the_owner_allows() {
        let origin = listen(Router::new().fallback(echo)).await;
        let upstream =
            || Upstream::new(&origin, CredentialHeader::Bearer, key("real-key")).expect("upstream");
        let directory = tempfile::tempdir().expect("directory");
        let mut machines = owned(directory.path().join("machines.json"));
        machines.register("vm-a", machine(&["ai"])).expect("vm");
        let upstreams = ["ai", "more"].map(|name| (name.to_owned(), upstream()));
        let relay = Relay::new(machines, upstreams.into(), BTreeMap::new(), || NOW);
        let relay = Arc::new(relay.expect("relay"));
        let broker = listen(Arc::clone(&relay).router()).await;
        let (owner, vm) = (
            sign_in(&broker, "laptop").await,
            sign_in(&broker, "vm-a").await,
        );
        let client = reqwest::Client::new();
        let status = async |request: reqwest::RequestBuilder, token: &str| {
            let response = request.bearer_auth(token).send().await;
            response.expect("response").status()
        };
        let ask = |name: &str| client.post(format!("{broker}/v1/credentials/{name}/request"));
        let allow = || client.put(format!("{broker}/v1/machines/vm-a/credentials/more"));
        let use_it = || client.get(format!("{broker}/v1/relay/more/v1/models"));

        assert_eq!(status(ask("missing"), &vm).await, StatusCode::NOT_FOUND);
        assert_eq!(
            status(ask("more"), "unknown").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(ask("more"), &vm).await, StatusCode::NO_CONTENT);
        assert!(relay.machines().list()["vm-a"].requested.contains("more"));
        assert_eq!(status(use_it(), &vm).await, StatusCode::FORBIDDEN);
        assert_eq!(status(allow(), &vm).await, StatusCode::FORBIDDEN);
        assert_eq!(status(allow(), &owner).await, StatusCode::NO_CONTENT);
        // The machine keeps its token.
        assert_eq!(status(use_it(), &vm).await, StatusCode::OK);
        assert!(relay.machines().list()["vm-a"].requested.is_empty());
        let report = || client.get(format!("{broker}/v1/usage"));
        assert_eq!(status(report(), &vm).await, StatusCode::FORBIDDEN);
        assert_eq!(status(report(), &owner).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn upstreams_are_https_and_paths_stay_inside_them() {
        let upstream = |base| Upstream::new(base, CredentialHeader::Bearer, key("key"));
        for base in [
            "http://api.example",
            "https://user@api.example",
            "https://api.example?key=1",
            "file:///etc",
        ] {
            assert!(upstream(base).is_err(), "{base}");
        }
        let upstream = upstream("https://api.example/v1").expect("upstream");
        assert_eq!(
            upstream.url("responses", None).expect("url").as_str(),
            "https://api.example/v1/responses"
        );
        for path in [
            "../admin",
            "a/./b",
            "a//b",
            "%2e%2e/admin",
            "a%2Fb",
            "a\\b",
            "",
        ] {
            assert!(upstream.url(path, None).is_none(), "{path}");
        }
    }

    /// A service with several keys, and a broker in front of it whose time the test sets.
    struct Several {
        broker: String,
        relay: Arc<Relay>,
        now: Arc<AtomicU64>,
        /// What the service answers to a key. It serves every other one.
        answers: Arc<Mutex<BTreeMap<String, (u16, serde_json::Value)>>>,
        /// The key and the body of each request that the service got.
        seen: Arc<Mutex<Vec<(String, String)>>>,
        directory: Arc<tempfile::TempDir>,
    }

    const SERVED: &str = r#"{"model":"m","usage":{"input_tokens":6,"output_tokens":5}}"#;

    fn credit() -> (u16, serde_json::Value) {
        let error = serde_json::json!({ "type": "invalid", "message": "No credit is left" });
        (400, serde_json::json!({ "error": error }))
    }

    fn limit() -> (u16, serde_json::Value) {
        let error = serde_json::json!({ "type": "limit", "code": "monthly" });
        (429, serde_json::json!({ "error": error }))
    }

    fn refusals() -> Vec<crate::contract::RelayRefusal> {
        serde_json::from_value(serde_json::json!([
            { "status": 401, "begins": { "error.message": "No browser" }, "meaning": "request" },
            { "status": 400, "begins": { "error.message": "No credit" }, "meaning": "used_up",
              "reason": "out of credit" },
            { "status": 429, "equals": { "error.code": "monthly" }, "meaning": "used_up",
              "reason": "monthly limit", "ends": "next_month" },
        ]))
        .expect("refusals")
    }

    impl Several {
        async fn new(strategy: RelayStrategy, switching: bool) -> Self {
            let directory = Arc::new(tempfile::tempdir().expect("directory"));
            Self::kept_in(directory, NOW, strategy, switching).await
        }

        async fn kept_in(
            directory: Arc<tempfile::TempDir>,
            now: u64,
            strategy: RelayStrategy,
            switching: bool,
        ) -> Self {
            let names = ["first", "second"];
            Self::with(directory, now, strategy, switching, names, key).await
        }

        async fn with<const COUNT: usize>(
            directory: Arc<tempfile::TempDir>,
            now: u64,
            strategy: RelayStrategy,
            switching: bool,
            names: [&'static str; COUNT],
            access: impl Fn(&'static str) -> SharedAccess,
        ) -> Self {
            let now = Arc::new(AtomicU64::new(now));
            let answers = Arc::new(Mutex::new(
                BTreeMap::<String, (u16, serde_json::Value)>::new(),
            ));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let service = {
                let (answers, seen) = (Arc::clone(&answers), Arc::clone(&seen));
                move |uri: axum::http::Uri, headers: HeaderMap, body: String| {
                    let key = headers["x-api-key"].to_str().expect("key").to_owned();
                    let answer = answers.lock().expect("answers").get(&key).cloned();
                    // What takes other keys refuses each of these.
                    let answer = (uri.path().starts_with("/v1/admin"))
                        .then(|| (401, serde_json::json!({})))
                        .or(answer);
                    seen.lock().expect("seen").push((key, body));
                    let (status, body) = answer
                        .unwrap_or_else(|| (200, serde_json::from_str(SERVED).expect("json")));
                    async move { (StatusCode::from_u16(status).expect("status"), Json(body)) }
                }
            };
            let origin = listen(Router::new().fallback(service)).await;
            let keys = names.map(|name| (name.to_owned(), access(name)));
            let rests = Rests::open(directory.path().join("keys.json"));
            let choice = Choice {
                strategy,
                switching,
                refusals: refusals(),
                rests,
            };
            let keys = Keys::new("ai".to_owned(), keys.into(), choice);
            let upstream =
                Upstream::new(&origin, CredentialHeader::ApiKey, keys).expect("upstream");
            let mut machines = owned(directory.path().join("machines.json"));
            machines.register("vm-a", machine(&["ai"])).expect("vm");
            let clock = Arc::clone(&now);
            let relay = Relay::new(
                machines,
                BTreeMap::from([("ai".to_owned(), upstream)]),
                BTreeMap::new(),
                move || clock.load(Ordering::SeqCst),
            );
            let relay = Arc::new(relay.expect("relay"));
            Self {
                broker: listen(Arc::clone(&relay).router()).await,
                relay,
                now,
                answers,
                seen,
                directory,
            }
        }

        fn answer(&self, key: &str, answer: (u16, serde_json::Value)) {
            let mut answers = self.answers.lock().expect("answers");
            answers.insert(key.to_owned(), answer);
        }

        fn serve(&self, key: &str) {
            self.answers.lock().expect("answers").remove(key);
        }

        /// The keys that the service got since the last look.
        fn used(&self) -> Vec<String> {
            let seen = std::mem::take(&mut *self.seen.lock().expect("seen"));
            seen.into_iter().map(|(key, _)| key).collect()
        }

        async fn token(&self, id: &str) -> String {
            let now = self.now.load(Ordering::SeqCst);
            let request = reqwest::Client::new()
                .post(format!("{}/v1/token", self.broker))
                .bearer_auth(assertion(id, &format!("{now}-{id}"), now));
            let answer = request.send().await.expect("sign in");
            let answer = answer.json::<serde_json::Value>().await.expect("body");
            answer["token"].as_str().expect("token").to_owned()
        }

        async fn send(&self, token: &str) -> (StatusCode, serde_json::Value) {
            self.ask(token, "messages", HeaderMap::new()).await
        }

        async fn ask(
            &self,
            token: &str,
            path: &str,
            headers: HeaderMap,
        ) -> (StatusCode, serde_json::Value) {
            let request = reqwest::Client::new()
                .post(format!("{}/v1/relay/ai/v1/{path}", self.broker))
                .headers(headers)
                .bearer_auth(token)
                .body("question");
            let answer = request.send().await.expect("answer");
            (answer.status(), answer.json().await.expect("body"))
        }

        fn look(&self) -> serde_json::Value {
            let now = self.now.load(Ordering::SeqCst);
            serde_json::to_value(self.relay.upstreams["ai"].keys.look(now)).expect("look")
        }
    }

    #[tokio::test]
    async fn a_request_goes_on_with_the_next_key_and_the_machine_notices_nothing() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        let token = several.token("vm-a").await;
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        assert_eq!(several.used(), ["first"]);

        several.answer("first", credit());
        let (status, body) = several.send(&token).await;
        assert_eq!(
            (status, body.to_string()),
            (StatusCode::OK, {
                let served: serde_json::Value = serde_json::from_str(SERVED).expect("json");
                served.to_string()
            })
        );
        let seen = several.seen.lock().expect("seen").clone();
        let asked = ["first", "second"].map(|key| (key.to_owned(), "question".to_owned()));
        assert_eq!(seen, asked);
        several.used();

        // The first one rests, so it is not asked each time.
        several.send(&token).await;
        assert_eq!(several.used(), ["second"]);
        let look = several.look();
        assert_eq!(look[0]["state"], "rests");
        assert_eq!(look[0]["reason"], "out of credit");
        assert_eq!(look[0]["cooldown_until_unix"], NOW + 300);
        assert_eq!(look[1]["state"], "used");
        // Requests that were served count once each, whatever it took.
        while several.relay.usage.today("vm-a", NOW) < 33 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let report = several.relay.usage.report().expect("report").to_string();
        assert!(report.contains(r#""requests":3"#), "{report}");
    }

    #[tokio::test]
    async fn a_key_is_tried_again_after_growing_pauses_and_preferred_once_it_works() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        several.answer("first", credit());
        for (after, used) in [
            (0, &["first", "second"][..]),
            (299, &["second"]),
            (300, &["first", "second"]),
            (899, &["second"]),
            (900, &["first", "second"]),
        ] {
            several.now.store(NOW + after, Ordering::SeqCst);
            let token = several.token("vm-a").await;
            assert_eq!(several.send(&token).await.0, StatusCode::OK);
            assert_eq!(several.used(), used, "after {after}");
        }
        several.serve("first");
        several.now.store(NOW + 900 + 1200, Ordering::SeqCst);
        let token = several.token("vm-a").await;
        for _ in 0..2 {
            several.send(&token).await;
        }
        assert_eq!(several.used(), ["first", "first"]);
        assert_eq!(several.look()[0]["state"], "used");
        assert_eq!(several.look()[1]["state"], "ready");
    }

    #[tokio::test]
    async fn what_rests_survives_a_restart_and_a_known_end_counts() {
        // 2026-12-29 and 2027-01-01, at 00:00 UTC.
        const DECEMBER: u64 = 1_798_502_400;
        const JANUARY: u64 = 1_798_761_600;
        let directory = Arc::new(tempfile::tempdir().expect("directory"));
        let start =
            |now| Several::kept_in(Arc::clone(&directory), now, RelayStrategy::Failover, true);
        let several = start(DECEMBER).await;
        several.answer("first", limit());
        let token = several.token("vm-a").await;
        several.send(&token).await;
        assert_eq!(several.look()[0]["cooldown_until_unix"], JANUARY);

        let again = start(JANUARY - 1).await;
        let token = again.token("vm-a").await;
        again.send(&token).await;
        assert_eq!(again.used(), ["second"]);
        again.now.store(JANUARY, Ordering::SeqCst);
        again.send(&token).await;
        assert_eq!(again.used(), ["first"]);
        let kept = std::fs::read_to_string(again.directory.path().join("keys.json"));
        assert_eq!(kept.expect("kept"), r#"{"ai":{}}"#);
    }

    #[tokio::test]
    async fn when_all_are_used_up_the_machine_gets_what_the_service_says() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        several.answer("first", credit());
        several.answer("second", (401, serde_json::json!({})));
        let token = several.token("vm-a").await;
        for _ in 0..2 {
            let (status, body) = several.send(&token).await;
            assert_eq!((status.as_u16(), body), credit());
        }
        // The second is not known to be at fault. The first is asked again, as its owner may have paid.
        assert_eq!(several.used(), ["first", "second", "second", "first"]);
        several.serve("first");
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        assert_eq!(several.look()[0]["state"], "used");
        assert_eq!(several.look()[1]["state"], "rests");
    }

    #[tokio::test]
    async fn a_request_that_every_key_refuses_has_none_rest() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        several.answer("first", credit());
        let token = several.token("vm-a").await;
        several.send(&token).await;
        for _ in 0..3 {
            let answer = several.ask(&token, "admin/keys", HeaderMap::new()).await;
            assert_eq!(answer.0, StatusCode::FORBIDDEN);
        }
        assert_eq!(several.look()[1]["state"], "used");
        let reason = "was refused lately: the service refuses it";
        assert_eq!(several.look()[1]["reason"], reason);
        several.used();
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        assert_eq!(several.used(), ["second"]);
        assert!(several.look()[1]["reason"].is_null());

        // One that another key makes up for does not count any more.
        several.serve("first");
        several.answer("first", (401, serde_json::json!({})));
        several.now.store(NOW + 300, Ordering::SeqCst);
        let token = several.token("vm-a").await;
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        let look = several.look();
        assert_eq!(look[0]["state"], "rests");
        assert_eq!(look[0]["reason"], "the service refuses it");
    }

    #[tokio::test]
    async fn a_limit_of_a_workspace_that_the_machine_named_is_not_the_keys() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        for key in ["first", "second"] {
            several.answer(key, limit());
        }
        let token = several.token("vm-a").await;
        let headers = || HeaderMap::from_iter([(WORKSPACE, HeaderValue::from_static("one"))]);
        let (status, body) = several.ask(&token, "messages", headers()).await;
        assert_eq!((status.as_u16(), body), limit());
        assert_eq!(several.look()[0]["state"], "used");
        several.serve("second");
        several.ask(&token, "messages", headers()).await;
        assert_eq!(several.look()[0]["state"], "rests");
    }

    #[tokio::test]
    async fn an_error_of_a_later_key_does_not_hide_that_one_is_used_up() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        let error = |status: u16| (status, serde_json::json!({ "error": { "type": "other" } }));
        let token = several.token("vm-a").await;
        for (first, second, told) in [
            (limit(), error(404), limit()),
            (limit(), error(429), error(429)),
            (limit(), error(500), error(500)),
            // A key that is not accepted says nothing about the other one's answer.
            ((401, serde_json::json!({})), error(404), error(404)),
        ] {
            several.answer("first", first);
            several.answer("second", second);
            let headers = HeaderMap::from_iter([(WORKSPACE, HeaderValue::from_static("one"))]);
            let (status, body) = several.ask(&token, "messages", headers).await;
            assert_eq!((status.as_u16(), body), told);
        }
    }

    #[tokio::test]
    async fn a_payment_for_any_of_them_counts_at_once() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        for key in ["first", "second"] {
            several.answer(key, credit());
        }
        let token = several.token("vm-a").await;
        several.send(&token).await;
        several.used();
        several.serve("second");
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        assert_eq!(several.used(), ["first", "second"]);
        assert_eq!(several.look()[1]["state"], "used");
        assert_eq!(several.look()[0]["cooldown_until_unix"], NOW + 300);
    }

    #[tokio::test]
    async fn a_key_that_cannot_be_read_now_leaves_the_request_to_another() {
        struct Never;
        impl Renewer for Never {
            fn renew(&self, _refused: Option<String>) -> Renewal {
                Box::pin(async { Err(crate::shared_access::RenewError::Unavailable) })
            }
        }
        let access = |name| {
            if name == "first" {
                let unread = AccessToken {
                    token: String::new(),
                    expires_at: 0,
                };
                SharedAccess::new(unread, Never, || NOW)
            } else {
                key(name)
            }
        };
        let directory = Arc::new(tempfile::tempdir().expect("directory"));
        let names = ["first", "second"];
        let failover = RelayStrategy::Failover;
        let several = Several::with(directory, NOW, failover, true, names, access).await;
        let token = several.token("vm-a").await;
        assert_eq!(several.send(&token).await.0, StatusCode::OK);
        assert_eq!(several.used(), ["second"]);
        // It may be back in a moment, so nobody is told that there is no credit.
        several.answer("second", credit());
        let status = several.send(&token).await.0;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(several.look()[0]["state"], "used");
    }

    #[tokio::test]
    async fn what_passes_by_itself_or_is_the_requests_fault_moves_to_no_other_key() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        let token = several.token("vm-a").await;
        let error = |status: u16, message: &str| {
            let error = serde_json::json!({ "type": "invalid", "message": message });
            (status, serde_json::json!({ "error": error }))
        };
        for answer in [
            error(429, "Too many requests"),
            error(529, "Overloaded"),
            error(400, "messages: this is wrong"),
            error(403, "Not permitted"),
            error(500, "No credit"),
            error(400, &"x".repeat(200 * 1024)),
        ] {
            several.answer("first", answer.clone());
            let (status, body) = several.send(&token).await;
            assert_eq!((status.as_u16(), body), answer);
            assert_eq!(several.used(), ["first"]);
        }
        // This one is about the request too, but must not look as if the machine's token was wrong.
        several.answer("first", error(401, "No browser may ask"));
        assert_eq!(several.send(&token).await.0, StatusCode::FORBIDDEN);
        assert!(!several.used().contains(&"second".to_owned()));
        assert_eq!(several.look()[0]["state"], "used");
    }

    #[tokio::test]
    async fn without_switching_only_the_first_key_is_used() {
        let several = Several::new(RelayStrategy::Failover, false).await;
        several.answer("first", credit());
        let token = several.token("vm-a").await;
        for _ in 0..2 {
            let (status, body) = several.send(&token).await;
            assert_eq!((status.as_u16(), body), credit());
        }
        assert_eq!(several.used(), ["first", "first"]);
        assert_eq!(several.look()[1]["state"], "off");
    }

    #[tokio::test]
    async fn round_robin_takes_turns_among_keys_that_work() {
        let several = Several::new(RelayStrategy::RoundRobin, true).await;
        let token = several.token("vm-a").await;
        for _ in 0..3 {
            several.send(&token).await;
        }
        assert_eq!(several.used(), ["first", "second", "first"]);
        several.answer("second", credit());
        for _ in 0..3 {
            assert_eq!(several.send(&token).await.0, StatusCode::OK);
        }
        assert_eq!(several.used(), ["second", "first", "first", "first"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_requests_that_are_refused_together_count_as_one() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        several.answer("first", credit());
        let token = several.token("vm-a").await;
        let all = (0..20).map(|_| several.send(&token));
        for (status, _) in futures_util::future::join_all(all).await {
            assert_eq!(status, StatusCode::OK);
        }
        assert_eq!(several.look()[0]["cooldown_until_unix"], NOW + 300);
    }

    #[tokio::test]
    async fn only_the_owner_sees_how_the_keys_are() {
        let several = Several::new(RelayStrategy::Failover, true).await;
        let ask = async |token: String| {
            let request = reqwest::Client::new().get(format!("{}/v1/keys", several.broker));
            request.bearer_auth(token).send().await.expect("answer")
        };
        let machine = ask(several.token("vm-a").await).await;
        assert_eq!(machine.status(), StatusCode::FORBIDDEN);
        let owner = ask(several.token("laptop").await).await;
        let look = owner.json::<serde_json::Value>().await.expect("body");
        assert_eq!(look["keys"]["ai"][0]["name"], "first");
        assert_eq!(look["keys"]["ai"][0]["state"], "used");
    }

    fn feedback_report_payload(session: &str, transcript: &str) -> serde_json::Value {
        serde_json::json!({
            "report": {
                "app": "bcode",
                "title": "shell.run failed",
                "what_happened": "shell.run returned error",
                "fingerprint": "tool_error:shell.run:internal"
            },
            "reporter": {
                "kind": "agent",
                "session_id": session,
                "app_version": "0.9.0",
                "repository": "BSteffaniak/bcode"
            },
            "delivery_id": format!("d-{session}"),
            "transcript": {
                "text": transcript,
                "bytes": transcript.len(),
                "truncated": false
            }
        })
    }

    async fn start_feedback_broker(dir: &std::path::Path) -> (String, tokio::task::JoinHandle<()>) {
        let store = bcode_feedback::FeedbackStore::open_in_state_dir(dir).expect("store");
        let owners = BTreeMap::from([(
            "owner".to_owned(),
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo".to_owned(),
        )]);
        let mut machines = Machines::open(
            crate::machines::tests::AUDIENCE.into(),
            owners,
            dir.join("machines.json"),
        )
        .expect("machines");
        machines
            .register("vm-a", crate::machines::tests::machine(&["feedback"]))
            .expect("register vm-a");
        machines
            .register("vm-b", crate::machines::tests::machine(&["feedback"]))
            .expect("register vm-b");
        machines
            .register("vm-no-fb", crate::machines::tests::machine(&[]))
            .expect("register vm-no-fb");
        let relay = Arc::new(
            Relay::new(machines, BTreeMap::new(), BTreeMap::new(), || NOW)
                .expect("relay")
                .with_feedback(store),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, relay.router()).await;
        });
        (base, server)
    }

    async fn sign_in_test_broker(
        http: &reqwest::Client,
        base: &str,
        id: &str,
        jti: &str,
    ) -> String {
        let assertion = crate::machines::tests::assertion(id, jti, NOW);
        let res = http
            .post(format!("{base}/v1/token"))
            .bearer_auth(assertion)
            .send()
            .await
            .expect("sign in");
        assert_eq!(res.status(), StatusCode::OK);
        res.json::<serde_json::Value>().await.expect("json")["token"]
            .as_str()
            .expect("token")
            .to_owned()
    }

    async fn post_feedback_report(
        http: &reqwest::Client,
        base: &str,
        token: &str,
        session: &str,
        transcript: &str,
    ) -> serde_json::Value {
        http.post(format!("{base}/v1/feedback/reports"))
            .bearer_auth(token)
            .json(&feedback_report_payload(session, transcript))
            .send()
            .await
            .expect("report")
            .json()
            .await
            .expect("report json")
    }

    async fn assert_machine_revocation_keeps_transcript(
        http: &reqwest::Client,
        base: &str,
        owner_token: &str,
        beta_token: &str,
        item_id: u64,
        occ_b_id: u64,
    ) {
        let remove = http
            .delete(format!("{base}/v1/machines/vm-b"))
            .bearer_auth(owner_token)
            .send()
            .await
            .expect("remove");
        assert_eq!(remove.status(), StatusCode::NO_CONTENT);
        let revoked = http
            .post(format!("{base}/v1/feedback/reports"))
            .bearer_auth(beta_token)
            .json(&feedback_report_payload("s-b2", "revoked"))
            .send()
            .await
            .expect("revoked");
        assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
        let transcript: serde_json::Value = http
            .get(format!(
                "{base}/v1/feedback/items/fb-{item_id}/occurrences/{occ_b_id}/transcript"
            ))
            .bearer_auth(owner_token)
            .send()
            .await
            .expect("owner transcript")
            .json()
            .await
            .expect("json");
        assert_eq!(transcript["text"], "vm-b transcript");
    }

    #[tokio::test]
    async fn broker_serves_shared_feedback_with_per_machine_credentials_and_least_privilege() {
        let dir = tempfile::tempdir().expect("dir");
        let (base, server) = start_feedback_broker(dir.path()).await;
        let http = reqwest::Client::new();
        let owner_token = sign_in_test_broker(&http, &base, "owner", "o1").await;
        let alpha_token = sign_in_test_broker(&http, &base, "vm-a", "a1").await;
        let beta_token = sign_in_test_broker(&http, &base, "vm-b", "b1").await;
        let ungranted_token = sign_in_test_broker(&http, &base, "vm-no-fb", "n1").await;

        let creds: serde_json::Value = http
            .get(format!("{base}/v1/credentials"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .expect("creds")
            .json()
            .await
            .expect("json");
        assert!(
            creds["credentials"]
                .as_array()
                .expect("array")
                .iter()
                .any(|v| v.as_str() == Some("feedback"))
        );

        let denied_res = http
            .post(format!("{base}/v1/feedback/reports"))
            .bearer_auth(&ungranted_token)
            .json(&feedback_report_payload("s-0", "denied"))
            .send()
            .await
            .expect("denied");
        assert_eq!(denied_res.status(), StatusCode::FORBIDDEN);

        let first =
            post_feedback_report(&http, &base, &alpha_token, "s-a", "vm-a transcript").await;
        let second =
            post_feedback_report(&http, &base, &beta_token, "s-b", "vm-b transcript").await;
        assert_eq!(first["item"], second["item"]);
        let item_id = first["item"].as_u64().expect("item id");

        assert_eq!(
            http.post(format!("{base}/v1/feedback/items/search"))
                .bearer_auth(&alpha_token)
                .json(&serde_json::json!({ "limit": 25 }))
                .send()
                .await
                .expect("search")
                .status(),
            StatusCode::OK
        );
        let item: serde_json::Value = http
            .get(format!("{base}/v1/feedback/items/fb-{item_id}"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .expect("get")
            .json()
            .await
            .expect("json");
        assert_eq!(item["occurrences"].as_array().expect("occ").len(), 2);
        let occ_b_id = item["occurrences"][0]["id"].as_u64().expect("occ b");
        assert_eq!(item["occurrences"][0]["reporter"]["machine"], "vm-b");
        assert_eq!(item["occurrences"][1]["reporter"]["machine"], "vm-a");

        let transcript_denied = http
            .get(format!(
                "{base}/v1/feedback/items/fb-{item_id}/occurrences/{occ_b_id}/transcript"
            ))
            .bearer_auth(&alpha_token)
            .send()
            .await
            .expect("transcript");
        assert_eq!(transcript_denied.status(), StatusCode::FORBIDDEN);
        let resolve_denied = http
            .post(format!("{base}/v1/feedback/items/fb-{item_id}/resolve"))
            .bearer_auth(&alpha_token)
            .json(&serde_json::json!({ "id": item_id, "note": "no" }))
            .send()
            .await
            .expect("resolve");
        assert_eq!(resolve_denied.status(), StatusCode::FORBIDDEN);

        assert_machine_revocation_keeps_transcript(
            &http,
            &base,
            &owner_token,
            &beta_token,
            item_id,
            occ_b_id,
        )
        .await;
        server.abort();
    }

    #[tokio::test]
    async fn broker_isolates_unavailable_feedback_store_from_unrelated_relay_routes() {
        let dir = tempfile::tempdir().expect("dir");
        let owners = BTreeMap::from([(
            "owner".to_owned(),
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo".to_owned(),
        )]);
        let machines = Machines::open(
            crate::machines::tests::AUDIENCE.into(),
            owners,
            dir.path().join("machines.json"),
        )
        .expect("machines");
        let relay = Arc::new(
            Relay::new(machines, BTreeMap::new(), BTreeMap::new(), || NOW)
                .expect("relay")
                .with_feedback_unavailable(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "maintenance_required",
                    "unsupported feedback store schema version 999".to_owned(),
                ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, relay.router()).await;
        });

        let http = reqwest::Client::new();
        // Unrelated broker endpoints still work normally.
        let owner_token = sign_in_test_broker(&http, &base, "owner", "iso-1").await;
        let creds_res = http
            .get(format!("{base}/v1/credentials"))
            .bearer_auth(&owner_token)
            .send()
            .await
            .expect("creds");
        assert_eq!(creds_res.status(), StatusCode::OK);

        // Feedback routes fail closed with actionable maintenance status.
        let fb_res = http
            .post(format!("{base}/v1/feedback/reports"))
            .bearer_auth(&owner_token)
            .json(&feedback_report_payload("s-iso", "tx"))
            .send()
            .await
            .expect("fb");
        assert_eq!(fb_res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = fb_res.json().await.expect("json");
        assert_eq!(body["code"], "maintenance_required");

        server.abort();
    }

    #[tokio::test]
    async fn broker_applies_non_default_feedback_caps_across_machines() {
        let dir = tempfile::tempdir().expect("dir");
        let store = bcode_feedback::FeedbackStore::open_in_state_dir(dir.path()).expect("store");
        let owners = BTreeMap::from([(
            "owner".to_owned(),
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo".to_owned(),
        )]);
        let mut machines = Machines::open(
            crate::machines::tests::AUDIENCE.into(),
            owners,
            dir.path().join("machines.json"),
        )
        .expect("machines");
        machines
            .register("vm-a", crate::machines::tests::machine(&["feedback"]))
            .expect("vm-a");
        machines
            .register("vm-b", crate::machines::tests::machine(&["feedback"]))
            .expect("vm-b");
        let options = bcode_feedback::http_server::FeedbackHttpOptions {
            policy: bcode_feedback_models::ReportPolicy {
                max_new_per_session: 1,
                max_new_per_day: 2,
                ..bcode_feedback_models::ReportPolicy::default()
            },
            agent_resolution_disabled: false,
        };
        let relay = Arc::new(
            Relay::new(machines, BTreeMap::new(), BTreeMap::new(), || NOW)
                .expect("relay")
                .with_feedback_options(store, options),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, relay.router()).await;
        });

        let http = reqwest::Client::new();
        let alpha = sign_in_test_broker(&http, &base, "vm-a", "cap-a").await;
        let beta = sign_in_test_broker(&http, &base, "vm-b", "cap-b").await;
        let send = |token: String, session: &'static str, fp: &'static str, did: &'static str| {
            let http = http.clone();
            let base = base.clone();
            async move {
                http.post(format!("{base}/v1/feedback/reports"))
                    .bearer_auth(token)
                    .json(&serde_json::json!({
                        "report": {
                            "app": "bcode",
                            "title": format!("{fp} failed"),
                            "what_happened": "broke",
                            "fingerprint": fp
                        },
                        "reporter": { "kind": "agent", "session_id": session },
                        "delivery_id": did
                    }))
                    .send()
                    .await
                    .expect("send")
                    .json::<serde_json::Value>()
                    .await
                    .expect("json")
            }
        };
        assert_eq!(
            send(alpha.clone(), "s-1", "tool_error:a1:internal", "c1").await["state"],
            "filed"
        );
        // Same machine + session hits non-default max_new_per_session = 1.
        assert_eq!(
            send(alpha, "s-1", "tool_error:a2:internal", "c2").await["state"],
            "held"
        );
        // Second machine files 2nd global item, then 3rd hits max_new_per_day = 2.
        assert_eq!(
            send(beta.clone(), "s-1", "tool_error:b1:internal", "c3").await["state"],
            "filed"
        );
        assert_eq!(
            send(beta, "s-2", "tool_error:b2:internal", "c4").await["state"],
            "held"
        );
        server.abort();
    }
}
