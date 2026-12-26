//! Brouter Proxy - Lightweight forwarding proxy with observability
//!
//! Accepts `/v1/*` requests from clients (pi, opencode, etc.) and forwards to any
//! LLM backend (brouter, `OpenAI`, etc.) while adding trace IDs and structured logging.
//!
//! It has no authentication: whoever reaches its port uses the accounts of the backend. So it
//! listens on the loopback address unless configured otherwise. Only `GET`, `POST`, `PUT`,
//! `PATCH` and `DELETE` are forwarded; other methods get status 405.
//!
//! The backend gets a `Host` header with its own name. If it fails, the client gets status 502 or
//! 504 with an OpenAI-style error body; a streamed response that already began is broken off.
//!
//! Configuration via environment variables:
//! - `PROXY_HOST` - IP address to listen on (default: `127.0.0.1`; `serve` only, `--host`
//!   overrides). One that does not parse is an error.
//! - `PROXY_PORT` - Port to listen on (default: 8581; `serve` only, `--port` overrides)
//! - `PROXY_BACKEND` - Backend URL to forward to (default: `http://127.0.0.1:8582`;
//!   `serve` only, `--backend` overrides)
//! - `PROXY_MAX_REQUEST_BODY_BYTES` - Request body limit (default: 67108864; `0` disables)
//! - `PROXY_BACKEND_TIMEOUT_MS` - Longest silence of the backend (default: 600000; `0` disables)
//!
//! A number that does not parse or is out of range is silently replaced by the default.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use axum::{
    Router, body::Body, extract::State, http::Request as HttpRequest, response::Response,
    routing::any,
};
use clap::{Parser, Subcommand};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use http_body_util::LengthLimitError;
use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};
use uuid::Uuid;

/// Default address if not specified via `PROXY_HOST`: only this machine reaches it.
const DEFAULT_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Default port if not specified via `PROXY_PORT`
const DEFAULT_PORT: u16 = 8581;

/// Default backend if not specified via `PROXY_BACKEND`
const DEFAULT_BACKEND: &str = "http://127.0.0.1:8582";

/// Default brouter backend port used by `up`.
const DEFAULT_BACKEND_PORT: u16 = 8582;

/// Default request body limit for the proxy. Set `PROXY_MAX_REQUEST_BODY_BYTES=0` for unlimited.
const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 67_108_864;

/// Default limit for the time in which the backend sends nothing.
/// Set `PROXY_BACKEND_TIMEOUT_MS=0` for unlimited.
const DEFAULT_BACKEND_TIMEOUT_MS: u64 = 600_000;

/// Limit for connecting to the backend.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

#[derive(Debug, Parser)]
#[command(name = "brouter-proxy", version)]
#[command(about = "Local forwarding proxy for brouter-compatible LLM APIs")]
struct Cli {
    #[command(subcommand)]
    command: Option<ProxyCommand>,
}

#[derive(Debug, Subcommand)]
enum ProxyCommand {
    /// Starts only the forwarding proxy.
    Serve {
        /// IP address for the proxy to listen on, instead of `PROXY_HOST` or 127.0.0.1.
        ///
        /// The proxy has no authentication: whoever reaches it uses your accounts.
        #[arg(long)]
        host: Option<IpAddr>,
        /// Port for the proxy to listen on.
        #[arg(long, short = 'p')]
        port: Option<u16>,
        /// Backend URL to forward requests to.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Builds and starts brouter as a child process, plus the proxy, with multiplexed output.
    ///
    /// brouter writes its logs to a file instead, unless `BROUTER_LOG_FILE=off` is set.
    ///
    /// Needs Cargo and must be run inside the Bcode repository. Without `--no-build`, it makes a
    /// debug build of `brouter` and starts that.
    Up {
        /// Path to the brouter TOML config passed to the backend.
        ///
        /// Without it, brouter looks for one itself. A file that does not exist is an error.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Port for the brouter backend to listen on.
        #[arg(long, default_value_t = DEFAULT_BACKEND_PORT)]
        backend_port: u16,
        /// IP address for the proxy to listen on.
        ///
        /// The proxy has no authentication: whoever reaches it uses your accounts.
        #[arg(long, default_value_t = DEFAULT_HOST)]
        proxy_host: IpAddr,
        /// Port for the proxy to listen on.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        proxy_port: u16,
        /// Skip the initial build step and start the backend with `cargo run` instead.
        #[arg(long)]
        no_build: bool,
    },
}

#[derive(Debug, Clone)]
struct ProxyOptions {
    host: IpAddr,
    port: u16,
    backend_url: String,
    max_request_body_bytes: Option<usize>,
    backend_timeout: Option<Duration>,
}

impl ProxyOptions {
    /// The options of `serve`: arguments before environment variables before defaults.
    fn for_serve(
        host: Option<IpAddr>,
        port: Option<u16>,
        backend_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let host = match host {
            Some(host) => host,
            None => proxy_host()?,
        };
        let port = port.unwrap_or_else(|| {
            std::env::var("PROXY_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(DEFAULT_PORT)
        });
        let backend_url = backend_url
            .or_else(|| std::env::var("PROXY_BACKEND").ok())
            .unwrap_or_else(|| DEFAULT_BACKEND.to_string());
        Ok(Self {
            host,
            port,
            backend_url,
            max_request_body_bytes: proxy_max_request_body_bytes(),
            backend_timeout: proxy_backend_timeout(),
        })
    }
}

/// The address of `PROXY_HOST`. A wrong one is an error, not the default: the proxy would not be
/// where the user expects it.
fn proxy_host() -> anyhow::Result<IpAddr> {
    match std::env::var("PROXY_HOST") {
        Ok(host) => host
            .parse()
            .map_err(|_| anyhow::anyhow!("PROXY_HOST must be an IP address, not {host:?}")),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_HOST),
        Err(error) => Err(anyhow::anyhow!("PROXY_HOST: {error}")),
    }
}

fn proxy_max_request_body_bytes() -> Option<usize> {
    std::env::var("PROXY_MAX_REQUEST_BODY_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map_or(Some(DEFAULT_MAX_REQUEST_BODY_BYTES), |limit| {
            (limit != 0).then_some(limit)
        })
}

fn proxy_backend_timeout() -> Option<Duration> {
    let timeout_ms = std::env::var("PROXY_BACKEND_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_BACKEND_TIMEOUT_MS);
    (timeout_ms != 0).then(|| Duration::from_millis(timeout_ms))
}

#[derive(Clone)]
struct ProxyState {
    backend_url: String,
    max_request_body_bytes: Option<usize>,
    client: reqwest::Client,
}

impl ProxyState {
    fn new(options: ProxyOptions) -> Self {
        info!(
            backend_url = %options.backend_url,
            max_request_body_bytes = ?options.max_request_body_bytes,
            backend_timeout = ?options.backend_timeout,
            "proxy configuration"
        );

        let mut client = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
        if let Some(timeout) = options.backend_timeout {
            client = client.read_timeout(timeout);
        }
        Self {
            backend_url: options.backend_url,
            max_request_body_bytes: options.max_request_body_bytes,
            client: client.build().expect("failed to create HTTP client"),
        }
    }
}

async fn proxy_handler(State(state): State<ProxyState>, request: HttpRequest<Body>) -> Response {
    let request_id = Uuid::new_v4().to_string();
    let (parts, body) = request.into_parts();
    let path = parts.uri.path();
    let base_url = state.backend_url.trim_end_matches('/');
    let backend_url = parts.uri.query().map_or_else(
        || format!("{base_url}{path}"),
        |query| format!("{base_url}{path}?{query}"),
    );
    log_request(&request_id, &parts, path, &backend_url);

    if !matches!(
        parts.method.as_str(),
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH"
    ) {
        warn!(request_id = %request_id, method = %parts.method, "unsupported HTTP method");
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "Method not supported");
    }

    let body_limit = state.max_request_body_bytes.unwrap_or(usize::MAX);
    let body = match axum::body::to_bytes(body, body_limit).await {
        Ok(body) => body,
        Err(error) => {
            warn!(request_id = %request_id, %error, "failed to read request body");
            return if error
                .source()
                .is_some_and(<dyn Error>::is::<LengthLimitError>)
            {
                error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!(
                        "Request body exceeded brouter-proxy max request body limit of \
                         {body_limit} bytes"
                    ),
                )
            } else {
                error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("Failed to read request body: {error}"),
                )
            };
        }
    };

    let mut headers = end_to_end_headers(&parts.headers);
    // The client names itself, the length and the backend's host anew.
    for name in [header::HOST, header::CONTENT_LENGTH, header::EXPECT] {
        headers.remove(name);
    }
    if let Ok(request_id) = HeaderValue::from_str(&request_id) {
        headers.insert(REQUEST_ID_HEADER, request_id);
    }

    let response = state
        .client
        .request(parts.method, &backend_url)
        .headers(headers)
        .body(body)
        .send()
        .await;
    match response {
        Ok(response) => forward_response(&request_id, response).await,
        Err(error) => backend_error_response(&request_id, error),
    }
}

fn log_request(request_id: &str, request: &http::request::Parts, path: &str, backend_url: &str) {
    let header = |name: HeaderName| {
        request
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    info!(
        request_id = %request_id,
        method = %request.method,
        path = %path,
        content_type = %header(header::CONTENT_TYPE).unwrap_or("unknown"),
        content_length = ?header(header::CONTENT_LENGTH),
        client_request_id = ?header(REQUEST_ID_HEADER),
        backend_url = %backend_url,
        session_headers = ?diagnostic_headers(
            &request.headers,
            &[
                "x-brouter-session",
                "session_id",
                "x-session-affinity",
                "x-session-id",
                "x-request-session-id",
                "x-client-request-id",
            ],
        ),
        "forwarding request to backend"
    );
}

async fn forward_response(request_id: &str, response: reqwest::Response) -> Response {
    let status = response.status();
    let mut headers = end_to_end_headers(response.headers());
    let is_streaming = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("stream"));
    info!(
        request_id = %request_id,
        status = %status,
        streaming = %is_streaming,
        context_headers = ?diagnostic_headers(
            &headers,
            &[
                "x-brouter-session",
                "x-brouter-session-source",
                "x-brouter-context-window",
                "x-brouter-context-tokens",
                "x-brouter-context-percent",
                "x-brouter-context-source",
            ],
        ),
        "forwarding response from backend"
    );

    let body = if is_streaming {
        // If the backend breaks off, so does this body: the client sees an incomplete response.
        Body::from_stream(response.bytes_stream())
    } else {
        match response.bytes().await {
            Ok(body) => {
                headers.remove(header::CONTENT_LENGTH);
                Body::from(body)
            }
            Err(error) => return backend_error_response(request_id, error),
        }
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Copies headers without those that are only for one connection.
fn end_to_end_headers(headers: &HeaderMap) -> HeaderMap {
    let mut result = headers.clone();
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "trailers",
        "transfer-encoding",
        "upgrade",
    ] {
        result.remove(name);
    }
    // `Connection` lists further ones.
    for name in headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        result.remove(name.trim());
    }
    result
}

fn backend_error_response(request_id: &str, error: reqwest::Error) -> Response {
    // The address of the backend is not for the client.
    let error = error.without_url();
    warn!(request_id = %request_id, error = ?error, "backend request failed");
    let (status, problem) = if error.is_timeout() {
        (StatusCode::GATEWAY_TIMEOUT, "did not answer in time")
    } else if error.is_connect() {
        (StatusCode::BAD_GATEWAY, "cannot be reached")
    } else {
        (StatusCode::BAD_GATEWAY, "did not send a complete response")
    };
    error_response(status, &format!("The backend {problem}: {error}"))
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({
        "error": {"message": message, "type": "proxy_error", "code": status.as_u16()},
    });
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn diagnostic_headers(headers: &HeaderMap, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(|value| format!("{name}={value}"))
        })
        .collect()
}

fn proxy_app(state: ProxyState) -> Router {
    Router::new()
        .route("/v1/{*path}", any(proxy_handler))
        .with_state(state)
}

async fn run_proxy(
    options: ProxyOptions,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let addr = SocketAddr::new(options.host, options.port);
    let state = ProxyState::new(options);

    info!(
        addr = %addr,
        backend = %state.backend_url,
        "starting brouter-proxy"
    );

    let app = proxy_app(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    info!(addr = %addr, "brouter-proxy listening");
    if !addr.ip().is_loopback() {
        warn!(addr = %addr, "other machines may reach the proxy; whoever does uses your accounts");
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

async fn run_up(
    config: Option<PathBuf>,
    backend_port: u16,
    proxy_addr: SocketAddr,
    no_build: bool,
) -> anyhow::Result<()> {
    // The backend would refuse it too, but only after the build.
    brouter_config::named_config_path(config.as_deref())?;
    let binary = if no_build {
        None
    } else {
        Some(build_backend().await?)
    };

    let mut backend = spawn_backend(config, backend_port, binary)?;
    if let Some(stdout) = backend.stdout.take() {
        spawn_output_task(stdout, "backend stdout");
    }
    if let Some(stderr) = backend.stderr.take() {
        spawn_output_task(stderr, "backend stderr");
    }

    let backend_task = tokio::spawn(async move { backend.wait().await });
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let proxy_options = ProxyOptions {
        host: proxy_addr.ip(),
        port: proxy_addr.port(),
        backend_url: format!("http://127.0.0.1:{backend_port}"),
        max_request_body_bytes: proxy_max_request_body_bytes(),
        backend_timeout: proxy_backend_timeout(),
    };

    info!(
        backend_port = backend_port,
        proxy_addr = %proxy_addr,
        "brouter backend and proxy are starting"
    );

    tokio::select! {
        status = backend_task => {
            let _ = shutdown_tx.send(());
            let status = status??;
            if status.success() {
                info!(%status, "brouter backend exited");
                Ok(())
            } else {
                anyhow::bail!("brouter backend exited with {status}");
            }
        }
        result = run_proxy(proxy_options, async move {
            let _ = shutdown_rx.await;
        }) => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            info!("received shutdown signal; stopping brouter backend and proxy");
            let _ = shutdown_tx.send(());
            Ok(())
        }
    }
}

/// Builds the backend and returns the path of its binary, as another `brouter`, such as an
/// installed one, may be older.
async fn build_backend() -> anyhow::Result<PathBuf> {
    info!("building brouter backend");
    let output = Command::new("cargo")
        .args(["build", "--package", "brouter_cli", "--bin", "brouter"])
        .args(["--message-format", "json-render-diagnostics"])
        .stderr(Stdio::inherit())
        .output()
        .await?;
    if !output.status.success() {
        anyhow::bail!("backend build failed with {}", output.status);
    }
    built_binary(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| anyhow::anyhow!("cargo did not name the brouter binary that it built"))
}

/// Finds the path of the `brouter` binary in the JSON messages of a Cargo build.
fn built_binary(messages: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["target"]["name"] == "brouter")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

/// Starts the binary of the backend, or `cargo run` if there is none.
fn spawn_backend(
    config: Option<PathBuf>,
    backend_port: u16,
    binary: Option<PathBuf>,
) -> anyhow::Result<Child> {
    let mut command = binary.map_or_else(
        || {
            let mut command = Command::new("cargo");
            command.args(["run", "--package", "brouter_cli", "--bin", "brouter", "--"]);
            command
        },
        Command::new,
    );

    command.args(["serve", "--port", &backend_port.to_string()]);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(Into::into)
}

fn spawn_output_task<R>(reader: R, label: &'static str)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => info!(target: "brouter_proxy::child", %label, "{line}"),
                Ok(None) => break,
                Err(error) => {
                    warn!(%label, %error, "failed to read child process output");
                    break;
                }
            }
        }
    });
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(fmt::layer().with_target(true).with_thread_ids(true))
        .with(filter)
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    match cli.command.unwrap_or(ProxyCommand::Serve {
        host: None,
        port: None,
        backend: None,
    }) {
        ProxyCommand::Serve {
            host,
            port,
            backend,
        } => {
            let options = ProxyOptions::for_serve(host, port, backend)?;
            run_proxy(options, async {
                if let Err(error) = tokio::signal::ctrl_c().await {
                    warn!(%error, "failed to wait for shutdown signal");
                }
            })
            .await
        }
        ProxyCommand::Up {
            config,
            backend_port,
            proxy_host,
            proxy_port,
            no_build,
        } => {
            let proxy_addr = SocketAddr::new(proxy_host, proxy_port);
            run_up(config, backend_port, proxy_addr, no_build).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use futures_util::stream;
    use serde_json::Value;

    #[test]
    fn the_binary_that_cargo_built_is_found() {
        let messages = [
            r#"{"reason":"compiler-artifact","target":{"name":"build-script-build"},"executable":"/t/build"}"#,
            r#"{"reason":"compiler-artifact","target":{"name":"brouter_cli"},"executable":null}"#,
            "a line of a build script",
            r#"{"reason":"compiler-artifact","target":{"name":"brouter"},"executable":"/t/debug/brouter"}"#,
            r#"{"reason":"build-finished","success":true}"#,
        ];

        assert_eq!(
            built_binary(&messages.join("\n")),
            Some(PathBuf::from("/t/debug/brouter"))
        );
        assert_eq!(built_binary(messages[1]), None);
    }

    async fn serve(app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        address
    }

    async fn proxy_to(backend_url: String) -> String {
        let state = ProxyState::new(ProxyOptions {
            host: DEFAULT_HOST,
            port: 0,
            backend_url,
            max_request_body_bytes: Some(1_000),
            backend_timeout: Some(Duration::from_millis(200)),
        });
        format!("http://{}/v1", serve(proxy_app(state)).await)
    }

    async fn proxy(backend: Router) -> (String, SocketAddr) {
        let address = serve(backend).await;
        (proxy_to(format!("http://{address}")).await, address)
    }

    async fn error_message(response: reqwest::Response) -> String {
        let body = serde_json::from_slice::<Value>(&response.bytes().await.unwrap()).unwrap();
        body["error"]["message"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn backend_gets_its_own_host_and_one_request_id() {
        async fn echo(request: HttpRequest<Body>) -> String {
            let values = |name: &str| {
                request
                    .headers()
                    .get_all(name)
                    .iter()
                    .map(|value| value.to_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            };
            serde_json::json!({
                "host": values("host"),
                "id": values("x-request-id"),
                "auth": values("authorization"),
                "hop": values("x-hop"),
                "uri": request.uri().to_string(),
            })
            .to_string()
        }
        let (url, backend) = proxy(Router::new().fallback(echo)).await;
        let response = reqwest::Client::new()
            .post(format!("{url}/chat?a=b"))
            .header("x-request-id", "mine")
            .header("authorization", "Bearer key")
            .header("connection", "x-hop")
            .header("x-hop", "1")
            .body("{}")
            .send()
            .await
            .unwrap();
        let body = serde_json::from_slice::<Value>(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["host"], serde_json::json!([backend.to_string()]));
        assert_eq!(body["id"].as_array().unwrap().len(), 1);
        assert_ne!(body["id"][0], "mine");
        assert_eq!(body["auth"], serde_json::json!(["Bearer key"]));
        assert_eq!(body["hop"], serde_json::json!([]));
        assert_eq!(body["uri"], "/v1/chat?a=b");
    }

    #[tokio::test]
    async fn a_backend_that_breaks_off_is_an_error() {
        async fn broken(request: HttpRequest<Body>) -> Response {
            let kind = if request.uri().path().ends_with("stream") {
                "text/event-stream"
            } else {
                "application/json"
            };
            let body = stream::unfold(0, |step| async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                match step {
                    0 => Some((Ok("data: 1\n\n"), 1)),
                    1 => Some((Err(std::io::Error::other("broken")), 2)),
                    _ => None,
                }
            });
            ([(header::CONTENT_TYPE, kind)], Body::from_stream(body)).into_response()
        }
        let (url, backend) = proxy(Router::new().fallback(broken)).await;
        let response = reqwest::get(format!("{url}/body")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let message = error_message(response).await;
        assert!(message.contains("complete response"), "{message}");
        assert!(!message.contains(&backend.to_string()), "{message}");

        let mut response = reqwest::get(format!("{url}/stream")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.chunk().await.unwrap().unwrap(), "data: 1\n\n");
        assert!(response.chunk().await.is_err());
    }

    #[tokio::test]
    async fn an_absent_or_silent_backend_is_a_gateway_error() {
        async fn silent(request: HttpRequest<Body>) -> Response {
            if request.uri().path().ends_with("head") {
                std::future::pending::<()>().await;
            }
            Body::from_stream(stream::pending::<Result<&str, std::io::Error>>()).into_response()
        }
        let (url, _) = proxy(Router::new().fallback(silent)).await;
        for path in ["head", "body"] {
            let response = reqwest::get(format!("{url}/{path}")).await.unwrap();
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT, "{path}");
            assert!(error_message(response).await.contains("in time"));
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = proxy_to(format!("http://{address}")).await;
        let response = reqwest::get(format!("{url}/x")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(error_message(response).await.contains("cannot be reached"));
    }

    #[tokio::test]
    async fn only_a_body_over_the_limit_is_too_large() {
        let state = ProxyState::new(ProxyOptions {
            host: DEFAULT_HOST,
            port: 0,
            backend_url: "http://127.0.0.1:9".to_string(),
            max_request_body_bytes: Some(10),
            backend_timeout: None,
        });
        let request = |body| {
            HttpRequest::builder()
                .method("POST")
                .uri("/v1/x")
                .body(body)
                .unwrap()
        };
        let response =
            proxy_handler(State(state.clone()), request(Body::from("x".repeat(11)))).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let broken = stream::iter([Ok("x"), Err(std::io::Error::other("broken"))]);
        let response = proxy_handler(State(state), request(Body::from_stream(broken))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
