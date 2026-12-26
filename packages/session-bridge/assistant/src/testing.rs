//! A scripted Bcode, for tests of an application's assistant: no daemon, no model.

use std::sync::{Arc, Mutex, PoisonError};

use bcode_session_bridge::BridgeEvents;
use bcode_session_bridge::models::VersionRange;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::{Application, Bridge};

/// Every request the script received, oldest first (each names its `op`).
pub type Requests = Arc<Mutex<Vec<serde_json::Value>>>;

/// A conversation the script does not find when asked for its summary.
pub const MISSING_SESSION: &str = "missing";

/// The frame of a bridge event, such as `{"event": "tool_invoke", ...}`.
#[must_use]
pub fn event(event: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({"frame": "event", "event": event})
}

/// The event that calls `tool` with `arguments` in the script's new conversation.
#[must_use]
pub fn tool_call(id: &str, tool: &str, arguments: &serde_json::Value) -> serde_json::Value {
    event(&serde_json::json!({
        "event": "tool_invoke",
        "invocation_id": id,
        "session_id": "new",
        "tool_call_id": id,
        "tool_name": tool,
        "arguments_json": arguments.to_string(),
        "deadline_ms": 10000
    }))
}

/// A scripted session bridge.
///
/// It gives each request a canned answer, records it, and sends `before(op, n)` (for the n-th
/// request with that `op`) ahead of its answer. Send events as [`event`]s. The n-th `observe`
/// begins observation `o<n>`. It negotiates
/// protocol version 1, so writes register as `mutating`, and [`Bridge::open_command`] fails.
///
/// # Panics
///
/// * In the script's task, not the caller's, when a line it receives is not JSON
pub async fn scripted(
    app: Application,
    before: impl Fn(&str, usize) -> Vec<serde_json::Value> + Send + 'static,
) -> (Bridge, BridgeEvents, Requests) {
    let (app_side, bridge_side) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(app_side);
    let (bridge_read, mut bridge_write) = tokio::io::split(bridge_side);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        let mut lines = BufReader::new(bridge_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: serde_json::Value = serde_json::from_str(&line).expect("requests are JSON");
            let op = frame["request"]["op"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let seen = {
                let mut all = recorded.lock().unwrap_or_else(PoisonError::into_inner);
                all.push(frame["request"].clone());
                all.iter().filter(|r| r["op"] == op.as_str()).count()
            };
            let ok = match op.as_str() {
                "hello" => serde_json::json!({
                    "kind": "hello",
                    "version": 1,
                    "bridge_versions": {"min": 1, "max": 1},
                    "bcode_version": "test"
                }),
                "submit" => serde_json::json!({
                    "kind": "submitted", "turn_id": "t", "queued": false
                }),
                "register_tools" => serde_json::json!({
                    "kind": "tools_registered", "tool_count": 1, "profile_count": 1
                }),
                "create_session" => serde_json::json!({
                    "kind": "session",
                    "session": {
                        "id": "new",
                        "working_directory": "/w",
                        "created_at_ms": 0,
                        "updated_at_ms": 0,
                        "client_count": 0
                    }
                }),
                "observe" => serde_json::json!({
                    "kind": "observing", "observation_id": format!("o{seen}")
                }),
                "list_models" => serde_json::json!({"kind": "models", "models": [
                    {"provider": "openai", "model": "gpt-x", "display_name": "GPT X",
                     "efforts": []}
                ]}),
                "list_sessions" => serde_json::json!({
                    "kind": "sessions",
                    "sessions": [{
                        "id": "s1", "title": "Why did it fail?",
                        "working_directory": "/w", "created_at_ms": 0,
                        "updated_at_ms": 2000, "client_count": 0
                    }],
                    "next_cursor": null
                }),
                _ => serde_json::json!({"kind": "done"}),
            };
            let mut out = before(&op, seen);
            out.push(
                if op == "summary" && frame["request"]["session_id"] == MISSING_SESSION {
                    serde_json::json!({"frame": "response", "id": frame["id"], "error": {
                        "code": "session_not_found", "message": "session not found"
                    }})
                } else {
                    serde_json::json!({"frame": "response", "id": frame["id"], "ok": ok})
                },
            );
            for frame in out {
                if bridge_write
                    .write_all(format!("{frame}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });
    let (bridge, events) = Bridge::connect(app, read, write, VersionRange::supported())
        .await
        .expect("the script speaks the protocol");
    (bridge, events, requests)
}
