//! The opt-in loopback webhook listener for `signal` bindings.
//!
//! The listener is off unless configured. When on, it accepts `POST /webhooks/<target>` on a
//! loopback address, where `<target>` is a signal name or a binding identity
//! (`<workflow>#<binding>`, with `#` written `%23`). Every request must carry the configured
//! token, as `Authorization: Bearer <token>` or `X-Bcode-Webhook-Token: <token>` (ignored when
//! there is an `Authorization` header); a request without it is refused before it reaches the
//! engine. An accepted request becomes a [`WebhookDelivery`] for [`Engine::emit_webhook`], so a
//! binding admits it as it would any event: once per delivery identity, with the cursor and the
//! run in one commit. The identity is taken from the first of the `X-GitHub-Delivery`,
//! `X-Delivery-Id`, `Idempotency-Key` and `X-Request-Id` headers, and otherwise from the
//! delivery's content.
//!
//! The listener never binds a non-loopback address. Exposing it (a tunnel or a reverse proxy)
//! is up to the user.
//!
//! The host decides where the listener runs: in the daemon, started by the workflow host with
//! [`WebhookListener::start`] and stopped with [`WebhookListener::stop`].

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bcode_workflow_models::WebhookDelivery;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::engine::Engine;
use crate::trigger::TriggerError;

/// The header that may carry the token instead of `Authorization`.
pub const TOKEN_HEADER: &str = "x-bcode-webhook-token";

/// Headers whose value names the delivery, in order of preference. A redelivery with the same
/// value returns the existing run.
const DELIVERY_ID_HEADERS: [&str; 4] = [
    "x-github-delivery",
    "x-delivery-id",
    "idempotency-key",
    "x-request-id",
];

/// Headers always forwarded to the delivery.
const FORWARDED_HEADERS: [&str; 3] = ["user-agent", "x-github-event", "x-github-hook-id"];

/// How the listener is configured, as the workflow host reads it from its plugin
/// configuration (`[plugins.config."<workflow plugin>".webhook]`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    /// Run the listener. Off by default.
    pub enabled: bool,
    /// The loopback socket address to listen on, such as `127.0.0.1:8787`.
    pub bind: String,
    /// The token requests must carry. White space around it is ignored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// An environment variable holding the token, used when `token` is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// Largest accepted request body, in bytes.
    pub max_body_bytes: usize,
    /// Extra request headers to forward to the delivery, besides `content-type`, `user-agent`
    /// and the GitHub event headers. Token headers are never forwarded.
    pub forward_headers: Vec<String>,
}

impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebhookConfig")
            .field("enabled", &self.enabled)
            .field("bind", &self.bind)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("token_env", &self.token_env)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("forward_headers", &self.forward_headers)
            .finish()
    }
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8787".into(),
            token: None,
            token_env: None,
            max_body_bytes: 1024 * 1024,
            forward_headers: Vec::new(),
        }
    }
}

/// Why the listener did not start.
#[derive(Debug, Error)]
pub enum WebhookError {
    /// `bind` is not a socket address.
    #[error("webhook bind address {0:?} is not an IP address and port")]
    InvalidBind(String),
    /// `bind` is not a loopback address.
    #[error("webhook listener refuses to bind {0}: only loopback addresses are allowed")]
    NotLoopback(SocketAddr),
    /// Neither `token` nor `token_env` gives a non-empty token.
    #[error("the webhook listener needs a token: set token or token_env")]
    MissingToken,
    /// The socket could not be bound.
    #[error("cannot listen on {addr}: {source}")]
    Bind {
        /// The address.
        addr: SocketAddr,
        /// Why.
        source: std::io::Error,
    },
}

/// A running webhook listener. Dropping it shuts it down.
#[derive(Debug)]
pub struct WebhookListener {
    addr: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

#[derive(Clone)]
struct Listener {
    engine: Engine,
    token: String,
    forwarded: Vec<String>,
}

impl WebhookListener {
    /// Start listening as `config` says, delivering to `engine`. Returns `None` when the
    /// listener is not enabled.
    ///
    /// # Errors
    ///
    /// * [`WebhookError::InvalidBind`] and [`WebhookError::NotLoopback`] for a bad `bind`.
    /// * [`WebhookError::MissingToken`] when no token is configured.
    /// * [`WebhookError::Bind`] when the socket cannot be bound.
    pub async fn start(
        engine: Engine,
        config: &WebhookConfig,
    ) -> Result<Option<Self>, WebhookError> {
        if !config.enabled {
            return Ok(None);
        }
        let addr: SocketAddr = config
            .bind
            .parse()
            .map_err(|_| WebhookError::InvalidBind(config.bind.clone()))?;
        if !addr.ip().is_loopback() {
            return Err(WebhookError::NotLoopback(addr));
        }
        let token = config
            .token
            .clone()
            .or_else(|| {
                config
                    .token_env
                    .as_ref()
                    .and_then(|name| std::env::var(name).ok())
            })
            // As the presented one: a space or line break around it is not part of the token.
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or(WebhookError::MissingToken)?;
        let socket = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|source| WebhookError::Bind { addr, source })?;
        let addr = socket
            .local_addr()
            .map_err(|source| WebhookError::Bind { addr, source })?;
        let state = Listener {
            engine,
            token,
            forwarded: config
                .forward_headers
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .filter(|name| name != "authorization" && name != TOKEN_HEADER)
                .chain(FORWARDED_HEADERS.iter().map(|name| (*name).to_owned()))
                .collect(),
        };
        let router = Router::new()
            .route("/webhooks/{target}", post(deliver))
            .layer(DefaultBodyLimit::max(config.max_body_bytes))
            .with_state(state);
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = axum::serve(socket, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await;
        });
        Ok(Some(Self {
            addr,
            shutdown,
            task,
        }))
    }

    /// The address the listener is bound to.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting requests and wait for the listener to finish.
    pub async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.task.await;
    }
}

/// Equal without an early exit on the first differing byte.
fn same_token(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn presented_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        return value.strip_prefix("Bearer ").map(str::trim);
    }
    headers
        .get(TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
}

fn problem(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        axum::Json(json!({ "error": code, "message": message.into() })),
    )
        .into_response()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

async fn deliver(
    State(listener): State<Listener>,
    Path(target): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !presented_token(&headers).is_some_and(|token| same_token(token, &listener.token)) {
        return problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the request does not carry the webhook token",
        );
    }
    let content_type = header_text(&headers, header::CONTENT_TYPE.as_str()).map(str::to_owned);
    let body = if content_type
        .as_deref()
        .is_some_and(|kind| kind.contains("json"))
    {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value,
            Err(error) => {
                return problem(StatusCode::BAD_REQUEST, "invalid_json", error.to_string());
            }
        }
    } else {
        Value::String(String::from_utf8_lossy(&body).into_owned())
    };
    let delivery = WebhookDelivery {
        delivery_id: DELIVERY_ID_HEADERS
            .iter()
            .find_map(|name| header_text(&headers, name))
            .map(str::to_owned),
        content_type,
        headers: listener
            .forwarded
            .iter()
            .filter_map(|name| {
                header_text(&headers, name).map(|value| (name.clone(), value.to_owned()))
            })
            .collect::<BTreeMap<_, _>>(),
        body,
        token_verified: true,
    };
    match listener.engine.emit_webhook(&target, delivery).await {
        Ok(emitted) => {
            let deliveries: Vec<Value> = emitted
                .into_iter()
                .map(|event| json!({ "binding": event.binding, "outcome": event.outcome }))
                .collect();
            (
                StatusCode::ACCEPTED,
                axum::Json(json!({ "deliveries": deliveries })),
            )
                .into_response()
        }
        Err(TriggerError::UnknownSignal(name)) => problem(
            StatusCode::NOT_FOUND,
            "unknown_target",
            format!("no signal binding is named {name}"),
        ),
        Err(error @ TriggerError::NotExternal(_)) => {
            problem(StatusCode::CONFLICT, "not_accepted", error.to_string())
        }
        Err(error @ TriggerError::Unready { .. }) => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_ready",
            error.to_string(),
        ),
        Err(error) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "delivery_failed",
            error.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests;
