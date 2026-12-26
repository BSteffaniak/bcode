//! Forwards a machine's API requests, adding a credential the machine never sees.
use crate::{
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
use reqwest::Url;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// Large enough for long conversations that carry images.
const MAXIMUM_REQUEST_BYTES: usize = 64 * 1024 * 1024;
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
    credential: SharedAccess,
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
        credential: SharedAccess,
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
            credential,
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

/// Serves registered machines and relays their requests.
pub struct Relay {
    client: reqwest::Client,
    machines: Mutex<Machines>,
    upstreams: BTreeMap<String, Upstream>,
    tokens: BTreeMap<String, SharedAccess>,
    usage: Usage,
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
            clock: Box::new(clock),
        })
    }

    /// Record what machines use in `usage`.
    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    fn offers(&self, credential: &str) -> bool {
        self.upstreams.contains_key(credential) || self.tokens.contains_key(credential)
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
    /// asking for credentials.
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/v1/credentials", get(credentials))
            .route("/v1/credentials/{credential}/token", post(token))
            .route("/v1/credentials/{credential}/request", post(ask))
            .route("/v1/machines", get(list_machines))
            .route("/v1/machines/{id}", put(register).delete(remove))
            .route("/v1/machines/{id}/credentials/{credential}", put(allow))
            .route("/v1/usage", get(usage))
            .route("/v1/token", post(sign_in))
            .route("/v1/relay/{credential}/{*path}", any(relay))
            .layer(DefaultBodyLimit::max(MAXIMUM_REQUEST_BYTES))
            .with_state(self)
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

    async fn forward(
        &self,
        upstream: &Upstream,
        message: &Message,
        meter: impl FnOnce(bool) -> Meter + Send,
    ) -> Result<Response, Response> {
        let shared = &upstream.credential;
        let access = shared.acquire().await.map_err(access_failure)?;
        let mut response = self.send(upstream, message, &access.access.token).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            // The upstream refused the credential before doing any work, so repeating the request
            // once with its replacement cannot duplicate that work.
            let access = shared
                .replace_rejected(access.generation)
                .await
                .map_err(access_failure)?;
            response = self.send(upstream, message, &access.access.token).await?;
        }
        if response.status() == StatusCode::UNAUTHORIZED {
            // Passing this on would tell the machine that its own token is invalid.
            return Err(failure(StatusCode::FORBIDDEN, "credential_refused"));
        }
        let status = response.status();
        let headers = forwarded_headers(response.headers());
        let events = headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
        // Dropped with the stream, however that ends.
        let meter = status.is_success().then(|| meter(events));
        let chunks = futures_util::stream::unfold(Some((response, meter)), |state| async move {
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
        Ok((status, headers, Body::from_stream(chunks)).into_response())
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
            let names = relay
                .upstreams
                .keys()
                .chain(relay.tokens.keys())
                .collect::<Vec<_>>();
            Json(serde_json::json!({ "credentials": names })).into_response()
        }
        Err(error) => denied(error),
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
    let message = Message {
        method: parts.method,
        url,
        headers: forwarded_headers(&parts.headers),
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
        machines::tests::{AUDIENCE, assertion, machine, owned},
        shared_access::{AccessToken, Renewal, Renewer},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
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
        for name in ["authorization", "cookie", "x-forwarded-for"] {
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
}
