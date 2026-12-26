//! Bounded client for the local language server that `agy acp` runs alongside its ACP stdio
//! loop.
//!
//! Antigravity's native subagents ("cascades" started by `invoke_subagent`) ask for tool
//! approval inside agy; those requests are never sent over ACP. The same process serves a local
//! Connect-JSON API on a random loopback port that exposes each subagent's steps, including a
//! step waiting for approval, and accepts the answer. This module discovers that port for one
//! spawned process and parses the few responses the subagent bridge needs.
//!
//! The API is native-internal and unversioned: every parse is defensive, and a missing port
//! (`None`), transport failure or unrecognized response ([`LsError`]) is reported so the caller
//! can fall back to telling the user what Bcode cannot see.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

/// Connect service path prefix of the agy language server.
const SERVICE_PATH: &str = "/exa.language_server_pb.LanguageServerService/";
/// Log line agy writes once its plain-HTTP listener is bound.
const PORT_MARKER: &str = "listening on random port at ";
const PORT_SUFFIX: &str = " for HTTP";
/// Bytes of one log file scanned for the port line (it is written at startup).
const MAX_LOG_SCAN_BYTES: u64 = 256 * 1024;
/// Log directory entries inspected while looking for the process's log.
const MAX_LOG_ENTRIES: usize = 4096;
/// Largest accepted HTTP response (headers and body).
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound on nesting followed from a subagent to the session's own conversation.
const MAX_NESTING: usize = 8;
/// Subagents tracked per session.
pub const MAX_SUBAGENTS: usize = 16;
/// Trailing steps fetched per subagent; a waiting step is always among the latest.
pub const STEP_WINDOW: u64 = 8;

/// Why the language server could not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LsError {
    /// Connecting, writing or reading failed or timed out.
    Transport,
    /// A non-success HTTP status.
    Status(u16),
    /// The response exceeded bounds or was not the expected JSON shape.
    Protocol,
}

/// Find the plain-HTTP port agy reported for process `pid` under `gemini_dir`.
///
/// agy writes `<gemini_dir>/antigravity-cli/log/acp-server-<timestamp>-<pid>.log`.
#[must_use]
pub fn discover_port(gemini_dir: &Path, pid: u32) -> Option<u16> {
    let dir = gemini_dir.join("antigravity-cli").join("log");
    let suffix = format!("-{pid}.log");
    let entry = std::fs::read_dir(dir)
        .ok()?
        .take(MAX_LOG_ENTRIES)
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("acp-server-") && name.ends_with(&suffix))
        })?;
    let mut text = String::new();
    std::fs::File::open(entry.path())
        .ok()?
        .take(MAX_LOG_SCAN_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    parse_port_line(&text)
}

fn parse_port_line(text: &str) -> Option<u16> {
    text.lines().find_map(|line| {
        let rest = &line[line.find(PORT_MARKER)? + PORT_MARKER.len()..];
        let digits = rest.strip_suffix(PORT_SUFFIX).or_else(|| {
            rest.find(PORT_SUFFIX)
                .filter(|end| rest[end + PORT_SUFFIX.len()..].trim().is_empty())
                .map(|end| &rest[..end])
        })?;
        digits.trim().parse::<u16>().ok().filter(|port| *port != 0)
    })
}

/// Loopback Connect-JSON client for one agy process.
#[derive(Debug, Clone, Copy)]
pub struct Client {
    port: u16,
    timeout: Duration,
}

impl Client {
    /// Client for `port` on 127.0.0.1; `timeout` bounds connecting and each read and write.
    #[must_use]
    pub const fn new(port: u16, timeout: Duration) -> Self {
        Self { port, timeout }
    }

    /// Call one unary `method` with a JSON `body`.
    ///
    /// # Errors
    /// * `Transport` on connect/IO failure or timeout, `Status` on a non-2xx reply, and
    ///   `Protocol` on an oversized, malformed or non-JSON response.
    pub fn call(&self, method: &str, body: &Value) -> Result<Value, LsError> {
        let payload = serde_json::to_vec(body).map_err(|_| LsError::Protocol)?;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream =
            TcpStream::connect_timeout(&address, self.timeout).map_err(|_| LsError::Transport)?;
        stream
            .set_read_timeout(Some(self.timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
            .map_err(|_| LsError::Transport)?;
        let head = format!(
            "POST {SERVICE_PATH}{method} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            self.port,
            payload.len()
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&payload))
            .map_err(|_| LsError::Transport)?;
        let mut raw = Vec::new();
        stream
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .map_err(|_| LsError::Transport)?;
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(LsError::Protocol);
        }
        let body = parse_http_response(&raw)?;
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(json!({}));
        }
        serde_json::from_slice(&body).map_err(|_| LsError::Protocol)
    }
}

/// Return the decoded body of an HTTP/1.x response, failing on a non-2xx status.
fn parse_http_response(raw: &[u8]) -> Result<Vec<u8>, LsError> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(LsError::Protocol)?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| LsError::Protocol)?;
    let body = &raw[split + 4..];
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(LsError::Protocol)?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
        })
    });
    if !(200..300).contains(&status) {
        return Err(LsError::Status(status));
    }
    if chunked {
        decode_chunked(body)
    } else {
        Ok(body.to_vec())
    }
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, LsError> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or(LsError::Protocol)?;
        let size_text = std::str::from_utf8(&body[..line_end]).map_err(|_| LsError::Protocol)?;
        let size_text = size_text.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| LsError::Protocol)?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size || out.len() + size > MAX_RESPONSE_BYTES {
            return Err(LsError::Protocol);
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).ok_or(LsError::Protocol)?;
    }
}

/// One native subagent descended from the session's own conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    /// Native cascade (conversation) id of the subagent.
    pub cascade_id: String,
    /// Role the parent gave the subagent, when reported.
    pub role: Option<String>,
    /// Whether agy reports the subagent's run as active.
    pub running: bool,
    /// Steps recorded so far.
    pub step_count: u64,
}

/// Subagents whose parent chain reaches `root` (the session's own conversation id), bounded to
/// [`MAX_SUBAGENTS`] and ordered by cascade id.
///
/// # Errors
/// * `Protocol` when the response lacks `trajectorySummaries`.
pub fn parse_subagents(all: &Value, root: &str) -> Result<Vec<Subagent>, LsError> {
    let summaries = all
        .get("trajectorySummaries")
        .and_then(Value::as_object)
        .ok_or(LsError::Protocol)?;
    let parents: BTreeMap<&str, &str> = summaries
        .iter()
        .filter_map(|(id, summary)| {
            let parent = summary
                .get("trajectoryMetadata")?
                .get("parentConversationId")?
                .as_str()?;
            Some((id.as_str(), parent))
        })
        .collect();
    let descends = |id: &str| {
        let mut current = id;
        for _ in 0..MAX_NESTING {
            match parents.get(current) {
                Some(parent) if *parent == root => return true,
                Some(parent) => current = parent,
                None => return false,
            }
        }
        false
    };
    Ok(summaries
        .iter()
        .filter(|(id, _)| id.as_str() != root && descends(id))
        .take(MAX_SUBAGENTS)
        .map(|(id, summary)| Subagent {
            cascade_id: id.clone(),
            role: summary
                .get("trajectoryMetadata")
                .and_then(|meta| meta.get("subagentSpec"))
                .and_then(|spec| spec.get("role"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|role| !role.is_empty())
                .map(str::to_owned),
            running: summary.get("status").and_then(Value::as_str)
                == Some("CASCADE_RUN_STATUS_RUNNING"),
            step_count: summary
                .get("stepCount")
                .and_then(|count| {
                    count
                        .as_u64()
                        .or_else(|| count.as_str().and_then(|text| text.parse().ok()))
                })
                .unwrap_or(0),
        })
        .collect())
}

/// A subagent step agy holds until its permission request is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingApproval {
    /// Trajectory the step belongs to (needed to answer it).
    pub trajectory_id: String,
    /// Index of the step in its trajectory.
    pub step_index: u64,
    /// Native tool the step runs (`run_command`, `write_file`, …), when reported.
    pub tool_name: Option<String>,
    /// Native tool arguments as JSON text, when reported.
    pub arguments_json: Option<String>,
    /// Permission resource action (`command`, …).
    pub action: Option<String>,
    /// Permission resource target (the command line, path, …).
    pub target: Option<String>,
    /// Native one-line description of the action.
    pub description: Option<String>,
}

/// The latest step's state for one subagent, as far as the fetched window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StepWindow {
    /// The step waiting for approval, when one is.
    pub waiting: Option<WaitingApproval>,
    /// Native tool of the newest running step, when one runs.
    pub running_tool: Option<String>,
}

/// Parse a `GetCascadeTrajectorySteps` page.
///
/// # Errors
/// * `Protocol` when the response lacks `steps`.
pub fn parse_steps(page: &Value) -> Result<StepWindow, LsError> {
    let steps = page
        .get("steps")
        .and_then(Value::as_array)
        .ok_or(LsError::Protocol)?;
    let mut window = StepWindow::default();
    for step in steps.iter().rev() {
        let status = step.get("status").and_then(Value::as_str);
        let tool = step
            .get("metadata")
            .and_then(|meta| meta.get("toolCall"))
            .and_then(|call| call.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if status == Some("CORTEX_STEP_STATUS_WAITING")
            && window.waiting.is_none()
            && let Some(waiting) = waiting_approval(step, tool.clone())
        {
            window.waiting = Some(waiting);
        }
        if status == Some("CORTEX_STEP_STATUS_RUNNING") && window.running_tool.is_none() {
            window.running_tool = tool;
        }
    }
    Ok(window)
}

fn waiting_approval(step: &Value, tool_name: Option<String>) -> Option<WaitingApproval> {
    let permission = step.get("requestedInteraction")?.get("permission")?;
    let source = step.get("metadata")?.get("sourceTrajectoryStepInfo")?;
    let trajectory_id = source.get("trajectoryId")?.as_str()?.to_owned();
    let step_index = source.get("stepIndex").and_then(|index| {
        index
            .as_u64()
            .or_else(|| index.as_str().and_then(|text| text.parse().ok()))
    })?;
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let resource = permission.get("resource");
    Some(WaitingApproval {
        trajectory_id,
        step_index,
        tool_name,
        arguments_json: text(
            step.get("metadata")
                .and_then(|meta| meta.get("toolCall"))
                .and_then(|call| call.get("argumentsJson")),
        ),
        action: text(resource.and_then(|resource| resource.get("action"))),
        target: text(resource.and_then(|resource| resource.get("target"))),
        description: text(permission.get("actionDescription")),
    })
}

/// Request body answering one waiting subagent step.
#[must_use]
pub fn answer_body(cascade_id: &str, waiting: &WaitingApproval, allow: bool) -> Value {
    json!({
        "cascadeId": cascade_id,
        "interaction": {
            "trajectoryId": waiting.trajectory_id,
            "stepIndex": waiting.step_index,
            "permission": { "allow": allow },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_http_port_line_is_found_among_other_log_lines() {
        let log = "I1212 server.go:1305] Language server listening on random port at 42377 for HTTPS (gRPC)\nI1212 server.go:1313] Language server listening on random port at 40729 for HTTP\n";
        assert_eq!(parse_port_line(log), Some(40729));
        assert_eq!(parse_port_line("nothing here"), None);
    }

    #[test]
    fn chunked_and_plain_bodies_decode() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_http_response(plain).expect("plain"), b"{}");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked).expect("chunked"), b"{\"a\":1}");
        let failed = b"HTTP/1.1 404 Not Found\r\n\r\n";
        assert_eq!(parse_http_response(failed), Err(LsError::Status(404)));
    }

    #[test]
    fn only_descendants_of_the_session_are_subagents() {
        let all = json!({"trajectorySummaries": {
            "child": {"status": "CASCADE_RUN_STATUS_RUNNING", "stepCount": 3,
                "trajectoryMetadata": {"parentConversationId": "root",
                    "subagentSpec": {"role": "Fixer"}}},
            "grandchild": {"status": "CASCADE_RUN_STATUS_IDLE", "stepCount": "2",
                "trajectoryMetadata": {"parentConversationId": "child"}},
            "foreign": {"status": "CASCADE_RUN_STATUS_RUNNING",
                "trajectoryMetadata": {"parentConversationId": "other"}},
            "root": {"status": "CASCADE_RUN_STATUS_RUNNING"}
        }});
        let found = parse_subagents(&all, "root").expect("parse");
        assert_eq!(
            found,
            vec![
                Subagent {
                    cascade_id: "child".into(),
                    role: Some("Fixer".into()),
                    running: true,
                    step_count: 3,
                },
                Subagent {
                    cascade_id: "grandchild".into(),
                    role: None,
                    running: false,
                    step_count: 2,
                },
            ]
        );
        assert_eq!(parse_subagents(&json!({}), "root"), Err(LsError::Protocol));
    }

    #[test]
    fn a_waiting_permission_step_is_recognized() {
        let page = json!({"steps": [
            {"status": "CORTEX_STEP_STATUS_DONE"},
            {"status": "CORTEX_STEP_STATUS_WAITING",
             "metadata": {
                "toolCall": {"name": "run_command",
                    "argumentsJson": "{\"CommandLine\":\"echo subagent-ok\"}"},
                "sourceTrajectoryStepInfo": {"trajectoryId": "t1", "stepIndex": 2,
                    "cascadeId": "child"}},
             "requestedInteraction": {"permission": {
                "resource": {"action": "command", "target": "echo subagent-ok"},
                "actionDescription": "Echo test string"}}}
        ]});
        let window = parse_steps(&page).expect("parse");
        let waiting = window.waiting.expect("waiting");
        assert_eq!(waiting.trajectory_id, "t1");
        assert_eq!(waiting.step_index, 2);
        assert_eq!(waiting.tool_name.as_deref(), Some("run_command"));
        assert_eq!(waiting.target.as_deref(), Some("echo subagent-ok"));
        assert_eq!(
            answer_body("child", &waiting, true),
            json!({"cascadeId": "child", "interaction": {"trajectoryId": "t1",
                "stepIndex": 2, "permission": {"allow": true}}})
        );
        // A waiting step without a permission request is not an approval.
        let other = json!({"steps": [{"status": "CORTEX_STEP_STATUS_WAITING"}]});
        assert_eq!(parse_steps(&other).expect("parse").waiting, None);
    }
}
