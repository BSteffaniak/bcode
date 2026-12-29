//! Requests to the Sprites API, with its ways to say no.
use chrono::{DateTime, FixedOffset};
use reqwest::{Client, Method, StatusCode, header};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};

pub const NOT_FOUND: &str = "machine_not_found";
/// The token is not valid any more.
pub const REVOKED: &str = "sprites_signed_out";
pub const UNSUPPORTED: &str = "machine_unsupported";
const FAILED: &str = "sprites_failed";

/// Without it, an older API answers that knows other sprites.
const VERSION: (&str, &str) = ("Sprites-Api-Version", "2026-12-01");
/// How long reading may take. Clients wait 20 seconds for a list.
const READING: Duration = Duration::from_secs(18);
/// How long one change may take. A sprite may have to boot for it.
const CHANGING: Duration = Duration::from_mins(3);
/// How long a change that the service has no time for is repeated.
const REPEATING: Duration = Duration::from_mins(1);
/// Before repeating, when the service does not say how long to wait.
const PAUSE: Duration = Duration::from_secs(2);

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
    /// The service's own identifier of it.
    pub reason: String,
    /// Whether the service may have done it nevertheless.
    pub is_unsure: bool,
    /// How long to wait before the same request may succeed.
    pub again_after: Option<Duration>,
    /// When the service said so, by its own clock.
    pub at: Option<DateTime<FixedOffset>>,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: String::new(),
            is_unsure: false,
            again_after: None,
            at: None,
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(FAILED, message)
    }

    /// An answer that was not understood, to something that may have been done.
    pub fn unexpected() -> Self {
        Self {
            is_unsure: true,
            ..Self::failed("Fly.io gave an unexpected answer")
        }
    }

    fn lost(error: &reqwest::Error) -> Self {
        let what = if error.is_connect() {
            "Fly.io cannot be reached"
        } else if error.is_timeout() {
            "Fly.io did not answer in time"
        } else {
            "the connection to Fly.io was lost"
        };
        Self {
            // What was never sent was never done.
            is_unsure: !error.is_connect(),
            ..Self::failed(what)
        }
    }

    /// What the service says in an answer, or in a line of one that began well.
    fn told(status: Option<StatusCode>, body: &Value, retry_after: Option<Duration>) -> Self {
        let error = &body["error"];
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let reason = text(&error["code"])
            .or_else(|| text(&body["code"]))
            .unwrap_or_default();
        let words = text(&error["message"])
            .or_else(|| text(&body["message"]))
            .or_else(|| text(&body["detail"]))
            .or_else(|| text(error))
            .or_else(|| (!body["errors"].is_null()).then(|| body["errors"].to_string()))
            .or_else(|| status.map(|status| status.to_string()))
            .unwrap_or_else(|| "it failed".to_owned());
        let is_gone = reason == "not_found" || status == Some(StatusCode::NOT_FOUND);
        let message = match (&*reason, status) {
            _ if is_gone => "that machine no longer exists".to_owned(),
            (_, Some(StatusCode::UNAUTHORIZED)) => {
                "the sign-in has ended or was revoked; use `bcode machine login sprites`".to_owned()
            }
            ("free_plan_limit", _) => "the Free plan has no room for another sprite; delete one, \
                                       or change the plan at Fly.io"
                .to_owned(),
            ("org_limit_exceeded", _) => "as many sprites are awake as your plan allows; stop one \
                                          with `bcode machine stop`, or wait until one sleeps"
                .to_owned(),
            ("sprite_spend_limit_reached", _) => SPENT.to_owned(),
            ("already_exists", _) => "there is already a sprite with that name".to_owned(),
            _ => format!("Fly.io says: {words}"),
        };
        let is_busy = matches!(
            &*reason,
            "fork_source_busy" | "name_being_deleted" | "storage_busy" | "rate_limited"
        ) || matches!(
            status,
            Some(StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE)
        );
        // Waiting does not help there: somebody has to stop one.
        let is_busy = is_busy && reason != "org_limit_exceeded";
        Self {
            code: match status {
                _ if is_gone => NOT_FOUND,
                Some(StatusCode::UNAUTHORIZED) => REVOKED,
                _ => FAILED,
            },
            message,
            is_unsure: status.is_some_and(|status| status.is_server_error())
                || reason == "operation_timeout",
            again_after: is_busy.then(|| retry_after.unwrap_or(PAUSE)),
            reason,
            at: None,
        }
    }
}

/// What to do about a sprite whose limit of spending is reached.
pub const SPENT: &str = "it reached its spend limit of this month; raise or remove the limit at \
                         Fly.io, or use it again next month";

/// What to repeat while the service has no time.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Repeat {
    /// Everything, because doing it twice is the same as doing it once.
    Always,
    /// Only what was surely not done.
    Refused,
}

/// The API with one token.
pub struct Service {
    client: Client,
    address: String,
    token: String,
}

impl Service {
    /// # Errors
    /// Fails when no connection can be prepared.
    pub fn new(address: &str, token: String) -> Result<Self, Failure> {
        let client = Client::builder()
            // The token must not go anywhere else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| Failure::failed("could not prepare a connection"))?;
        Ok(Self {
            client,
            address: address.to_owned(),
            token,
        })
    }

    /// Tells this sign-in from others, without telling the token.
    pub fn sign_in(&self) -> String {
        let hash = Sha256::digest(&self.token);
        let first = hash.iter().take(8);
        let number = first.fold(0_u64, |all, byte| (all << 8) | u64::from(*byte));
        format!("{number:016x}")
    }

    pub async fn read<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, Failure> {
        let request = (Method::GET, path, query, None);
        let text = self.send(request, Repeat::Always).await?;
        serde_json::from_str(&text).map_err(|_| Failure::unexpected())
    }

    pub async fn make<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, Failure> {
        let request = (Method::POST, path, &[][..], Some(body));
        let text = self.send(request, Repeat::Refused).await?;
        serde_json::from_str(&text).map_err(|_| Failure::unexpected())
    }

    /// Change something that exists. What the service answers is not looked at: whoever changes
    /// something looks whether it is so.
    pub async fn change(&self, path: &str, body: &Value) -> Result<(), Failure> {
        let request = (Method::PUT, path, &[][..], Some(body));
        self.send(request, Repeat::Always).await.map(drop)
    }

    pub async fn remove(&self, path: &str) -> Result<(), Failure> {
        let request = (Method::DELETE, path, &[][..], None);
        self.send(request, Repeat::Always).await.map(drop)
    }

    /// Do something that answers with lines of JSON. Returns the last one, which has to be of one
    /// of the types `ends`.
    pub async fn follow(
        &self,
        path: &str,
        body: &Value,
        ends: &[&str],
        repeat: Repeat,
    ) -> Result<Value, Failure> {
        let request = (Method::POST, path, &[][..], Some(body));
        let text = self.send(request, repeat).await?;
        let last = text.lines().rfind(|line| !line.trim().is_empty());
        last.and_then(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| {
                let kind = line["type"].as_str();
                kind.is_some_and(|kind| ends.contains(&kind))
            })
            .ok_or_else(Failure::unexpected)
    }

    async fn send(&self, request: Request<'_>, repeat: Repeat) -> Result<String, Failure> {
        let began = Instant::now();
        let (limit, repeating) = if request.0 == Method::GET {
            (READING, READING)
        } else {
            (CHANGING, REPEATING)
        };
        loop {
            let left = limit.saturating_sub(began.elapsed()).max(PAUSE);
            let failure = match self.once(&request, left).await {
                Ok(text) => return Ok(text),
                Err(failure) => failure,
            };
            let wait = failure
                .again_after
                .filter(|_| repeat == Repeat::Always || !failure.is_unsure)
                .filter(|wait| began.elapsed() + *wait < repeating);
            let Some(wait) = wait else {
                return Err(failure);
            };
            tokio::time::sleep(wait).await;
        }
    }

    async fn once(
        &self,
        (method, path, query, body): &Request<'_>,
        limit: Duration,
    ) -> Result<String, Failure> {
        let mut request = self
            .client
            .request(method.clone(), format!("{}/v1{path}", self.address))
            .bearer_auth(&self.token)
            .header(VERSION.0, VERSION.1)
            .query(query)
            .timeout(limit);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Failure::lost(&error))?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let at = (response.headers().get(header::DATE))
            .and_then(|value| DateTime::parse_from_rfc2822(value.to_str().ok()?).ok());
        let text = response
            .text()
            .await
            .map_err(|error| Failure::lost(&error))?
            // Whatever the service repeats, the token is not shown.
            .replace(&self.token, "[token]");
        if !status.is_success() {
            let body = serde_json::from_str(&text).unwrap_or_default();
            return Err(Failure {
                at,
                ..Failure::told(Some(status), &body, retry_after)
            });
        }
        // An operation that began well may still fail, which only a line of the answer tells.
        let failed = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["type"] == "error");
        failed.map_or(Ok(text), |line| Err(Failure::told(None, &line, None)))
    }
}

/// How, where, with which query and with what.
type Request<'a> = (Method, &'a str, &'a [(&'a str, &'a str)], Option<&'a Value>);
