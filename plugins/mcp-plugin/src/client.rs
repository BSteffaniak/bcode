//! A connection to one MCP server that runs as a child process.
//!
//! It speaks the stateless revision `2026-07-28` and falls back to the `initialize` handshake of
//! earlier revisions. Only tools are supported. Everything a server sends is untrusted: lines are
//! bounded, requests from the server are refused, and nothing it names is opened or fetched.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use crate::ServerConfig;

/// Newest revision spoken; it has no handshake.
const MODERN_PROTOCOL: &str = "2026-07-28";
/// Newest revision that opens with `initialize`.
const LEGACY_PROTOCOL: &str = "2025-11-25";
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32_022;
/// Longest message accepted from a server.
const MAX_LINE_BYTES: u64 = 4 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Most pages of one tool list.
const MAX_LIST_PAGES: usize = 16;
/// Variables a server gets without being named in its configuration.
const PASSED_ENVIRONMENT: [&str; 6] = ["PATH", "HOME", "USER", "LANG", "TMPDIR", "SYSTEMROOT"];

type Pending = Mutex<BTreeMap<u64, oneshot::Sender<Result<Value, CallError>>>>;

/// Why a request to a server did not produce a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The server could not be started or reached; the request had no effect.
    NotSent(String),
    /// The server went away before it answered: the effects are unknown.
    Disconnected,
    /// The server did not answer in time: the effects are unknown.
    TimedOut,
    /// The turn was cancelled: the effects are unknown.
    Cancelled,
    /// The server answered with an error.
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Untrusted message of the server.
        message: String,
    },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const UNKNOWN: &str = "its effects are unknown; inspect them before you try again";
        match self {
            Self::NotSent(reason) => write!(formatter, "the call was not sent: {reason}"),
            Self::Disconnected => {
                write!(formatter, "the server stopped during the call; {UNKNOWN}")
            }
            Self::TimedOut => write!(formatter, "the server did not answer in time; {UNKNOWN}"),
            Self::Cancelled => write!(formatter, "the call was cancelled; {UNKNOWN}"),
            Self::Rpc { code, message } => write!(formatter, "server error {code}: {message}"),
        }
    }
}

/// One running server process.
pub struct Connection {
    stdin: AsyncMutex<ChildStdin>,
    pending: Arc<Pending>,
    next_id: AtomicU64,
    modern: bool,
    /// Set when no more answers can arrive, which is often before the process has ended.
    closed: Arc<AtomicBool>,
    /// Killed when the connection is dropped.
    child: Mutex<Child>,
}

impl Connection {
    /// Start `config`'s process and agree on a protocol revision.
    pub async fn open(config: &ServerConfig) -> Result<Self, CallError> {
        let mut connection = Self::spawn(config)?;
        connection.modern = true;
        let probe = connection
            .request(
                "server/discover",
                json!({}),
                PROBE_TIMEOUT,
                std::future::pending(),
            )
            .await;
        match probe {
            Ok(result) if supports_modern(&result) => return Ok(connection),
            Ok(_)
            | Err(CallError::Rpc {
                code: UNSUPPORTED_PROTOCOL_VERSION,
                ..
            }) => {
                return Err(CallError::NotSent(format!(
                    "the server does not support MCP {MODERN_PROTOCOL}"
                )));
            }
            // A server that stops at an unknown request gets a new process.
            Err(CallError::Disconnected | CallError::NotSent(_)) => {
                connection = Self::spawn(config)?;
            }
            Err(_) => {}
        }
        connection.modern = false;
        connection
            .request(
                "initialize",
                json!({
                    "protocolVersion": LEGACY_PROTOCOL,
                    "capabilities": {},
                    "clientInfo": client_info(),
                }),
                PROBE_TIMEOUT,
                std::future::pending(),
            )
            .await?;
        connection
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        Ok(connection)
    }

    fn spawn(config: &ServerConfig) -> Result<Self, CallError> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .env_clear()
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Server logs may hold secrets, so they are not kept.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for name in PASSED_ENVIRONMENT
            .into_iter()
            .chain(config.env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| CallError::NotSent(format!("the server did not start: {error}")))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(CallError::NotSent("the server has no pipes".to_owned()));
        };
        let pending = Arc::new(Pending::default());
        let answers = Arc::clone(&pending);
        let closed = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&closed);
        tokio::spawn(async move {
            read_answers(tokio::io::BufReader::new(stdout), &answers).await;
            ended.store(true, Ordering::Release);
            // Whoever still waits learns that the server is gone.
            lock(&answers).clear();
        });
        Ok(Self {
            stdin: AsyncMutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            modern: false,
            closed,
            child: Mutex::new(child),
        })
    }

    /// Whether the process still runs and can answer.
    pub fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && matches!(lock(&self.child).try_wait(), Ok(None))
    }

    /// The server's tools as it sent them, over all pages.
    pub async fn list_tools(&self) -> Result<Vec<Value>, CallError> {
        let mut tools = Vec::new();
        let mut cursor: Option<Value> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor
                .take()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let mut result = self
                .request("tools/list", params, LIST_TIMEOUT, std::future::pending())
                .await?;
            if let Some(Value::Array(page)) = result.get_mut("tools").map(Value::take) {
                tools.extend(page);
            }
            match result.get_mut("nextCursor").map(Value::take) {
                Some(next @ Value::String(_)) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(tools)
    }

    /// Call `tool` once. A call is never repeated, since its effects are unknown.
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: &Value,
        timeout: Duration,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Value, CallError> {
        self.request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            timeout,
            cancelled,
        )
        .await
    }

    async fn request(
        &self,
        method: &str,
        mut params: Value,
        timeout: Duration,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Value, CallError> {
        if self.modern {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN_PROTOCOL,
                "io.modelcontextprotocol/clientInfo": client_info(),
                "io.modelcontextprotocol/clientCapabilities": {},
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id, sender);
        let sent = self
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        if let Err(error) = sent {
            lock(&self.pending).remove(&id);
            return Err(error);
        }
        let ended = tokio::select! {
            answer = receiver => return answer.unwrap_or(Err(CallError::Disconnected)),
            () = tokio::time::sleep(timeout) => CallError::TimedOut,
            () = cancelled => CallError::Cancelled,
        };
        lock(&self.pending).remove(&id);
        // The reader drops an answer that still arrives.
        let _ = self
            .send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": ended.to_string()},
            }))
            .await;
        Err(ended)
    }

    async fn send(&self, message: &Value) -> Result<(), CallError> {
        let mut line = message.to_string();
        line.push('\n');
        // A server that does not read cannot block a call for ever.
        let sent = tokio::time::timeout(PROBE_TIMEOUT, async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        })
        .await;
        if matches!(sent, Ok(Ok(()))) {
            return Ok(());
        }
        // A partly written line leaves the stream unusable.
        self.closed.store(true, Ordering::Release);
        Err(CallError::Disconnected)
    }
}

fn client_info() -> Value {
    json!({"name": "bcode", "version": env!("CARGO_PKG_VERSION")})
}

fn supports_modern(discovered: &Value) -> bool {
    discovered["supportedVersions"]
        .as_array()
        .is_some_and(|versions| versions.iter().any(|version| version == MODERN_PROTOCOL))
}

async fn read_answers(mut stdout: impl AsyncBufRead + Unpin, pending: &Pending) {
    loop {
        let mut line = Vec::new();
        match (&mut stdout)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(read) if read > 0 && line.ends_with(b"\n") => {}
            // The end, an error, or a message over the bound: the stream cannot be followed.
            _ => return,
        }
        let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        // Notifications and requests of the server have a method. None of them is supported.
        if message.get("method").is_some() {
            continue;
        }
        let Some(waiting) = message["id"]
            .as_u64()
            .and_then(|id| lock(pending).remove(&id))
        else {
            continue;
        };
        let answer = message.get("error").map_or(Ok(Value::Null), |error| {
            Err(CallError::Rpc {
                code: error["code"].as_i64().unwrap_or_default(),
                message: error["message"]
                    .as_str()
                    .unwrap_or("no message")
                    .chars()
                    .take(1_000)
                    .collect(),
            })
        });
        let _ = waiting.send(answer.map(|_| message["result"].take()));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
