//! Conversion of stored `OpenCode` conversations into import events.
//!
//! `OpenCode` has stored conversations in two layouts. Version 1 keeps `message` and `part` rows
//! under `session`; version 2 keeps `session_message` and `session_part` rows under
//! `session_v2`. Both follow the public `OpenCode` source at commit `2ace7df3` (schemas in
//! `packages/schema/src/v1/session.ts` and `session-message.ts`, order and meaning of version 1
//! rows in `packages/core/src/database/v1-migration.bun.ts`).

use bcode_session_import::{ImportWarning, ImportableSessionEvent, ImportableSessionEventKind};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const INTERRUPTED_TOOL: &str = "[OpenCode recorded no result: the tool call was interrupted]";

// Text that neither the user nor the model wrote is imported as the result of a closed tool call
// under these names. It can come from any file, command or skill, so it must stay data.
/// Context `OpenCode` added to the conversation.
const CONTEXT_TOOL: &str = "opencode_context";
/// A change of the instructions `OpenCode` told the model about.
const UPDATE_TOOL: &str = "opencode_update";
/// A skill the user activated.
const SKILL_TOOL: &str = "opencode_skill";
/// A shell command the user ran.
const SHELL_TOOL: &str = "opencode_shell";

/// Most characters of a tool result beside a compaction summary, as in `OpenCode`.
const KEPT_OUTPUT_CHARS: usize = 1_250;
/// Most characters of a file name or type in a note.
const NAME_CHARS: usize = 120;

/// The point back to which the user undid a conversation without continuing it.
pub struct Revert {
    /// First undone message.
    pub message_id: String,
    /// First undone part of that message; the parts before it stay. Only in version 1.
    pub part_id: Option<String>,
}

/// One version 1 message with its parts in `OpenCode`'s order.
pub struct MessageV1 {
    pub id: String,
    pub time_ms: Option<u64>,
    /// `None` when the row is not JSON.
    pub data: Option<Value>,
    pub parts: Vec<PartV1>,
}

/// One version 1 part.
pub struct PartV1 {
    pub id: String,
    pub time_ms: Option<u64>,
    /// `None` when the row is not JSON.
    pub data: Option<Value>,
}

/// One version 2 message with its separately stored content parts in order.
pub struct MessageV2 {
    pub id: String,
    pub kind: String,
    pub time_ms: Option<u64>,
    /// `None` when the row is not JSON.
    pub data: Option<Value>,
    /// Content parts; `None` for a row that is not JSON.
    pub parts: Vec<Option<Value>>,
}

/// Convert a version 1 conversation, up to where the user undid it.
pub fn convert_v1(
    mut messages: Vec<MessageV1>,
    revert: Option<&Revert>,
) -> (Vec<ImportableSessionEvent>, Vec<ImportWarning>) {
    let mut history = History {
        // The text version 1 kept beside a summary includes the reasoning.
        keeps_reasoning: true,
        ..History::default()
    };
    if let Some(revert) = revert
        && let Some(index) = messages
            .iter()
            .position(|message| message.id == revert.message_id)
    {
        history.undone = count(messages.len() - index);
        let kept_parts = revert
            .part_id
            .as_ref()
            .and_then(|id| messages[index].parts.iter().position(|part| part.id == *id))
            .filter(|kept| *kept > 0);
        messages.truncate(index + usize::from(kept_parts.is_some()));
        if let (Some(kept), Some(message)) = (kept_parts, messages.last_mut()) {
            message.parts.truncate(kept);
        }
    }
    let messages = messages.as_slice();
    // Compaction summaries, which are imported with the request they answer.
    let mut summaries = BTreeSet::new();
    for message in messages {
        history.start_message(&message.id);
        if summaries.contains(message.id.as_str()) {
            continue;
        }
        let Some(data) = &message.data else {
            history.malformed_messages += 1;
            continue;
        };
        match data.get("role").and_then(Value::as_str) {
            Some("user") => {
                if let Some(request) = message
                    .parts
                    .iter()
                    .filter_map(|part| part.data.as_ref())
                    .find(|part| part_type(part) == Some("compaction"))
                {
                    if let Some(summary) = compaction_summary(messages, &message.id) {
                        summaries.insert(summary.id.as_str());
                        history.compaction_v1(message, request, summary);
                    }
                } else {
                    history.user_v1(message, data);
                }
            }
            Some("assistant") => history.assistant_v1(message, data),
            Some("system") => {
                if let Some(text) = message_text(data) {
                    let id = message.id.as_str();
                    history.added_text(id, message.time_ms, CONTEXT_TOOL, text);
                }
            }
            // Without a known role nobody can say who spoke.
            _ => history.unknown_messages += 1,
        }
    }
    history.finish()
}

/// Convert a version 2 conversation, up to where the user undid it.
pub fn convert_v2(
    messages: &[MessageV2],
    revert: Option<&Revert>,
) -> (Vec<ImportableSessionEvent>, Vec<ImportWarning>) {
    let kept = revert
        .and_then(|revert| {
            messages
                .iter()
                .position(|message| message.id == revert.message_id)
        })
        .unwrap_or(messages.len());
    let mut history = History {
        undone: count(messages.len() - kept),
        ..History::default()
    };
    for message in &messages[..kept] {
        history.start_message(&message.id);
        let Some(data) = &message.data else {
            history.malformed_messages += 1;
            continue;
        };
        history.message_v2(message, data);
    }
    history.finish()
}

/// The reply that summarizes the conversation for the compaction request `request_id`.
fn compaction_summary<'a>(messages: &'a [MessageV1], request_id: &str) -> Option<&'a MessageV1> {
    messages.iter().find(|message| {
        message.data.as_ref().is_some_and(|data| {
            data.get("role").and_then(Value::as_str) == Some("assistant")
                && data.get("summary").and_then(Value::as_bool) == Some(true)
                && string_field(data, "parentID").as_deref() == Some(request_id)
        })
    })
}

#[derive(Default)]
struct History {
    events: Vec<ImportableSessionEvent>,
    /// Position of the first event of each message.
    starts: BTreeMap<String, usize>,
    model: Option<(String, String)>,
    agent: Option<String>,
    /// Whether the text kept beside a summary includes reasoning.
    keeps_reasoning: bool,
    undone: u64,
    malformed_messages: u64,
    malformed_parts: u64,
    unknown_messages: u64,
    unknown_parts: u64,
    failed_replies: u64,
    attachments: u64,
}

impl History {
    fn finish(self) -> (Vec<ImportableSessionEvent>, Vec<ImportWarning>) {
        let warnings = [
            (
                "undone_messages",
                "messages undone in OpenCode were left out",
                self.undone,
            ),
            (
                "malformed_messages",
                "malformed OpenCode message rows were skipped",
                self.malformed_messages,
            ),
            (
                "malformed_parts",
                "malformed OpenCode part rows were skipped",
                self.malformed_parts,
            ),
            (
                "unknown_messages",
                "OpenCode messages of an unknown role or type were skipped",
                self.unknown_messages,
            ),
            (
                "unknown_parts",
                "unknown OpenCode part rows were skipped",
                self.unknown_parts,
            ),
            (
                "failed_replies",
                "OpenCode replies that ended with an error were imported without the error",
                self.failed_replies,
            ),
            (
                "attachment_references",
                "OpenCode attachments were imported as notes without their content",
                self.attachments,
            ),
        ]
        .into_iter()
        .filter(|(_, _, count)| *count > 0)
        .map(|(code, message, count)| ImportWarning::counted(code, message, count))
        .collect();
        (self.events, warnings)
    }

    fn start_message(&mut self, id: &str) {
        self.starts.insert(id.to_owned(), self.events.len());
    }

    fn push(&mut self, id: &str, timestamp_ms: Option<u64>, kind: ImportableSessionEventKind) {
        self.events.push(ImportableSessionEvent {
            external_event_id: Some(id.to_owned()),
            timestamp_ms,
            kind,
        });
    }

    /// Add text that neither the user nor the model wrote, as the result of a closed tool call.
    ///
    /// Never import such text as a system message: a model may take that for an instruction.
    fn added_text(&mut self, id: &str, time_ms: Option<u64>, tool: &str, text: String) {
        if !text.trim().is_empty() {
            self.added_result(id, time_ms, tool, &Value::Null, text, false);
        }
    }

    fn added_result(
        &mut self,
        id: &str,
        time_ms: Option<u64>,
        tool: &str,
        input: &Value,
        result: String,
        is_error: bool,
    ) {
        self.tool(
            id,
            time_ms,
            ToolCall {
                id: id.to_owned(),
                name: Some(tool.to_owned()),
                input: Some(input),
                result,
                is_error,
            },
        );
    }

    fn skill(&mut self, id: &str, time_ms: Option<u64>, skill: &Value) {
        if let Some(text) = string_field(skill, "text") {
            let input = json!({ "name": string_field(skill, "name").unwrap_or_default() });
            self.added_result(id, time_ms, SKILL_TOOL, &input, text, false);
        }
    }

    /// Record the model a message ran on, when it is another than before.
    fn select_model(&mut self, id: &str, time_ms: Option<u64>, model: Option<(String, String)>) {
        let Some((provider, model)) = model else {
            return;
        };
        let selected = (provider.clone(), model.clone());
        if self.model.as_ref() != Some(&selected) {
            self.model = Some(selected);
            self.push(
                id,
                time_ms,
                ImportableSessionEventKind::ModelChanged { provider, model },
            );
        }
    }

    /// Record the agent a message ran with, when it is another than before.
    fn select_agent(&mut self, id: &str, time_ms: Option<u64>, agent: Option<String>) {
        if let Some(agent_id) = agent
            && self.agent.as_ref() != Some(&agent_id)
        {
            self.agent = Some(agent_id.clone());
            self.push(
                id,
                time_ms,
                ImportableSessionEventKind::AgentChanged { agent_id },
            );
        }
    }

    fn select_v1(&mut self, message: &MessageV1, data: &Value) {
        let model = string_field(data, "providerID")
            .zip(string_field(data, "modelID"))
            .or_else(|| {
                let model = data.get("model")?;
                string_field(model, "providerID").zip(string_field(model, "modelID"))
            });
        self.select_model(&message.id, message.time_ms, model);
        // Replies of older versions name the agent `mode`.
        let agent = string_field(data, "agent").or_else(|| string_field(data, "mode"));
        self.select_agent(&message.id, message.time_ms, agent);
    }

    /// Text older versions stored in the message itself, for a message without known parts.
    fn fallback_text(
        &mut self,
        message: &MessageV1,
        data: &Value,
        kind: impl Fn(String) -> ImportableSessionEventKind,
    ) {
        if let Some(text) = message_text(data) {
            self.push(&message.id, message.time_ms, kind(text));
        }
    }

    fn user_v1(&mut self, message: &MessageV1, data: &Value) {
        self.select_v1(message, data);
        let mut prompt = Vec::new();
        let mut files = Vec::new();
        let mut added = Vec::new();
        let mut understood = false;
        for part in &message.parts {
            let Some(data) = &part.data else {
                self.malformed_parts += 1;
                continue;
            };
            understood = true;
            match part_type(data) {
                Some("text") => {
                    let Some(text) = string_field(data, "text") else {
                        continue;
                    };
                    if flag(data, "ignored") {
                        // Shown to the user only; it was never part of the conversation.
                    } else if flag(data, "synthetic") {
                        // OpenCode wrote this into the prompt, not the user.
                        added.push((part, text));
                    } else {
                        prompt.push(text);
                    }
                }
                Some("file") => {
                    self.attachments += 1;
                    files.push(file_note(data));
                }
                // An `agent` part is an @mention inside the prompt text, not a change of agent.
                // The task call that follows a `subtask` part holds its prompt.
                Some("agent" | "subtask" | "snapshot" | "patch") => {}
                _ => {
                    self.unknown_parts += 1;
                    understood = false;
                }
            }
        }
        // The user attached the files, so they belong to the prompt, also when it has no text.
        prompt.append(&mut files);
        if !prompt.is_empty() {
            self.push(
                &message.id,
                message.time_ms,
                ImportableSessionEventKind::UserMessage {
                    text: prompt.join("\n\n"),
                },
            );
        } else if !understood {
            self.fallback_text(message, data, |text| {
                ImportableSessionEventKind::UserMessage { text }
            });
        }
        for (part, text) in added {
            self.added_text(&part.id, part.time_ms, CONTEXT_TOOL, text);
        }
    }

    fn assistant_v1(&mut self, message: &MessageV1, data: &Value) {
        self.select_v1(message, data);
        self.count_failure(data);
        let mut understood = false;
        for part in &message.parts {
            let Some(data) = &part.data else {
                self.malformed_parts += 1;
                continue;
            };
            if self.assistant_part_v1(part, data) {
                understood = true;
            } else {
                self.unknown_parts += 1;
            }
        }
        if !understood {
            self.fallback_text(message, data, |text| {
                ImportableSessionEventKind::AssistantMessage { text }
            });
        }
    }

    fn assistant_part_v1(&mut self, part: &PartV1, data: &Value) -> bool {
        match part_type(data) {
            Some("text") => self.assistant_text(&part.id, part.time_ms, data),
            Some("reasoning") => self.reasoning(&part.id, part.time_ms, data),
            Some("tool") => {
                let state = data.get("state").unwrap_or(&Value::Null);
                let (result, is_error) = self.tool_result_v1(state);
                self.tool(
                    &part.id,
                    part.time_ms,
                    ToolCall {
                        id: string_field(data, "callID").unwrap_or_else(|| part.id.clone()),
                        name: string_field(data, "tool"),
                        input: state.get("input"),
                        result,
                        is_error,
                    },
                );
            }
            Some("step-finish") => {
                if let Some(tokens) = data.get("tokens") {
                    self.push(&part.id, part.time_ms, usage(tokens));
                }
            }
            Some("file") => {
                self.attachments += 1;
                self.push(
                    &part.id,
                    part.time_ms,
                    ImportableSessionEventKind::SystemMessage {
                        text: "[An attachment of this OpenCode reply was not imported]".to_owned(),
                    },
                );
            }
            Some("step-start" | "snapshot" | "patch" | "agent" | "retry") => {}
            _ => return false,
        }
        true
    }

    fn tool_result_v1(&mut self, state: &Value) -> (String, bool) {
        match state.get("status").and_then(Value::as_str) {
            Some("error") => {
                let output = state
                    .pointer("/metadata/output")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                (join_result(output, string_field(state, "error")), true)
            }
            Some("pending" | "running") => (INTERRUPTED_TOOL.to_owned(), true),
            _ => {
                let output = match state.get("output") {
                    Some(Value::String(text)) => text.clone(),
                    Some(output) => output.to_string(),
                    None => return (INTERRUPTED_TOOL.to_owned(), true),
                };
                (
                    self.with_file_notes(output, items(state, "attachments")),
                    false,
                )
            }
        }
    }

    /// Record what writing a summary used, also when it failed.
    fn compaction_usage_v1(&mut self, summary: &MessageV1) {
        let steps = summary
            .parts
            .iter()
            .filter_map(|part| Some((part, part.data.as_ref()?)))
            .filter(|(_, data)| part_type(data) == Some("step-finish"))
            .filter_map(|(part, data)| Some((part.id.as_str(), part.time_ms, data.get("tokens")?)))
            .collect::<Vec<_>>();
        for (id, time_ms, tokens) in &steps {
            self.push(id, *time_ms, usage(tokens));
        }
        if steps.is_empty()
            && let Some(tokens) = summary.data.as_ref().and_then(|data| data.get("tokens"))
        {
            self.push(&summary.id, summary.time_ms, usage(tokens));
        }
    }

    /// Import a compaction request and its summary as one compaction.
    ///
    /// A summary that failed or never finished replaced nothing, so only its usage is imported.
    fn compaction_v1(&mut self, message: &MessageV1, request: &Value, summary: &MessageV1) {
        self.compaction_usage_v1(summary);
        if summary.data.as_ref().is_none_or(|data| {
            data.get("error").is_some_and(|error| !error.is_null())
                || data.pointer("/time/completed").is_none_or(Value::is_null)
        }) {
            return;
        }
        let text = summary
            .parts
            .iter()
            .filter_map(|part| part.data.as_ref())
            .filter(|part| part_type(part) == Some("text"))
            .filter_map(|part| string_field(part, "text"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let kept = string_field(request, "tail_start_id")
            .map_or_else(String::new, |id| self.text_since(&id));
        self.compaction(&message.id, message.time_ms, &text, &kept);
    }

    fn message_v2(&mut self, message: &MessageV2, data: &Value) {
        let (id, time_ms) = (message.id.as_str(), message.time_ms);
        match message.kind.as_str() {
            "agent-switched" => self.select_agent(id, time_ms, string_field(data, "agent")),
            "model-switched" => self.select_model(id, time_ms, model_v2(data)),
            "user" => self.user_v2(id, time_ms, data),
            "synthetic" | "system" => {
                let tool = if message.kind == "system" {
                    UPDATE_TOOL
                } else {
                    CONTEXT_TOOL
                };
                let text = string_field(data, "text").unwrap_or_default();
                self.added_text(id, time_ms, tool, text);
            }
            "skill" => self.skill(id, time_ms, data),
            "shell" => self.shell(id, time_ms, data),
            "assistant" => self.assistant_v2(message, data),
            "compaction" => {
                if let Some(tokens) = data.get("tokens") {
                    self.push(id, time_ms, usage(tokens));
                }
                // One that failed or is still running replaced nothing.
                if data.get("status").and_then(Value::as_str) != Some("completed") {
                    return;
                }
                let kept = data
                    .pointer("/metadata/recent")
                    .or_else(|| data.get("recent"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        data.pointer("/metadata/keepID")
                            .and_then(Value::as_str)
                            .map(|id| self.text_since(id))
                    })
                    .unwrap_or_default();
                let summary = string_field(data, "summary").unwrap_or_default();
                self.compaction(id, time_ms, &summary, &kept);
            }
            "idle" | "location-switched" => {}
            _ => self.unknown_messages += 1,
        }
    }

    fn user_v2(&mut self, id: &str, time_ms: Option<u64>, data: &Value) {
        let (files, skills) = (items(data, "files"), items(data, "skills"));
        self.attachments += count(files.len());
        let mut prompt = string_field(data, "text").into_iter().collect::<Vec<_>>();
        prompt.extend(files.iter().map(file_note));
        if prompt.is_empty() {
            prompt.extend(skills.iter().filter_map(|skill| {
                let name = clean_name(&string_field(skill, "name")?);
                Some(format!("[OpenCode skill activated: {name}]"))
            }));
        }
        if !prompt.is_empty() {
            self.push(
                id,
                time_ms,
                ImportableSessionEventKind::UserMessage {
                    text: prompt.join("\n\n"),
                },
            );
        }
        for skill in skills {
            self.skill(id, time_ms, skill);
        }
    }

    /// Import a shell command the user ran: the command is the user's, its output is not.
    fn shell(&mut self, id: &str, time_ms: Option<u64>, data: &Value) {
        let Some(command) = string_field(data, "command") else {
            return;
        };
        self.push(
            id,
            time_ms,
            ImportableSessionEventKind::UserMessage {
                text: format!("!{command}"),
            },
        );
        let exit = data.get("exit").and_then(Value::as_i64);
        let mut result = data
            .pointer("/output/output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Some(exit) = exit {
            if !result.is_empty() && !result.ends_with('\n') {
                result.push('\n');
            }
            result.push_str("Exit code: ");
            result.push_str(&exit.to_string());
        }
        let is_error = exit != Some(0);
        if result.is_empty() {
            INTERRUPTED_TOOL.clone_into(&mut result);
        }
        let input = json!({ "command": command });
        self.added_result(id, time_ms, SHELL_TOOL, &input, result, is_error);
    }

    fn assistant_v2(&mut self, message: &MessageV2, data: &Value) {
        let (id, time_ms) = (message.id.as_str(), message.time_ms);
        self.select_model(id, time_ms, model_v2(data));
        self.select_agent(id, time_ms, string_field(data, "agent"));
        self.count_failure(data);
        // Rows of builds that stored content inline come after the separately stored parts.
        let inline = items(data, "content").iter().map(Some);
        for part in message.parts.iter().map(Option::as_ref).chain(inline) {
            let Some(part) = part else {
                self.malformed_parts += 1;
                continue;
            };
            let time_ms = part
                .pointer("/time/created")
                .and_then(Value::as_u64)
                .or(time_ms);
            match part_type(part) {
                Some("text") => self.assistant_text(id, time_ms, part),
                Some("reasoning") => self.reasoning(id, time_ms, part),
                Some("tool") => {
                    let state = part.get("state").unwrap_or(&Value::Null);
                    let (result, is_error) = self.tool_result_v2(state);
                    self.tool(
                        id,
                        time_ms,
                        ToolCall {
                            id: string_field(part, "id").unwrap_or_else(|| id.to_owned()),
                            name: string_field(part, "name"),
                            input: state.get("input"),
                            result,
                            is_error,
                        },
                    );
                }
                _ => self.unknown_parts += 1,
            }
        }
        if let Some(tokens) = data.get("tokens") {
            self.push(id, time_ms, usage(tokens));
        }
    }

    fn tool_result_v2(&mut self, state: &Value) -> (String, bool) {
        let status = state.get("status").and_then(Value::as_str);
        if !matches!(status, Some("completed" | "error")) {
            return (INTERRUPTED_TOOL.to_owned(), true);
        }
        let content = items(state, "content");
        let text = content
            .iter()
            .filter(|item| part_type(item) == Some("text"))
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let files = content
            .iter()
            .filter(|item| part_type(item) == Some("file"))
            .cloned()
            .collect::<Vec<_>>();
        let text = self.with_file_notes(text, &files);
        if status == Some("error") {
            let error = state
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            return (join_result(Some(text), error), true);
        }
        (text, false)
    }

    fn assistant_text(&mut self, id: &str, time_ms: Option<u64>, part: &Value) {
        if let Some(text) = string_field(part, "text") {
            self.push(
                id,
                time_ms,
                ImportableSessionEventKind::AssistantMessage { text },
            );
        }
    }

    fn reasoning(&mut self, id: &str, time_ms: Option<u64>, part: &Value) {
        if let Some(text) = string_field(part, "text") {
            self.push(
                id,
                time_ms,
                ImportableSessionEventKind::AssistantReasoningMessage { text },
            );
        }
    }

    fn tool(&mut self, id: &str, time_ms: Option<u64>, call: ToolCall<'_>) {
        self.push(
            id,
            time_ms,
            ImportableSessionEventKind::ToolCallRequested {
                tool_call_id: call.id.clone(),
                tool_name: call.name.unwrap_or_else(|| "unknown".to_owned()),
                arguments_json: arguments_json(call.input),
            },
        );
        self.push(
            id,
            time_ms,
            ImportableSessionEventKind::ToolCallFinished {
                tool_call_id: call.id,
                result: call.result,
                is_error: call.is_error,
            },
        );
    }

    /// Record a compaction. The messages `OpenCode` kept beside the summary go into it, because
    /// the summary replaces everything before it.
    fn compaction(&mut self, id: &str, time_ms: Option<u64>, summary: &str, kept: &str) {
        if summary.trim().is_empty() {
            // A provider-side compaction has no text; the messages before it stay in effect.
            return;
        }
        let summary = if kept.trim().is_empty() {
            summary.to_owned()
        } else {
            format!("{summary}\n\nMost recent messages before this summary:\n\n{kept}")
        };
        self.push(
            id,
            time_ms,
            ImportableSessionEventKind::ContextCompacted { summary },
        );
    }

    /// The conversation from message `id` until now as text, labeled like `OpenCode`'s own.
    ///
    /// The compaction event hides these messages from the model, so everything it could still
    /// need of them has to be in this text.
    fn text_since(&self, id: &str) -> String {
        let Some(events) = self
            .starts
            .get(id)
            .and_then(|start| self.events.get(*start..))
        else {
            return String::new();
        };
        // The tool of the latest call; its result follows directly.
        let mut tool = "";
        events
            .iter()
            .filter_map(|event| match &event.kind {
                ImportableSessionEventKind::UserMessage { text } => Some(format!("[User]: {text}")),
                ImportableSessionEventKind::AssistantMessage { text } => {
                    Some(format!("[Assistant]: {text}"))
                }
                ImportableSessionEventKind::AssistantReasoningMessage { text }
                    if self.keeps_reasoning =>
                {
                    Some(format!("[Assistant reasoning]: {text}"))
                }
                ImportableSessionEventKind::ToolCallRequested {
                    tool_name,
                    arguments_json,
                    ..
                } => {
                    tool = tool_name;
                    match tool {
                        // The user's own entry before it, or the result after it, says it all.
                        CONTEXT_TOOL | UPDATE_TOOL | SHELL_TOOL => None,
                        SKILL_TOOL => Some(format!("[Skill activated]: {arguments_json}")),
                        _ => Some(format!(
                            "[Assistant tool call]: {tool_name}({arguments_json})"
                        )),
                    }
                }
                ImportableSessionEventKind::ToolCallFinished {
                    result, is_error, ..
                } => match tool {
                    // The summary was written under the instructions of that time.
                    UPDATE_TOOL => None,
                    CONTEXT_TOOL => Some(format!("[Synthetic context]: {result}")),
                    SKILL_TOOL => Some(result.clone()),
                    SHELL_TOOL => Some(format!("[Shell]: {}", kept_output(result))),
                    _ if *is_error => Some(format!("[Tool error]: {}", kept_output(result))),
                    _ => Some(format!("[Tool result]: {}", kept_output(result))),
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn count_failure(&mut self, message: &Value) {
        if message.get("error").is_some_and(|error| !error.is_null()) {
            self.failed_replies += 1;
        }
    }

    fn with_file_notes(&mut self, mut text: String, files: &[Value]) -> String {
        for file in files {
            self.attachments += 1;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&file_note(file));
        }
        text
    }
}

struct ToolCall<'a> {
    id: String,
    name: Option<String>,
    input: Option<&'a Value>,
    result: String,
    is_error: bool,
}

/// Tool arguments as a JSON object. An interrupted call can hold unfinished JSON text.
fn arguments_json(input: Option<&Value>) -> String {
    match input {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::String(text)) => {
            if serde_json::from_str::<Value>(text).is_ok_and(|value| value.is_object()) {
                text.clone()
            } else {
                json!({ "input": text }).to_string()
            }
        }
        Some(input) => input.to_string(),
    }
}

fn join_result(output: Option<String>, error: Option<String>) -> String {
    let text = [output, error]
        .into_iter()
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        "tool call failed".to_owned()
    } else {
        text
    }
}

/// Token usage as Bcode counts it.
///
/// `OpenCode`'s counts do not overlap. Bcode's input includes what was read from and written to
/// the cache, and its output includes the reasoning.
fn usage(tokens: &Value) -> ImportableSessionEventKind {
    let count = |pointer: &str| {
        tokens
            .pointer(pointer)
            .and_then(Value::as_u64)
            .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
    };
    let sum = |counts: &[Option<u32>]| counts.iter().flatten().copied().reduce(u32::saturating_add);
    let (read, write) = (count("/cache/read"), count("/cache/write"));
    let reasoning = count("/reasoning");
    let input = sum(&[count("/input"), read, write]);
    let output = sum(&[count("/output"), reasoning]);
    ImportableSessionEventKind::ModelUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: count("/total").or_else(|| sum(&[input, output])),
        cached_input_tokens: read,
        cache_write_input_tokens: write,
        reasoning_tokens: reasoning,
    }
}

fn model_v2(data: &Value) -> Option<(String, String)> {
    let model = data.get("model")?;
    string_field(model, "providerID").zip(string_field(model, "id"))
}

/// Name a file without its content, which can be a whole image in a `data:` URL.
fn file_note(file: &Value) -> String {
    let location = ["/source/path", "/source/uri", "/url", "/uri"]
        .into_iter()
        .find_map(|pointer| {
            file.pointer(pointer)
                .and_then(Value::as_str)
                .filter(|location| !location.is_empty() && !location.starts_with("data:"))
        });
    let name = string_field(file, "filename")
        .or_else(|| string_field(file, "name"))
        .or_else(|| location.map(ToOwned::to_owned))
        .unwrap_or_else(|| "unnamed file".to_owned());
    let mime = string_field(file, "mime").unwrap_or_else(|| "unknown type".to_owned());
    format!(
        "[OpenCode attachment not imported: {} ({})]",
        clean_name(&name),
        clean_name(&mime)
    )
}

/// A name on one line and of bounded length, which cannot end the note around it.
fn clean_name(name: &str) -> String {
    let name = name.replace(['[', ']'], " ");
    let words = name
        .split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    shortened(&words, NAME_CHARS).map_or_else(|| words.clone(), |start| format!("{start}…"))
}

/// A tool result as the text beside a summary shows it.
fn kept_output(result: &str) -> String {
    shortened(result, KEPT_OUTPUT_CHARS).map_or_else(
        || result.to_owned(),
        |start| format!("{start}\n[truncated]"),
    )
}

/// The first `limit` characters of a text that is longer.
fn shortened(text: &str, limit: usize) -> Option<&str> {
    text.char_indices().nth(limit).map(|(end, _)| &text[..end])
}

/// Text older versions stored in the message itself.
fn message_text(data: &Value) -> Option<String> {
    string_field(data, "text").or_else(|| string_field(data, "content"))
}

fn count(number: usize) -> u64 {
    u64::try_from(number).unwrap_or(u64::MAX)
}

fn part_type(part: &Value) -> Option<&str> {
    part.get("type").and_then(Value::as_str)
}

fn flag(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_bool) == Some(true)
}

fn items<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value
        .get(field)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn string_field(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
}
