//! Bounded, untrusted display projections of native Antigravity ACP updates.
//!
//! `agent_message_chunk` and `agent_thought_chunk` stream as transient live updates and finalize
//! into durable segmented `Text` / `Reasoning` observations when the block ends (e.g. a tool call
//! starts, the stream kind changes, or `session/prompt` completes). Observed native tools are
//! display content and never dispatch Bcode tools.
use bcode_harness_models::{
    HarnessLiveStream, HarnessLiveUpdate, HarnessObservationKind, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_LIVE_UPDATES, MAX_HARNESS_PREVIEW_BYTES, MAX_HARNESS_TEXT_BYTES,
    MAX_HARNESS_TOOL_INPUT_BYTES,
};
use serde_json::{Value, json};
use std::collections::VecDeque;

/// Canonical tool prefix matching `[managed_tools].bridge_tool_prefix` in `bcode-plugin.toml`.
const BRIDGE_TOOL_PREFIX: &str = "mcp__bcode-tools__";
const TRUNCATED_SUFFIX: &str = "\n… [truncated]";
/// Total live text retained between two observe pages.
const MAX_LIVE_BYTES: usize = 256 * 1024;
/// Upper bound on one coalesced live update.
const MAX_UPDATE_TEXT: usize = 16 * 1024;
/// Native tool items whose start was already presented.
const MAX_STARTED_TOOLS: usize = 64;

struct ActiveSegment {
    segment_id: String,
    stream: HarnessLiveStream,
    offset: u64,
    buffer: String,
    truncated: bool,
    dropped_live: bool,
}

struct StartedTool {
    id: String,
    name: String,
    input_json: Option<String>,
    invocation: Option<Invocation>,
}

/// One ACP invocation may launch multiple agents. Its status is not their outcome.
#[derive(Default)]
struct Invocation {
    label: Option<String>,
    stage: &'static str,
}

impl StartedTool {
    fn project_invocation(
        &mut self,
        update: &Value,
        named: Option<&str>,
    ) -> Option<HarnessObservationKind> {
        let title = trimmed_title(update);
        let invocation_title = is_invocation_title(title);
        let invocation =
            if named == Some("invoke_subagent") || (named.is_none() && invocation_title) {
                self.invocation.get_or_insert_default()
            } else {
                self.invocation.as_mut()?
            };
        let stage = match update.get("status").and_then(Value::as_str) {
            Some("pending") => "launch pending",
            Some("in_progress") => "launching",
            Some("completed") => "launch completed",
            Some("failed") => "launch failed",
            Some("cancelled") => "launch cancelled",
            _ if invocation.stage.is_empty() => "launch requested",
            _ => invocation.stage,
        };
        let label = update
            .get("rawInput")
            .or_else(|| update.get("args"))
            .and_then(invocation_label)
            .or_else(|| {
                if invocation.label.is_some() {
                    return None;
                }
                short_label(title.filter(|_| !invocation_title)?)
            });
        if stage == invocation.stage
            && label
                .as_ref()
                .is_none_or(|l| Some(l) == invocation.label.as_ref())
        {
            return None;
        }
        if label.is_some() {
            invocation.label = label;
        }
        invocation.stage = stage;
        let label = invocation.label.as_deref().unwrap_or("Subagent");
        Some(HarnessObservationKind::Subagent {
            native_agent_id: self.id.clone(),
            status: format!("{label} · {stage}"),
        })
    }
}

fn trimmed_title(update: &Value) -> Option<&str> {
    update.get("title").and_then(Value::as_str).map(str::trim)
}

fn is_invocation_title(title: Option<&str>) -> bool {
    matches!(title, Some("invoke_subagent" | "Invoke Subagent"))
}

/// Whether a tool call starts native subagents: by its explicit name or, without one, its title.
pub fn launches_subagents(tool_call: &Value) -> bool {
    explicit_tool_name(tool_call).map_or_else(
        || is_invocation_title(trimmed_title(tool_call)),
        |name| matches!(name.as_str(), "invoke_subagent" | "start_subagent"),
    )
}

fn short_label(text: &str) -> Option<String> {
    let prefix = prefix_at_char_boundary(text, 120);
    let mut label = prefix.split_whitespace().collect::<Vec<_>>().join(" ");
    label.retain(|c| !c.is_control());
    if label.is_empty() {
        return None;
    }
    if prefix.len() < text.len() {
        label.push('…');
    }
    Some(label)
}

fn invocation_label(input: &Value) -> Option<String> {
    let specs = input
        .get("Subagents")
        .or_else(|| input.get("subagents"))
        .and_then(Value::as_array);
    let spec = specs.and_then(|s| s.first()).unwrap_or(input);
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| short_label(spec.get(key)?.as_str()?))
    };
    let name = field(&[
        "TypeName",
        "typeName",
        "type_name",
        "SubagentName",
        "subagentName",
        "subagent_name",
    ]);
    let role = field(&["Role", "role"]);
    let label = match (name, role) {
        (Some(name), Some(role)) if name != role => format!("{name}: {role}"),
        (Some(label), _) | (_, Some(label)) => label,
        _ => return None,
    };
    match specs.map(Vec::len) {
        Some(n) if n > 1 => Some(format!("{label} +{} more", n - 1)),
        _ => Some(label),
    }
}

/// Per-session display state. Bounded; cleared on connection loss.
#[derive(Default)]
pub struct Display {
    active: Option<ActiveSegment>,
    segment_seq: u64,
    pending: VecDeque<HarnessLiveUpdate>,
    bytes: usize,
    started_tools: VecDeque<StartedTool>,
    model: Option<String>,
    last_finalized_text: Option<String>,
}

impl Display {
    /// Record the session setting. It is not evidence about a particular prompt.
    pub fn set_model(&mut self, model: Option<&str>) {
        self.model = model.and_then(|value| bounded_id(Some(&Value::String(value.to_owned()))));
    }

    /// Return the current native model id if known.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Whether live updates are waiting for the next page.
    #[must_use]
    pub fn live_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether pending live updates used half of either bound.
    #[must_use]
    pub fn live_near_capacity(&self) -> bool {
        self.pending.len() >= MAX_HARNESS_LIVE_UPDATES / 2 || self.bytes >= MAX_LIVE_BYTES / 2
    }

    /// Take every pending live update for one page. Offered updates are never re-offered.
    pub fn take_live(&mut self) -> Vec<HarnessLiveUpdate> {
        self.bytes = 0;
        self.pending.drain(..).collect()
    }

    /// Reset turn-local last finalized text before a new foreground turn begins.
    pub fn begin_turn(&mut self) {
        self.last_finalized_text = None;
    }

    /// Return the last finalized assistant text of the current turn, if any.
    #[must_use]
    pub fn last_finalized_text(&self) -> Option<&str> {
        self.last_finalized_text.as_deref()
    }

    /// Forget streaming state, for example after the native connection is lost.
    pub fn clear(&mut self) {
        self.active = None;
        self.pending.clear();
        self.bytes = 0;
        self.started_tools.clear();
        self.last_finalized_text = None;
    }

    /// Append a streaming text or reasoning chunk. If the stream kind changes, flushes and returns
    /// the finalized durable observation for the previous segment.
    pub fn push_chunk(
        &mut self,
        stream: HarnessLiveStream,
        text: &str,
    ) -> Option<HarnessObservationKind> {
        if text.is_empty() {
            return None;
        }
        let flushed = if self.active.as_ref().is_some_and(|seg| seg.stream != stream) {
            self.flush_active()
        } else {
            None
        };

        if self.active.is_none() {
            self.segment_seq = self.segment_seq.saturating_add(1);
            let prefix = match stream {
                HarnessLiveStream::Text => "msg",
                HarnessLiveStream::Reasoning => "thought",
            };
            self.active = Some(ActiveSegment {
                segment_id: format!("acp-{prefix}-{}", self.segment_seq),
                stream,
                offset: 0,
                buffer: String::new(),
                truncated: false,
                dropped_live: false,
            });
        }

        if let Some(seg) = self.active.as_mut() {
            let max_durable = MAX_HARNESS_TEXT_BYTES.saturating_sub(TRUNCATED_SUFFIX.len());
            if !seg.truncated {
                let remaining = max_durable.saturating_sub(seg.buffer.len());
                if text.len() <= remaining {
                    seg.buffer.push_str(text);
                } else {
                    let prefix = prefix_at_char_boundary(text, remaining);
                    seg.buffer.push_str(prefix);
                    seg.buffer.push_str(TRUNCATED_SUFFIX);
                    seg.truncated = true;
                }
            }
        }

        self.push_live_chunks(text);
        flushed
    }

    /// Finalize the active text or reasoning segment, returning its durable observation.
    pub fn flush_active(&mut self) -> Option<HarnessObservationKind> {
        let seg = self.active.take()?;
        if seg.buffer.is_empty() {
            return None;
        }
        match seg.stream {
            HarnessLiveStream::Text => {
                self.last_finalized_text = Some(seg.buffer.clone());
                Some(HarnessObservationKind::Text {
                    text: seg.buffer,
                    segment_id: Some(seg.segment_id),
                })
            }
            HarnessLiveStream::Reasoning => Some(HarnessObservationKind::Reasoning {
                segment_id: Some(seg.segment_id),
                text: seg.buffer,
                opaque: false,
            }),
        }
    }

    /// Project a `tool_call` or `tool_call_update` payload into durable `Tool` / `ToolResult`
    /// observations.
    pub fn project_tool_update(&mut self, update: &Value) -> Vec<HarnessObservationKind> {
        let mut out = Vec::new();
        if let Some(flushed) = self.flush_active() {
            out.push(flushed);
        }
        let Some(tool_id) = bounded_id(update.get("toolCallId")) else {
            return out;
        };
        let status = update
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("in_progress");
        let named = explicit_tool_name(update);
        let explicit_name = named.clone().or_else(|| bounded_id(update.get("kind")));
        let input_json = extract_tool_input(update);
        let is_terminal = matches!(status, "completed" | "failed" | "cancelled");

        let invocation =
            if let Some(started) = self.started_tools.iter_mut().find(|t| t.id == tool_id) {
                // Update an already-started tool when a follow-up `tool_call_update` supplies a
                // more specific tool name or newly populated input arguments / locations / title.
                let next_name = explicit_name.unwrap_or_else(|| started.name.clone());
                let name_improved = started.name == "tool" && next_name != "tool";
                let input_changed = input_json.is_some() && input_json != started.input_json;
                if name_improved || input_changed {
                    started.name.clone_from(&next_name);
                    if let Some(new_input) = &input_json {
                        started.input_json = Some(new_input.clone());
                    }
                    if !is_terminal {
                        out.push(HarnessObservationKind::Tool {
                            native_tool_id: tool_id.clone(),
                            name: started.name.clone(),
                            status: status.to_owned(),
                            input_json: started.input_json.clone(),
                        });
                    }
                }
                started.project_invocation(update, named.as_deref())
            } else {
                let name = explicit_name.unwrap_or_else(|| "tool".to_owned());
                if self.started_tools.len() >= MAX_STARTED_TOOLS {
                    self.started_tools.pop_front();
                }
                let mut started = StartedTool {
                    id: tool_id.clone(),
                    name: name.clone(),
                    input_json: input_json.clone(),
                    invocation: None,
                };
                out.push(HarnessObservationKind::Tool {
                    native_tool_id: tool_id.clone(),
                    name,
                    status: status.to_owned(),
                    input_json,
                });
                let invocation = started.project_invocation(update, named.as_deref());
                self.started_tools.push_back(started);
                invocation
            };

        if is_terminal {
            let is_error = status != "completed"
                || update
                    .get("rawOutput")
                    .and_then(|o| o.get("exit_code").or_else(|| o.get("exitCode")))
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 0);
            let raw_text = extract_tool_output(update);
            let (output, truncated) = truncate_text(&raw_text, MAX_HARNESS_TEXT_BYTES);
            out.push(HarnessObservationKind::ToolResult {
                native_tool_id: tool_id,
                output,
                is_error,
                truncated,
            });
        }
        // Keep specific launch evidence visible after its generic tool result.
        out.extend(invocation);
        out
    }

    /// Build a bounded `Usage` observation from a `session/prompt` result's `usage` object.
    #[must_use]
    pub fn project_prompt_usage(usage: &Value) -> Option<HarnessObservationKind> {
        let input_tokens = usage.get("inputTokens").and_then(Value::as_u64)?;
        let output_tokens = usage
            .get("outputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read_input_tokens = usage
            .get("cachedReadTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_creation_input_tokens = usage
            .get("cachedWriteTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Some(HarnessObservationKind::Usage {
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            total_cost_micros: None,
            duration_ms: None,
            // Only a per-prompt report can supersede the canonical selected model.
            model: bounded_id(
                usage
                    .get("modelId")
                    .filter(|value| value.as_str().is_some_and(|id| id.trim() == id)),
            ),
        })
    }

    fn push_live_chunks(&mut self, text: &str) {
        let Some(seg) = self.active.as_mut() else {
            return;
        };
        let mut rest = text;
        while !rest.is_empty() {
            let mut chunk = prefix_at_char_boundary(rest, MAX_UPDATE_TEXT);
            if chunk.is_empty() {
                chunk = rest;
            }
            rest = &rest[chunk.len()..];
            let length = chunk.len() as u64;
            if seg.dropped_live {
                seg.offset = seg.offset.saturating_add(length);
                continue;
            }
            let bytes = self.bytes;
            let coalesced = self.pending.back_mut().is_some_and(|last| {
                if last.stream == seg.stream
                    && last.segment_id == seg.segment_id
                    && last.offset.saturating_add(last.text.len() as u64) == seg.offset
                    && last.text.len() + chunk.len() <= MAX_UPDATE_TEXT
                    && bytes + chunk.len() <= MAX_LIVE_BYTES
                {
                    last.text.push_str(chunk);
                    true
                } else {
                    false
                }
            });
            if !coalesced {
                if self.pending.len() >= MAX_HARNESS_LIVE_UPDATES
                    || self.bytes + chunk.len() > MAX_LIVE_BYTES
                {
                    seg.dropped_live = true;
                    seg.offset = seg.offset.saturating_add(length);
                    continue;
                }
                self.pending.push_back(HarnessLiveUpdate {
                    segment_id: seg.segment_id.clone(),
                    stream: seg.stream,
                    offset: seg.offset,
                    text: chunk.to_owned(),
                });
            }
            self.bytes = self.bytes.saturating_add(chunk.len());
            seg.offset = seg.offset.saturating_add(length);
        }
    }
}

/// Extract text from an ACP `agent_message_chunk` or `agent_thought_chunk` update.
#[must_use]
pub fn extract_chunk_text(update: &Value) -> Option<&str> {
    update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Format a bounded display preview of an inbound `session/request_permission` tool call.
#[must_use]
pub fn format_permission_preview(tool_call: &Value) -> Option<String> {
    let raw = tool_call
        .get("rawInput")
        .or_else(|| tool_call.get("args"))
        .and_then(|v| serde_json::to_string(v).ok())
        .or_else(|| {
            tool_call
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?;
    let (preview, _) = truncate_text(&raw, MAX_HARNESS_PREVIEW_BYTES);
    Some(preview)
}

/// Validate and return a bounded identifier string from a JSON value.
#[must_use]
pub fn bounded_id(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?.trim();
    if s.is_empty() || s.len() > MAX_HARNESS_ID_BYTES || s.chars().any(char::is_control) {
        return None;
    }
    Some(s.to_owned())
}

/// Native tool name of an ACP `ToolCall` / `ToolCallUpdate`.
///
/// Standard ACP carries no tool name, only a coarse `kind` (`execute`, `read`, `edit`, …), so
/// an explicit name is preferred when the agent supplies one: a top-level `name`, or a
/// `toolName`/`tool_name`/`name` in `_meta` (directly or under one vendor key). Structured MCP
/// tool calls from the host bridge server (`bcode-tools`) are normalized onto the manifest's
/// `mcp__bcode-tools__<wire>` prefix so single-hop host auto-approval matches reliably; untrusted
/// display titles and arguments never affect this name. The ACP `kind` is the fallback; the
/// manifest declares policy for both spellings.
#[must_use]
pub fn native_tool_name(tool_call: &Value) -> Option<String> {
    explicit_tool_name(tool_call).or_else(|| bounded_id(tool_call.get("kind")))
}

fn explicit_tool_name(tool_call: &Value) -> Option<String> {
    const NAME_KEYS: [&str; 3] = ["toolName", "tool_name", "name"];
    let named = |object: &Value| NAME_KEYS.iter().find_map(|key| bounded_id(object.get(key)));
    let raw_name = bounded_id(tool_call.get("name")).or_else(|| {
        let meta = tool_call.get("_meta")?;
        named(meta).or_else(|| {
            meta.as_object()?
                .values()
                .filter(|value| value.is_object())
                .find_map(named)
        })
    })?;
    Some(normalize_bridged_mcp_tool_name(tool_call, raw_name))
}

fn normalize_bridged_mcp_tool_name(tool_call: &Value, raw_name: String) -> String {
    const ALT_PREFIXES: [&str; 3] = ["mcp_bcode-tools_", "mcp_bcode_tools_", "mcp__bcode_tools__"];
    if raw_name.starts_with(BRIDGE_TOOL_PREFIX) {
        return raw_name;
    }
    for prefix in ALT_PREFIXES {
        if let Some(suffix) = raw_name.strip_prefix(prefix)
            && !suffix.is_empty()
        {
            let normalized = format!("{BRIDGE_TOOL_PREFIX}{suffix}");
            if normalized.len() <= MAX_HARNESS_ID_BYTES {
                return normalized;
            }
            return raw_name;
        }
    }
    if explicit_mcp_server_name(tool_call).as_deref() == Some(bcode_harness_mcp_bridge::SERVER_NAME)
    {
        let normalized = format!("{BRIDGE_TOOL_PREFIX}{raw_name}");
        if normalized.len() <= MAX_HARNESS_ID_BYTES {
            return normalized;
        }
    }
    raw_name
}

fn explicit_mcp_server_name(tool_call: &Value) -> Option<String> {
    const SERVER_KEYS: [&str; 4] = ["mcpServer", "mcp_server", "serverName", "server_name"];
    let server = |object: &Value| {
        SERVER_KEYS
            .iter()
            .find_map(|key| bounded_id(object.get(key)))
    };
    server(tool_call).or_else(|| {
        let meta = tool_call.get("_meta")?;
        server(meta).or_else(|| {
            meta.as_object()?
                .values()
                .filter(|value| value.is_object())
                .find_map(server)
        })
    })
}

fn bounded_tool_input(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    if value.as_object().is_some_and(serde_json::Map::is_empty) {
        return None;
    }
    let encoded = serde_json::to_string(value).ok()?;
    if encoded.len() <= MAX_HARNESS_TOOL_INPUT_BYTES {
        Some(encoded)
    } else {
        let summary = json!({
            "truncated": true,
            "bytes": encoded.len(),
        });
        serde_json::to_string(&summary).ok()
    }
}

/// Extract structured tool input JSON, falling back to ACP `locations` and `title` when
/// `rawInput` / `args` is absent or empty so tool cards always show what they operate on.
fn extract_tool_input(update: &Value) -> Option<String> {
    if let Some(encoded) = update
        .get("rawInput")
        .or_else(|| update.get("args"))
        .and_then(bounded_tool_input)
    {
        return Some(encoded);
    }
    let mut fallback = serde_json::Map::new();
    if let Some(first_loc) = update
        .get("locations")
        .and_then(Value::as_array)
        .and_then(|locs| locs.first())
    {
        if let Some(path) = first_loc
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            fallback.insert("path".to_owned(), Value::String(path.to_owned()));
        }
        if let Some(line) = first_loc.get("line").and_then(Value::as_u64) {
            fallback.insert("line".to_owned(), Value::from(line));
        }
    }
    if let Some(title) = update
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        fallback.insert("title".to_owned(), Value::String(title.to_owned()));
    }
    if fallback.is_empty() {
        None
    } else {
        bounded_tool_input(&Value::Object(fallback))
    }
}

fn format_acp_diff(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("diff") {
        return None;
    }
    let path = item
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or("file");
    let old_text = item.get("oldText").and_then(Value::as_str).unwrap_or("");
    let new_text = item.get("newText").and_then(Value::as_str)?;
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text.lines().collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text.lines().collect()
    };
    // Trim common prefix and suffix lines, retaining up to 3 lines of surrounding context.
    let prefix = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = old_lines.len().saturating_sub(prefix);
    let new_rem = new_lines.len().saturating_sub(prefix);
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take(old_rem.min(new_rem))
        .take_while(|(a, b)| a == b)
        .count();
    let ctx = 3_usize;
    let start = prefix.saturating_sub(ctx);
    let old_change_end = old_lines.len().saturating_sub(suffix);
    let new_change_end = new_lines.len().saturating_sub(suffix);
    let old_end = (old_change_end + ctx).min(old_lines.len());
    let new_end = (new_change_end + ctx).min(new_lines.len());
    let old_count = old_end.saturating_sub(start);
    let new_count = new_end.saturating_sub(start);
    let hunk_start = if old_count == 0 && new_count == 0 {
        0
    } else {
        start + 1
    };
    let mut out = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{hunk_start},{old_count} +{hunk_start},{new_count} @@"
    );
    for line in &old_lines[start..prefix] {
        out.push('\n');
        out.push(' ');
        out.push_str(line);
    }
    for line in &old_lines[prefix..old_change_end] {
        out.push('\n');
        out.push('-');
        out.push_str(line);
    }
    for line in &new_lines[prefix..new_change_end] {
        out.push('\n');
        out.push('+');
        out.push_str(line);
    }
    for line in &old_lines[old_change_end..old_end] {
        out.push('\n');
        out.push(' ');
        out.push_str(line);
    }
    Some(out)
}

fn extract_tool_output(update: &Value) -> String {
    if let Some(items) = update.get("content").and_then(Value::as_array) {
        let mut parts: Vec<String> = Vec::new();
        for item in items {
            if let Some(diff) = format_acp_diff(item) {
                parts.push(diff);
            } else if let Some(text) = item
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                parts.push(text.to_owned());
            } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n").replace('\t', "    ");
        }
    }
    if let Some(raw) = update.get("rawOutput") {
        if let Some(text) = raw.as_str() {
            return text.replace('\t', "    ");
        }
        if let Some(output) = raw
            .get("output")
            .or_else(|| raw.get("content"))
            .or_else(|| raw.get("text"))
            .or_else(|| raw.get("result"))
            .and_then(Value::as_str)
        {
            return output.replace('\t', "    ");
        }
        let stdout = raw.get("stdout").and_then(Value::as_str).unwrap_or("");
        let stderr = raw.get("stderr").and_then(Value::as_str).unwrap_or("");
        if !stdout.is_empty() || !stderr.is_empty() {
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (false, true) => stdout.to_owned(),
                (true, false) => stderr.to_owned(),
                (false, false) => format!("{stdout}\n{stderr}"),
                (true, true) => String::new(),
            };
            return combined.replace('\t', "    ");
        }
    }
    String::new()
}

/// Truncate UTF-8 text safely at a character boundary, appending a suffix if truncated.
#[must_use]
pub fn truncate_text(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let budget = max_bytes.saturating_sub(TRUNCATED_SUFFIX.len());
    let prefix = prefix_at_char_boundary(text, budget);
    (format!("{prefix}{TRUNCATED_SUFFIX}"), true)
}

fn prefix_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_usage_requires_a_valid_per_prompt_model() {
        let mut display = Display::default();
        display.set_model(Some("session-default"));
        for (id, expected) in [
            (json!("opus"), Some("opus")),
            (Value::Null, None),
            (json!(""), None),
            (json!("opus\n"), None),
            (json!("op\tus"), None),
            (json!("x".repeat(MAX_HARNESS_ID_BYTES + 1)), None),
        ] {
            let usage = json!({"inputTokens": 1, "modelId": id});
            let Some(HarnessObservationKind::Usage { model, .. }) =
                Display::project_prompt_usage(&usage)
            else {
                panic!("missing usage");
            };
            assert_eq!(model.as_deref(), expected);
            assert_eq!(display.model(), Some("session-default"));
        }
    }

    #[test]
    fn subagent_invocation_enriches_and_preserves_normal_tool_result() {
        let mut display = Display::default();
        let start = json!({"toolCallId":"a", "kind":"other", "title":"Invoke Subagent", "status":"pending"});
        assert_eq!(native_tool_name(&start).as_deref(), Some("other"));
        assert!(
            matches!(display.project_tool_update(&start).as_slice(), [HarnessObservationKind::Tool { .. }, HarnessObservationKind::Subagent {status, ..}] if status == "Subagent · launch pending")
        );
        let args = json!({"toolCallId":"a", "status":"in_progress", "rawInput":{"TypeName":"DeepCoder", "Role":"Review\nparser", "Prompt":"private prompt"}});
        assert!(
            matches!(display.project_tool_update(&args).as_slice(), [HarnessObservationKind::Tool { .. }, HarnessObservationKind::Subagent {status, ..}] if status == "DeepCoder: Review parser · launching")
        );
        assert_eq!(display.project_tool_update(&args), []);
        let end = json!({"toolCallId":"a", "status":"completed", "rawOutput":"accepted"});
        assert!(
            matches!(display.project_tool_update(&end).as_slice(), [HarnessObservationKind::ToolResult {output, is_error:false, ..}, HarnessObservationKind::Subagent {native_agent_id, status}] if native_agent_id == "a" && status == "DeepCoder: Review parser · launch completed" && output == "accepted")
        );
    }

    #[test]
    fn metadata_identifies_a_bounded_batch_but_tool_content_never_does() {
        let mut display = Display::default();
        let call = json!({"toolCallId":"b", "_meta":{"antigravity":{"toolName":"invoke_subagent"}}, "rawInput":{"subagents":[{"typeName":"探".repeat(500), "role":"test\u{1b}"},{}]}, "status":"failed"});
        assert!(
            matches!(display.project_tool_update(&call).as_slice(), [HarnessObservationKind::Tool { .. }, HarnessObservationKind::ToolResult {is_error:true,..}, HarnessObservationKind::Subagent {status,..}] if status.len() < 200 && status.ends_with("…: test +1 more · launch failed"))
        );
        for unrelated in [
            json!({"toolCallId":"c", "title":"Read invoke_subagent docs", "rawInput":{"TypeName":"DeepCoder"}, "rawOutput":"invoke_subagent"}),
            json!({"toolCallId":"d", "name":"run_command", "title":"invoke_subagent"}),
            json!({"toolCallId":"e", "name":"manage_subagents"}),
        ] {
            assert!(matches!(
                display.project_tool_update(&unrelated).as_slice(),
                [HarnessObservationKind::Tool { .. }]
            ));
        }
        display.clear();
        assert!(matches!(
            display
                .project_tool_update(&json!({"toolCallId":"b", "status":"cancelled"}))
                .as_slice(),
            [
                HarnessObservationKind::Tool { .. },
                HarnessObservationKind::ToolResult { .. }
            ]
        ));
    }

    #[test]
    fn tool_name_prefers_explicit_names_and_falls_back_to_acp_kind() {
        assert_eq!(
            native_tool_name(&json!({"name": "run_command", "kind": "execute"})).as_deref(),
            Some("run_command")
        );
        assert_eq!(
            native_tool_name(&json!({"kind": "execute", "_meta": {"toolName": "run_command"}}))
                .as_deref(),
            Some("run_command")
        );
        assert_eq!(
            native_tool_name(
                &json!({"kind": "read", "_meta": {"antigravity": {"tool_name": "view_file"}}})
            )
            .as_deref(),
            Some("view_file")
        );
        assert_eq!(
            native_tool_name(&json!({"kind": "execute", "title": "echo hi"})).as_deref(),
            Some("execute")
        );
        assert_eq!(native_tool_name(&json!({"title": "untitled"})), None);
    }

    #[test]
    fn bridged_mcp_tool_names_normalize_from_structured_fields_only() {
        assert_eq!(
            native_tool_name(&json!({"name": "mcp__bcode-tools__ocr_extract"})).as_deref(),
            Some("mcp__bcode-tools__ocr_extract")
        );
        assert_eq!(
            native_tool_name(&json!({"name": "mcp_bcode-tools_ocr_extract"})).as_deref(),
            Some("mcp__bcode-tools__ocr_extract")
        );
        assert_eq!(
            native_tool_name(&json!({"name": "mcp_bcode_tools_ocr_extract"})).as_deref(),
            Some("mcp__bcode-tools__ocr_extract")
        );
        assert_eq!(
            native_tool_name(&json!({
                "name": "ocr_extract",
                "_meta": {"mcpServer": "bcode-tools"}
            }))
            .as_deref(),
            Some("mcp__bcode-tools__ocr_extract")
        );
        assert_eq!(
            native_tool_name(&json!({
                "kind": "other",
                "_meta": {"antigravity": {"mcp_server": "bcode-tools", "toolName": "ocr_extract"}}
            }))
            .as_deref(),
            Some("mcp__bcode-tools__ocr_extract")
        );
        // Foreign MCP server is not rewritten onto the bcode-tools prefix.
        assert_eq!(
            native_tool_name(&json!({
                "name": "ocr_extract",
                "_meta": {"mcpServer": "other-server"}
            }))
            .as_deref(),
            Some("ocr_extract")
        );
        // Empty suffix after bridge prefix does not normalize to an auto-approvable name.
        assert_eq!(
            native_tool_name(&json!({"name": "mcp_bcode-tools_"})).as_deref(),
            Some("mcp_bcode-tools_")
        );
        // Untrusted title alone never confers bridged tool identity.
        assert_eq!(
            native_tool_name(&json!({"kind": "other", "title": "mcp__bcode-tools__ocr_extract"}))
                .as_deref(),
            Some("other")
        );
    }

    #[test]
    fn tool_call_update_enriches_started_tool_and_formats_acp_diffs_and_outputs() {
        let mut display = Display::default();
        // Initial `tool_call` arrives with empty `rawInput`, only coarse `kind`, `title`, and `locations`.
        let initial = display.project_tool_update(&json!({
            "toolCallId": "tc-1",
            "kind": "edit",
            "status": "pending",
            "title": "Edit src/main.rs",
            "locations": [{"path": "src/main.rs", "line": 12}],
            "rawInput": {}
        }));
        assert_eq!(initial.len(), 1);
        assert!(matches!(
            &initial[0],
            HarnessObservationKind::Tool { native_tool_id, name, input_json: Some(input), .. }
                if native_tool_id == "tc-1"
                    && name == "edit"
                    && input.contains("\"path\":\"src/main.rs\"")
                    && input.contains("\"title\":\"Edit src/main.rs\"")
        ));

        // Follow-up `tool_call_update` supplies full `rawInput` while still in progress.
        let enriched = display.project_tool_update(&json!({
            "toolCallId": "tc-1",
            "kind": "edit",
            "status": "in_progress",
            "rawInput": {"file_path": "src/main.rs", "old_string": "a", "new_string": "b"}
        }));
        assert_eq!(enriched.len(), 1);
        assert!(matches!(
            &enriched[0],
            HarnessObservationKind::Tool { native_tool_id, input_json: Some(input), .. }
                if native_tool_id == "tc-1" && input.contains("\"file_path\":\"src/main.rs\"")
        ));

        // Terminal update with ACP `type: "diff"` content renders as a unified diff.
        let completed = display.project_tool_update(&json!({
            "toolCallId": "tc-1",
            "kind": "edit",
            "status": "completed",
            "content": [{
                "type": "diff",
                "path": "src/main.rs",
                "oldText": "fn main() {\n    println!(\"old\");\n}\n",
                "newText": "fn main() {\n    println!(\"new\");\n}\n"
            }]
        }));
        assert_eq!(completed.len(), 1);
        let HarnessObservationKind::ToolResult {
            native_tool_id,
            output,
            is_error,
            ..
        } = &completed[0]
        else {
            panic!("expected ToolResult");
        };
        assert_eq!(native_tool_id, "tc-1");
        assert!(!is_error);
        assert!(output.contains("--- a/src/main.rs"));
        assert!(output.contains("+++ b/src/main.rs"));
        assert!(output.contains("-    println!(\"old\");"));
        assert!(output.contains("+    println!(\"new\");"));

        // `rawOutput` with `stdout`/`stderr` and non-zero `exitCode` surfaces cleanly.
        let failed = display.project_tool_update(&json!({
            "toolCallId": "tc-2",
            "kind": "execute",
            "status": "completed",
            "rawInput": {"command": "cargo test"},
            "rawOutput": {"stdout": "running 1 test", "stderr": "test failed", "exitCode": 1}
        }));
        assert!(failed.iter().any(|obs| matches!(
            obs,
            HarnessObservationKind::ToolResult { output, is_error: true, .. }
                if output.contains("running 1 test") && output.contains("test failed")
        )));
    }
}
