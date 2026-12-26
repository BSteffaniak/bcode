//! One language server process and the JSON-RPC messages exchanged with it.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};

/// Largest message a server may send. A larger one ends the connection.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_HEADER_BYTES: u64 = 4096;
/// Largest part of a server's own text that is repeated to the model.
const MAX_SERVER_TEXT_CHARS: usize = 200;

/// How to start one kind of server.
#[derive(Debug, Clone)]
pub struct Launch {
    pub program: String,
    pub arguments: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub settings: Value,
    /// Whether the server says when it is ready (`experimental/serverStatus`). One that does not
    /// counts as ready once it answered `initialize`.
    pub reports_readiness: bool,
}

/// What is known about a server's progress.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub ready: bool,
    /// Why the server ended, once it did.
    pub ended: Option<String>,
    /// What the server last said that it is doing.
    pub activity: Option<String>,
    /// What the server says is wrong with the project, though it keeps answering.
    pub warning: Option<String>,
}

type Reply = Result<Value, String>;
type Pending = Arc<Mutex<BTreeMap<i64, oneshot::Sender<Reply>>>>;

/// A running language server.
pub struct Connection {
    outgoing: mpsc::UnboundedSender<Value>,
    pending: Pending,
    next_id: AtomicI64,
    status: watch::Sender<Status>,
    process: Mutex<Option<Child>>,
    pid: Option<u32>,
    pub started: Instant,
}

impl Connection {
    /// Start a server for `root` and begin its handshake. Needs a Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns why the program could not be started.
    pub fn start(launch: &Launch, root: &Path) -> Result<Arc<Self>, String> {
        let mut command = Command::new(&launch.program);
        command
            .args(&launch.arguments)
            .current_dir(root)
            .envs(launch.environment.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("{} is not installed", launch.program)
            } else {
                format!("{} could not be started: {error}", launch.program)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(format!("{} has no standard streams", launch.program));
        };
        let (outgoing, queue) = mpsc::unbounded_channel();
        let connection = Arc::new(Self {
            outgoing,
            pending: Pending::default(),
            next_id: AtomicI64::new(1),
            status: watch::Sender::new(Status::default()),
            pid: child.id(),
            process: Mutex::new(Some(child)),
            started: Instant::now(),
        });
        tokio::spawn(write_messages(stdin, queue));
        tokio::spawn(read_messages(
            stdout,
            Reader {
                outgoing: connection.outgoing.clone(),
                pending: Arc::clone(&connection.pending),
                status: connection.status.clone(),
                settings: launch.settings.clone(),
            },
        ));
        tokio::spawn(handshake(
            Arc::clone(&connection),
            root.to_owned(),
            launch.clone(),
        ));
        Ok(connection)
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// Wait until the server is ready or ended, at most until `deadline`.
    pub async fn wait_ready(&self, deadline: Instant) -> Status {
        let mut status = self.status.subscribe();
        let settled = status.wait_for(|status| status.ready || status.ended.is_some());
        let _ = tokio::time::timeout_at(deadline.into(), settled).await;
        self.status()
    }

    pub fn notify(&self, method: &str, params: &Value) {
        let _ = self
            .outgoing
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Send a request. The answer may be awaited or dropped; the server works on it either way.
    pub fn request(&self, method: &str, params: &Value) -> oneshot::Receiver<Reply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, sender);
        let _ = self
            .outgoing
            .send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        receiver
    }

    /// Memory the server process occupies, where the system tells.
    pub fn resident_bytes(&self) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid?)).ok()?;
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    }

    /// End the server at once and tell waiting callers why.
    pub fn stop(&self, reason: &str) {
        end(&self.status, &self.pending, reason);
        let process = self
            .process
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut process) = process {
            let _ = process.start_kill();
            tokio::spawn(async move { process.wait().await });
        }
    }
}

fn end(status: &watch::Sender<Status>, pending: &Pending, reason: &str) {
    status.send_if_modified(|status| {
        let first = status.ended.is_none();
        if first {
            status.ended = Some(reason.to_owned());
            status.ready = false;
        }
        first
    });
    // Dropping the senders wakes everybody who waits for an answer.
    pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

async fn handshake(connection: Arc<Connection>, root: std::path::PathBuf, launch: Launch) {
    let uri = crate::uri::from_path(&root);
    let answer = connection.request(
        "initialize",
        &json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": "workspace"}],
            "initializationOptions": launch.settings,
            "capabilities": {
                "window": {"workDoneProgress": true},
                "workspace": {"configuration": true},
                "textDocument": {
                    "definition": {"linkSupport": false},
                    "references": {},
                    "diagnostic": {"relatedDocumentSupport": false},
                },
                "experimental": {"serverStatusNotification": true},
            },
        }),
    );
    match answer.await {
        Ok(Ok(_)) => {
            connection.notify("initialized", &json!({}));
            if !launch.reports_readiness {
                connection.status.send_modify(|status| status.ready = true);
            }
        }
        Ok(Err(error)) => connection.stop(&format!("the server refused to start: {error}")),
        Err(_) => connection.stop("the server ended while starting"),
    }
}

async fn write_messages(mut stdin: ChildStdin, mut queue: mpsc::UnboundedReceiver<Value>) {
    while let Some(message) = queue.recv().await {
        let body = message.to_string();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        if stdin.write_all(header.as_bytes()).await.is_err()
            || stdin.write_all(body.as_bytes()).await.is_err()
            || stdin.flush().await.is_err()
        {
            return;
        }
    }
}

struct Reader {
    outgoing: mpsc::UnboundedSender<Value>,
    pending: Pending,
    status: watch::Sender<Status>,
    settings: Value,
}

async fn read_messages(stdout: ChildStdout, reader: Reader) {
    let mut stdout = BufReader::new(stdout);
    let reason = loop {
        match read_message(&mut stdout).await {
            Ok(Some(message)) => reader.receive(message),
            Ok(None) => break "the server ended".to_owned(),
            Err(error) => break format!("the server sent something unreadable: {error}"),
        }
    };
    end(&reader.status, &reader.pending, &reason);
}

async fn read_message(
    stdout: &mut (impl tokio::io::AsyncBufRead + Unpin),
) -> Result<Option<Value>, String> {
    let mut length = None;
    loop {
        let mut line = Vec::new();
        let read = (&mut *stdout)
            .take(MAX_HEADER_BYTES)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&line);
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length.ok_or("a message without a length")?;
    if length > MAX_MESSAGE_BYTES {
        return Err(format!("a message of {length} bytes"));
    }
    let mut body = vec![0; length];
    stdout
        .read_exact(&mut body)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| error.to_string())
}

impl Reader {
    fn receive(&self, message: Value) {
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id")) {
            (Some(method), Some(id)) => {
                // Only the settings are answered with content. A server gets no way to change
                // files or to open anything: those requests are not offered and answered empty.
                let result = if method == "workspace/configuration" {
                    let items = message["params"]["items"].as_array().map_or(0, Vec::len);
                    json!(vec![&self.settings; items])
                } else {
                    Value::Null
                };
                let _ = self
                    .outgoing
                    .send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            (Some("experimental/serverStatus"), None) => self.server_status(&message["params"]),
            (Some("$/progress"), None) => self.progress(&message["params"]["value"]),
            (Some(_), None) => {}
            (None, _) => self.answer(message),
        }
    }

    fn answer(&self, mut message: Value) {
        let Some(id) = message.get("id").and_then(Value::as_i64) else {
            return;
        };
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let Some(sender) = sender else { return };
        let (error, result) = (message["error"].take(), message["result"].take());
        let reply = if error.is_null() {
            Ok(result)
        } else {
            Err(clip(error["message"].as_str().unwrap_or("no reason given")))
        };
        let _ = sender.send(reply);
    }

    fn server_status(&self, params: &Value) {
        self.status.send_modify(|status| {
            status.ready = status.ended.is_none() && params["quiescent"] == true;
            let healthy = params["health"] == "ok";
            status.warning = params["message"].as_str().filter(|_| !healthy).map(clip);
        });
    }

    fn progress(&self, value: &Value) {
        if value["kind"] == "end" {
            self.status.send_modify(|status| status.activity = None);
            return;
        }
        let parts = [&value["title"], &value["message"]];
        let text: Vec<&str> = parts.iter().filter_map(|part| part.as_str()).collect();
        if !text.is_empty() {
            let text = clip(&text.join(" "));
            self.status
                .send_modify(|status| status.activity = Some(text));
        }
    }
}

/// The start of a server's text, on one line.
pub fn clip(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clipped: String = line.chars().take(MAX_SERVER_TEXT_CHARS).collect();
    if clipped.len() < line.len() {
        clipped.push('…');
    }
    clipped
}

/// How long ago the server was started, for people.
pub fn age(started: Instant) -> String {
    format!("{:.0} s", Duration::as_secs_f64(&started.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(bytes: &[u8]) -> Result<Option<Value>, String> {
        read_message(&mut BufReader::new(bytes)).await
    }

    #[tokio::test]
    async fn reads_framed_messages_and_refuses_broken_ones() {
        let message = read(b"Content-Type: x\r\ncontent-length: 7\r\n\r\n{\"a\":1}").await;
        assert_eq!(message, Ok(Some(json!({"a": 1}))));
        assert_eq!(read(b"").await, Ok(None));
        assert!(read(b"X: 1\r\n\r\n{}").await.is_err());
        assert!(
            read(b"Content-Length: 99999999999\r\n\r\n")
                .await
                .is_err_and(|error| error.contains("99999999999"))
        );
        assert!(read(b"Content-Length: 9\r\n\r\n{}").await.is_err());
    }
}
