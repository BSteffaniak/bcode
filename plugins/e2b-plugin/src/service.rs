//! Requests to the API of a service, with its ways to say no.
use crate::config::Entry;
use bcode_machine_models::Refused;
use reqwest::{Client, Method, Response, StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::time::{Duration, Instant};

pub const NOT_FOUND: &str = "machine_not_found";
/// The key is not valid any more.
pub const REVOKED: &str = "machine_signed_out";
pub const UNSUPPORTED: &str = "machine_unsupported";
const FAILED: &str = "machine_failed";

/// How long reading may take. Clients wait 20 seconds for a list.
const READING: Duration = Duration::from_secs(18);
/// How long one change may take. The first machine of a new template takes minutes.
const CHANGING: Duration = Duration::from_mins(5);
/// Before reading again, when the service does not say how long to wait.
const PAUSE: Duration = Duration::from_secs(2);
/// More pages than any account has. A service that never ends its list must not keep us.
const MOST_PAGES: usize = 200;

/// Why an operation failed.
#[derive(Clone, Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// The service's own identifier of it.
    pub reason: String,
    /// The answer's status, when there was one.
    pub status: Option<StatusCode>,
    /// Whether the service may have done it nevertheless.
    pub is_unsure: bool,
    /// How long to wait before the same request may succeed.
    pub again_after: Option<Duration>,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: String::new(),
            status: None,
            is_unsure: false,
            again_after: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(FAILED, message)
    }

    fn lost(name: &str, error: &reqwest::Error) -> Self {
        let what = if error.is_connect() {
            format!("{name} cannot be reached")
        } else if error.is_timeout() {
            format!("{name} did not answer in time")
        } else {
            format!("the connection to {name} was lost")
        };
        Self {
            // What was never sent was never done.
            is_unsure: !error.is_connect(),
            ..Self::failed(what)
        }
    }

    /// An answer that was not understood, to something that may have been done.
    fn unexpected(name: &str) -> Self {
        Self {
            is_unsure: true,
            ..Self::failed(format!("{name} gave an unexpected answer"))
        }
    }

    /// What the service says in an answer.
    fn told(entry: &Entry, status: StatusCode, body: &Value, wait: Option<Duration>) -> Self {
        let text = |name: &str| body[name].as_str().map(str::to_owned);
        let reason = text("reason")
            .or_else(|| text("error_code"))
            .unwrap_or_default();
        let words = text("message").unwrap_or_else(|| status.to_string());
        let message = match status {
            StatusCode::UNAUTHORIZED => format!(
                "{} does not take the key; use `bcode machine login {}`",
                entry.name, entry.id
            ),
            _ => format!("{} says: {words}", entry.name),
        };
        let is_unclear = matches!(
            &*reason,
            "idempotency_in_progress"
                | "idempotency_outcome_unknown"
                | "idempotency_request_mismatch"
        );
        Self {
            code: if status == StatusCode::UNAUTHORIZED {
                REVOKED
            } else {
                FAILED
            },
            message,
            is_unsure: is_unclear || (status.is_server_error() && !is_full(&reason)),
            status: Some(status),
            again_after: matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
            .then(|| wait.unwrap_or(PAUSE)),
            reason,
        }
    }

    /// Why there is no machine, when that is certain after a request for one.
    pub fn refusal(&self) -> Option<Refused> {
        if self.is_unsure {
            return None;
        }
        Some(match (self.status, &*self.reason) {
            // The machine of this attempt was there and ended.
            (_, "idempotency_minivm_ended") => Refused::None,
            (None, _) => Refused::Down,
            (_, reason) if is_full(reason) => Refused::Full,
            (Some(StatusCode::TOO_MANY_REQUESTS), _) => Refused::Limit,
            _ => Refused::Impossible,
        })
    }
}

/// Whether the service has no place now, so that it surely made nothing.
fn is_full(reason: &str) -> bool {
    matches!(
        reason,
        "capacity_exhausted"
            | "cpu_saturated"
            | "sandbox_capacity_unavailable"
            | "sandbox_no_compatible_node"
    )
}

/// The API of one service with one key.
pub struct Service {
    client: Client,
    entry: Entry,
    key: String,
}

impl Service {
    pub fn new(entry: Entry, key: String) -> Result<Self, Failure> {
        let client = Client::builder()
            // The key must not go anywhere else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| Failure::failed("could not prepare a connection"))?;
        Ok(Self { client, entry, key })
    }

    pub async fn read<T: DeserializeOwned>(&self, path: &str) -> Result<T, Failure> {
        let (text, _) = self.patiently(path, &[]).await?;
        self.understood(&text)
    }

    /// Every item of a list that comes in pages.
    pub async fn read_all<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>, Failure> {
        let mut items = Vec::new();
        let mut next: Option<String> = None;
        for _ in 0..MOST_PAGES {
            let mut query = query.to_vec();
            query.push(("limit", "100"));
            query.extend(next.as_deref().map(|next| ("nextToken", next)));
            let (text, after) = self.patiently(path, &query).await?;
            items.extend(self.understood::<Vec<T>>(&text)?);
            next = after.filter(|after| !after.is_empty());
            if next.is_none() {
                return Ok(items);
            }
        }
        Err(Failure::unexpected(&self.entry.name))
    }

    /// Change something, or make something, which is asked for once.
    pub async fn change(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        once: Option<&str>,
    ) -> Result<Value, Failure> {
        let mut request = self.request(method, path).timeout(CHANGING);
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(once) = once {
            request = request.header("Idempotency-Key", once);
        }
        let (text, _) = self.answer(request).await?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        self.understood(&text)
    }

    /// Read, and again while the service has no time.
    async fn patiently(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<(String, Option<String>), Failure> {
        let began = Instant::now();
        loop {
            let left = READING.saturating_sub(began.elapsed()).max(PAUSE);
            let request = self.request(Method::GET, path).query(query).timeout(left);
            let failure = match self.answer(request).await {
                Ok(answer) => return Ok(answer),
                Err(failure) => failure,
            };
            match failure.again_after {
                Some(wait) if began.elapsed() + wait + PAUSE < READING => {
                    tokio::time::sleep(wait).await;
                }
                _ => return Err(failure),
            }
        }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let address = format!("{}{path}", self.entry.api.trim_end_matches('/'));
        let request = self.client.request(method, address);
        request.header("X-API-Key", &self.key)
    }

    /// The text of a good answer, and where its list goes on.
    async fn answer(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<(String, Option<String>), Failure> {
        let lost = |error: reqwest::Error| Failure::lost(&self.entry.name, &error);
        let response = request.send().await.map_err(lost)?;
        let status = response.status();
        let header = |name: &str| header_of(&response, name);
        let next = header("x-next-token");
        let wait = header(header::RETRY_AFTER.as_str());
        let wait = wait
            .and_then(|wait| wait.parse().ok())
            .map(Duration::from_secs);
        // Whatever the service repeats, the key is not shown.
        let text = response.text().await.map_err(lost)?;
        let text = text.replace(&self.key, "[key]");
        if status.is_success() {
            return Ok((text, next));
        }
        let body = serde_json::from_str(&text).unwrap_or_default();
        Err(Failure::told(&self.entry, status, &body, wait))
    }

    fn understood<T: DeserializeOwned>(&self, text: &str) -> Result<T, Failure> {
        serde_json::from_str(text).map_err(|_| Failure::unexpected(&self.entry.name))
    }
}

fn header_of(response: &Response, name: &str) -> Option<String> {
    let value = response.headers().get(name)?;
    value.to_str().ok().map(str::to_owned)
}
