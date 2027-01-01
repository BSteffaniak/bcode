//! Deadlines live with the native reader. Neither the page consumer nor a connected
//! frontend is required to refuse an unanswered request.
use super::{StreamState, parent_bridge};
use bcode_claude_code::{
    CallbackRequest, CallbackResponse, ClaudeSession, Error, Event, NativeMessage, Settlement,
};
use bcode_harness_models::{HarnessObservationKind, HarnessToolWait, NATIVE_TOOL_WAIT_NAMESPACE};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

const WARN: Duration = Duration::from_mins(3);
// Leave room before Claude Code's ten-minute hook deadline.
const REFUSE: Duration = Duration::from_mins(5);

struct Announcement {
    id: String,
    wait: HarnessToolWait,
    at: Instant,
    warned: bool,
    attempted: bool,
}

pub struct Watch {
    questions: BTreeMap<String, Instant>,
    call: Option<Announcement>,
    // A late assistant envelope can repeat a tool already released to Claude Code.
    progressed: BTreeSet<String>,
    interrupt: Option<Duration>,
}

impl Watch {
    pub(super) fn new(minutes: u32) -> Self {
        Self {
            questions: BTreeMap::new(),
            call: None,
            progressed: BTreeSet::new(),
            interrupt: (minutes != 0).then(|| Duration::from_mins(u64::from(minutes)).max(WARN)),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let call = self.call.as_ref().and_then(|call| {
            if call.attempted {
                return None;
            }
            let delay = if call.warned { self.interrupt? } else { WARN };
            Some(call.at + delay)
        });
        self.questions.values().copied().chain(call).min()
    }

    pub(super) async fn next(
        &mut self,
        session: &mut ClaudeSession,
        stream: &Mutex<StreamState>,
    ) -> Result<Event, Error> {
        let client = session.client();
        loop {
            // Remove completed callbacks even under continuous traffic. The transport
            // bounds the number still active. A response already being written wins.
            self.questions.retain(|id, _| client.awaiting_response(id));
            if let Some(id) = self
                .questions
                .iter()
                .find(|(_, due)| **due <= Instant::now())
                .map(|(id, _)| id.clone())
            {
                self.questions.remove(&id);
                // Hooks never become interactions. Human and parent requests that
                // reached canonical storage may wait for a remote answer indefinitely.
                if stream
                    .lock()
                    .is_ok_and(|state| state.normalizer.delivered(&id))
                {
                    continue;
                }
                match client.respond(&id, CallbackResponse::Error).await {
                    Ok(_) => return Ok(Event::CallbackCancelled { request_id: id }),
                    Err(Error::StaleCallback) => continue,
                    Err(error) => return Err(error),
                }
            }
            let event = if let Some(deadline) = self.deadline() {
                // Poll queued native evidence before acting on the clock.
                if let Ok(event) = tokio::time::timeout_at(deadline, session.next_event()).await {
                    event?
                } else {
                    if self.tick(stream) {
                        let acknowledged = client.interrupt().await.is_ok();
                        if acknowledged {
                            self.call = None;
                        }
                        interrupted(stream, acknowledged);
                    }
                    continue;
                }
            } else {
                session.next_event().await?
            };
            self.observe(&event, stream);
            return Ok(event);
        }
    }

    fn progress(&mut self, id: Option<&str>) {
        if let Some(id) = id.filter(|id| id.len() <= bcode_harness_models::MAX_HARNESS_ID_BYTES)
            && self.progressed.len() < bcode_harness_models::MAX_HARNESS_ITEMS
        {
            self.progressed.insert(id.to_owned());
        }
    }

    fn foreground(&self, message: &NativeMessage) -> bool {
        let value = match message {
            NativeMessage::Assistant(value)
            | NativeMessage::User(value)
            | NativeMessage::Result(value)
            | NativeMessage::System(value)
            | NativeMessage::Stream(value)
            | NativeMessage::Notice(value) => value,
        };
        if !value["parent_tool_use_id"].is_null() {
            return false;
        }
        let task = value["subtype"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("task_"));
        if task || value["type"] == "tool_progress" {
            return self
                .call
                .as_ref()
                .is_none_or(|call| value["tool_use_id"].as_str() == Some(&call.id));
        }
        true
    }

    pub(super) fn observe(&mut self, event: &Event, stream: &Mutex<StreamState>) {
        if let Event::Message(message) = event
            && !self.foreground(message)
        {
            return;
        }
        match event {
            Event::Callback {
                request_id,
                request,
            } => {
                if let CallbackRequest::CanUseTool { tool_use_id, .. }
                | CallbackRequest::HookCallback { tool_use_id, .. } = request
                {
                    self.progress(tool_use_id.as_deref());
                }
                // A bridged tool invocation may itself be running indefinitely.
                if !matches!(request, CallbackRequest::McpMessage { server_name, .. } if server_name != parent_bridge::SERVER)
                {
                    self.questions
                        .insert(request_id.clone(), Instant::now() + REFUSE);
                }
            }
            Event::CallbackCancelled { request_id } => {
                self.questions.remove(request_id);
            }
            Event::Message(NativeMessage::Stream(value)) => {
                if !matches!(
                    value.pointer("/event/type").and_then(Value::as_str),
                    Some("content_block_delta" | "content_block_start")
                ) {
                    return;
                }
            }
            Event::Message(NativeMessage::Notice(value)) => {
                if value["type"] != "tool_progress" {
                    return;
                }
                self.progress(value["tool_use_id"].as_str());
            }
            Event::Message(NativeMessage::System(value)) => {
                if !matches!(
                    value["subtype"].as_str(),
                    Some(
                        "task_started"
                            | "task_progress"
                            | "task_updated"
                            | "task_notification"
                            | "init"
                    )
                ) && value["state"] != "idle"
                {
                    return;
                }
                self.progress(value["tool_use_id"].as_str());
            }
            Event::Message(NativeMessage::User(value)) => {
                if let Some(blocks) = value.pointer("/message/content").and_then(Value::as_array) {
                    for block in blocks {
                        if block["type"] == "tool_result"
                            && let Some(id) = block["tool_use_id"].as_str()
                        {
                            self.progressed.remove(id);
                        }
                    }
                }
            }
            Event::Message(NativeMessage::Result(_)) => self.progressed.clear(),
            Event::Settlement(Settlement::Running) | Event::Attribution(_) => return,
            _ => {}
        }
        // A hook means the call reached the execution path. Once released it can
        // run silently, so never infer that a missing result means a missing start.
        if self.call.take().is_some_and(|call| call.warned) {
            publish(stream, None, None);
        }
        self.arm(event);
    }

    fn arm(&mut self, event: &Event) {
        if self.questions.is_empty()
            && self.progressed.len() < bcode_harness_models::MAX_HARNESS_ITEMS
            && let Some(block) = announced_tool(event)
            && let Some(id) = block["id"].as_str()
            && !id.is_empty()
            && id.len() <= bcode_harness_models::MAX_HARNESS_ID_BYTES
            && !self.progressed.contains(id)
        {
            let tool = block["name"]
                .as_str()
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                })
                .unwrap_or("native tool");
            let since_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or_default();
            self.call = Some(Announcement {
                id: id.to_owned(),
                attempted: false,
                at: Instant::now(),
                warned: false,
                wait: HarnessToolWait {
                    tool: tool.into(),
                    since_ms,
                },
            });
        }
    }

    /// True once per announcement, only on an instance configured for unattended use.
    pub(super) fn tick(&mut self, stream: &Mutex<StreamState>) -> bool {
        let Some(call) = &mut self.call else {
            return false;
        };
        let age = call.at.elapsed();
        if !call.warned && age >= WARN {
            call.warned = true;
            publish(
                stream,
                Some(&call.wait),
                Some(&format!(
                    "{} announced {} minutes ago. No start confirmed.",
                    call.wait.tool,
                    age.as_secs() / 60
                )),
            );
        }
        if !call.attempted && self.interrupt.is_some_and(|limit| age >= limit) {
            call.attempted = true;
            return true;
        }
        false
    }
}

fn announced_tool(event: &Event) -> Option<&Value> {
    let block = match event {
        Event::Message(NativeMessage::Assistant(value))
            if value["parent_tool_use_id"].is_null() =>
        {
            value
                .pointer("/message/content")?
                .as_array()?
                .iter()
                .find(|block| block["type"] == "tool_use")?
        }
        Event::Message(NativeMessage::Stream(value)) if value["parent_tool_use_id"].is_null() => {
            value.pointer("/event/content_block")?
        }
        _ => return None,
    };
    (block["type"] == "tool_use").then_some(block)
}

fn interrupted(stream: &Mutex<StreamState>, acknowledged: bool) {
    let note = if acknowledged {
        if let Ok(mut state) = stream.lock()
            && let Some(ack) = state
                .normalizer
                .observation(HarnessObservationKind::Vendor {
                    namespace: bcode_harness_models::NATIVE_INTERRUPT_ACK_NAMESPACE.into(),
                    detail: json!(true),
                })
        {
            state.push(vec![ack]);
        }
        "Interrupt acknowledged. Tool outcome unknown. Check for effects before retrying."
    } else {
        "Interrupt unconfirmed. Tool outcome unknown. Check for effects before retrying."
    };
    if acknowledged {
        publish(stream, None, Some(note));
    } else if let Ok(mut stream) = stream.lock()
        && let Some(notice) = stream
            .normalizer
            .observation(HarnessObservationKind::Diagnostic {
                code: "native_tool_wait".into(),
                message: note.into(),
            })
    {
        stream.push(vec![notice]);
    }
}

fn publish(stream: &Mutex<StreamState>, wait: Option<&HarnessToolWait>, note: Option<&str>) {
    if let Ok(mut stream) = stream.lock() {
        let state = HarnessObservationKind::Vendor {
            namespace: NATIVE_TOOL_WAIT_NAMESPACE.into(),
            detail: json!(wait),
        };
        let notice = note.map(|message| HarnessObservationKind::Diagnostic {
            code: "native_tool_wait".into(),
            message: message.into(),
        });
        let observations = std::iter::once(state)
            .chain(notice)
            .filter_map(|kind| stream.normalizer.observation(kind))
            .collect();
        stream.push(observations);
    }
}
