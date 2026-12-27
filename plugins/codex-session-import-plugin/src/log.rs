//! What the entries of a Codex rollout mean.
//!
//! Codex writes `sessions/<year>/<month>/<day>/rollout-<time>-<id>.jsonl` and may compress old
//! rollouts to `.jsonl.zst`. The conversation is in the `response_item` entries; `event_msg`
//! entries repeat it for display. The first versions wrote the items without an envelope.

use bcode_session_import::ImportFailure;
use bcode_session_import_jsonl::{
    IMAGE_PLACEHOLDER, LogReader, Origin, Preview, SessionLog, Settings, Transcript,
    agent_directory, text_at, timestamp_ms,
};
use serde_json::{Value, json};

/// Provider of sessions from before Codex recorded one.
const DEFAULT_PROVIDER: &str = "openai";

/// Beginnings of text that Codex, not the user, put into a user message. Newer rollouts mark
/// such text themselves.
const HOST_TEXT: &[&str] = &[
    "# AGENTS.md instructions",
    "<INSTRUCTIONS>",
    "<codex_internal_context",
    "<environment_context>",
    "<hook_prompt",
    "<permissions instructions>",
    "<skill>",
    "<subagent_notification>",
    "<turn_aborted>",
    "<user_instructions>",
    "<user_shell_command>",
];

/// Ends a tool result for which the rollout does not tell whether the tool succeeded.
pub const UNKNOWN_OUTCOME: &str = "[Codex did not record whether this call succeeded.]";

/// Heading under which IDE extensions put the user's own request, after the editor's state.
const IDE_REQUEST: &str = "## My request for Codex:";

/// Codex's session logs.
pub struct CodexLog;

impl SessionLog for CodexLog {
    const SOURCE_ID: &'static str = "codex";
    const DISPLAY_NAME: &'static str = "Codex";
    const DESCRIPTION: &'static str = "Codex session history";
    const DEPTH: usize = 3;

    fn is_session(stem: &str) -> bool {
        stem.starts_with("rollout-")
    }

    fn preview(entry: &Value, preview: &mut Preview) {
        let (kind, payload) = envelope(entry);
        match kind {
            // A forked session repeats the header of the one it came from after its own.
            "session_meta" if preview.session_id.is_none() => {
                preview.session_id = text_at(payload, "/id").map(str::to_owned);
                preview.working_directory = text_at(payload, "/cwd").map(str::to_owned);
                preview.created(text_at(payload, "/timestamp"));
                preview.is_subagent = payload.pointer("/source/subagent").is_some()
                    || text_at(payload, "/thread_source") == Some("subagent");
            }
            "event_msg" if item_kind(payload) == "thread_name_updated" => {
                if let Some(name) = text_at(payload, "/thread_name") {
                    preview.title = Some(name.to_owned());
                }
            }
            "response_item" if item_kind(payload) == "message" => match text_at(payload, "/role") {
                Some("assistant") => preview.has_conversation = true,
                Some("user") => {
                    for part in user_parts(payload) {
                        preview.has_conversation |= !matches!(part, UserPart::Host);
                        if let UserPart::Text(text) = part {
                            let own = text
                                .split_once(IDE_REQUEST)
                                .map_or(text, |(_, request)| request);
                            preview.prompt(own);
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        preview.created(text_at(entry, "/timestamp"));
    }

    fn reader() -> impl LogReader {
        Reader {
            provider: DEFAULT_PROVIDER.to_owned(),
            started: false,
            entries: 0,
        }
    }
}

/// Where the sessions are: `sessions` below `CODEX_HOME` or `~/.codex`, and the configured paths.
///
/// # Errors
///
/// Returns an error when the configuration cannot be loaded.
pub fn settings() -> Result<Settings, ImportFailure> {
    Settings::load(
        agent_directory("CODEX_HOME", ".codex", "sessions"),
        |config| {
            let source = config.codex;
            (source.enabled, source.path_mode, source.paths)
        },
    )
}

/// Kind and payload of an entry, also of the first versions' entries without an envelope.
fn envelope(entry: &Value) -> (&str, &Value) {
    let kind = item_kind(entry);
    match entry.get("payload") {
        Some(payload) => (kind, payload),
        None if !kind.is_empty() => ("response_item", entry),
        None if entry.get("id").is_some() && entry.get("timestamp").is_some() => {
            ("session_meta", entry)
        }
        None if entry.get("record_type").is_some() => ("state", entry),
        None => ("", entry),
    }
}

fn item_kind(value: &Value) -> &str {
    value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

struct Reader {
    provider: String,
    started: bool,
    /// Entries read, which names calls that have no identity of their own.
    entries: u64,
}

impl LogReader for Reader {
    fn read(&mut self, entry: &Value, transcript: &mut Transcript) {
        self.entries += 1;
        let (kind, payload) = envelope(entry);
        let origin = Origin {
            id: text_at(payload, "/id").map(str::to_owned),
            timestamp_ms: text_at(entry, "/timestamp").and_then(timestamp_ms),
        };
        match kind {
            "session_meta" => {
                if !std::mem::replace(&mut self.started, true)
                    && let Some(provider) = text_at(payload, "/model_provider")
                {
                    provider.clone_into(&mut self.provider);
                }
            }
            "turn_context" => {
                if let Some(model) = text_at(payload, "/model") {
                    transcript.model(&origin, &self.provider, model);
                }
            }
            "compacted" => {
                transcript.compacted(&origin, text_at(payload, "/message").unwrap_or_default());
            }
            "event_msg" => rolled_back(payload, &origin, transcript),
            "response_item" => self.item(payload, &origin, transcript),
            "inter_agent_communication" | "inter_agent_communication_metadata" => {
                side_chain(transcript);
            }
            "state" | "world_state" | "token_usage_record" | "security_risk_score" => {}
            _ => transcript.count(
                "unknown_entries",
                "entry/entries of an unknown kind left out",
            ),
        }
    }
}

impl Reader {
    fn item(&self, item: &Value, origin: &Origin, transcript: &mut Transcript) {
        // Calls that the model provider ran itself have no result item, and some no identity.
        let call_id = text_at(item, "/call_id")
            .or_else(|| text_at(item, "/id"))
            .map_or_else(
                || format!("codex-entry-{}", self.entries),
                ToOwned::to_owned,
            );
        match item_kind(item) {
            "message" => message(item, origin, transcript),
            "reasoning" => transcript.reasoning(origin, reasoning_text(item)),
            "function_call" => {
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                transcript.tool_call(origin, &call_id, tool_name(item), json_text(arguments));
            }
            "custom_tool_call" => {
                let input = item.get("input").cloned().unwrap_or_default();
                let arguments = json!({ "input": input }).to_string();
                transcript.tool_call(origin, &call_id, tool_name(item), arguments);
            }
            "local_shell_call" => {
                transcript.tool_call(origin, &call_id, "local_shell", field_json(item, "action"));
            }
            "tool_search_call" => {
                let arguments = field_json(item, "arguments");
                transcript.tool_call(origin, &call_id, "tool_search", arguments);
            }
            "function_call_output" | "custom_tool_call_output" => {
                let (output, outcome) = tool_output(item.get("output"), transcript);
                finish(origin, &call_id, output, outcome, transcript);
            }
            "tool_search_output" => {
                let tools = field_json(item, "tools");
                finish(origin, &call_id, tools, status_outcome(item), transcript);
            }
            "web_search_call" => {
                let arguments = field_json(item, "action");
                transcript.tool_call(origin, &call_id, "web_search", arguments);
                hosted_result(item, &call_id, "", origin, transcript);
            }
            "image_generation_call" => {
                let arguments = json!({ "prompt": item.get("revised_prompt") }).to_string();
                transcript.tool_call(origin, &call_id, "image_generation", arguments);
                hosted_result(item, &call_id, IMAGE_PLACEHOLDER, origin, transcript);
                transcript.images(1);
            }
            "agent_message" => side_chain(transcript),
            // Compactions are read from their own entry; the others are state of Codex.
            "compaction"
            | "compaction_summary"
            | "compaction_trigger"
            | "context_compaction"
            | "configuration_update"
            | "ghost_snapshot" => {}
            _ => transcript.count(
                "unknown_entries",
                "entry/entries of an unknown kind left out",
            ),
        }
    }
}

/// The user took back turns. They were said, so they stay, and a note tells it.
fn rolled_back(event: &Value, origin: &Origin, transcript: &mut Transcript) {
    if item_kind(event) != "thread_rolled_back" {
        // Other events repeat response items for display or report progress.
        return;
    }
    let turns = event.get("num_turns").and_then(Value::as_u64).unwrap_or(1);
    transcript.note(
        origin,
        format!("The user took back the last {turns} turn(s) before this point in Codex."),
    );
    transcript.count(
        "rolled_back_turns",
        "rollback(s) of turns noted; the turns stay in the history",
    );
}

fn message(item: &Value, origin: &Origin, transcript: &mut Transcript) {
    match text_at(item, "/role") {
        Some("assistant") => {
            for part in content(item) {
                if let Some(text) = text_at(part, "/text").or_else(|| text_at(part, "/refusal")) {
                    transcript.assistant(origin, text);
                }
            }
        }
        Some("user") => {
            let mut images = 0;
            for part in user_parts(item) {
                match part {
                    UserPart::Text(text) => transcript.user(origin, text),
                    UserPart::Image => images += 1,
                    UserPart::ImageTag => {}
                    UserPart::Host => injected(transcript),
                    UserPart::Unknown => transcript.count(
                        "unknown_blocks",
                        "content block(s) of an unknown kind left out",
                    ),
                }
            }
            transcript.message_images(origin, images);
        }
        // Developer and system messages are instructions of Codex.
        _ => injected(transcript),
    }
}

/// What a part of a user message is.
#[derive(Debug, PartialEq, Eq)]
enum UserPart<'a> {
    /// The user's own words.
    Text(&'a str),
    Image,
    /// Text that only frames an image.
    ImageTag,
    /// Text that Codex added.
    Host,
    Unknown,
}

fn user_parts(item: &Value) -> impl Iterator<Item = UserPart<'_>> {
    let kinds = item
        .pointer("/internal_chat_message_metadata_passthrough/content_item_kinds")
        .and_then(Value::as_array);
    let parts = item.get("content").and_then(Value::as_array);
    let is_image = move |index: usize| {
        parts
            .and_then(|parts| parts.get(index))
            .is_some_and(|part| item_kind(part) == "input_image")
    };
    content(item).enumerate().map(move |(index, part)| {
        let text = part.get("text").and_then(Value::as_str);
        let kind = kinds
            .and_then(|kinds| kinds.get(index))
            .and_then(Value::as_str)
            .filter(|kind| *kind != "unknown");
        if kind != Some("user.text")
            && text.is_some_and(|text| match text.trim() {
                "</image>" => index > 0 && is_image(index - 1),
                text => is_image(index + 1) && opens_image(text),
            })
        {
            return UserPart::ImageTag;
        }
        if kind.is_some_and(|kind| !kind.starts_with("user.")) {
            return UserPart::Host;
        }
        match item_kind(part) {
            "input_text" | "text" => {
                let text = text.unwrap_or_default();
                let start = text.trim_start();
                if kind.is_none() && HOST_TEXT.iter().any(|host| start.starts_with(host)) {
                    UserPart::Host
                } else {
                    UserPart::Text(text)
                }
            }
            "input_image" => UserPart::Image,
            _ => UserPart::Unknown,
        }
    })
}

/// Whether a text is nothing but the tag that Codex puts before an image, such as
/// `<image name=[Image #1]>`.
fn opens_image(text: &str) -> bool {
    text.strip_prefix("<image")
        .and_then(|rest| rest.strip_suffix('>'))
        .is_some_and(|attributes| {
            (attributes.is_empty() || attributes.starts_with(' '))
                && !attributes.contains(['<', '>', '\n'])
        })
}

/// The readable parts of a reasoning item: its summary, or else the reasoning itself.
fn reasoning_text(item: &Value) -> String {
    ["summary", "content"]
        .into_iter()
        .map(|field| {
            item.get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| text_at(part, "/text"))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// What a rollout tells about the end of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed,
    Unknown,
}

impl Outcome {
    const fn of(succeeded: bool) -> Self {
        if succeeded {
            Self::Succeeded
        } else {
            Self::Failed
        }
    }
}

/// Close a call. A result without a known outcome says so, since it does not count as failed.
fn finish(
    origin: &Origin,
    call_id: &str,
    mut result: String,
    outcome: Outcome,
    transcript: &mut Transcript,
) {
    if outcome == Outcome::Unknown {
        if !result.is_empty() && !result.ends_with('\n') {
            result.push('\n');
        }
        result.push_str(UNKNOWN_OUTCOME);
        transcript.count(
            "unknown_outcomes",
            "tool result(s) for which Codex did not record success or failure",
        );
    }
    transcript.tool_result(origin, call_id, result, outcome == Outcome::Failed);
}

/// Text of a tool output and how the call ended.
fn tool_output(output: Option<&Value>, transcript: &mut Transcript) -> (String, Outcome) {
    match output {
        Some(Value::String(text)) => shell_output(text).unwrap_or_else(|| {
            let outcome = header_outcome(text);
            (text.clone(), outcome)
        }),
        Some(Value::Array(parts)) => {
            let text = output_parts(parts, transcript);
            let outcome = header_outcome(&text);
            (text, outcome)
        }
        Some(Value::Object(fields)) => {
            let text = match fields.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => output_parts(parts, transcript),
                _ => Value::Object(fields.clone()).to_string(),
            };
            let outcome = fields
                .get("success")
                .and_then(Value::as_bool)
                .map_or_else(|| header_outcome(&text), Outcome::of);
            (text, outcome)
        }
        Some(Value::Null) | None => (String::new(), Outcome::Unknown),
        Some(other) => (other.to_string(), Outcome::Unknown),
    }
}

/// Older versions wrap shell output as `{"output": …, "metadata": {"exit_code": …}}` in a string.
fn shell_output(text: &str) -> Option<(String, Outcome)> {
    let wrapped = text
        .starts_with('{')
        .then(|| serde_json::from_str::<Value>(text).ok())??;
    let output = wrapped.get("output")?.as_str()?;
    let exit_code = wrapped.pointer("/metadata/exit_code")?.as_i64()?;
    Some((output.to_owned(), Outcome::of(exit_code == 0)))
}

/// Read the exit code in the header that Codex writes above the output of a command.
///
/// Only the header counts: the command itself may print the same words.
pub fn header_outcome(text: &str) -> Outcome {
    const EXIT_CODES: [&str; 2] = ["Process exited with code ", "Exit code: "];
    const OTHER: [&str; 4] = [
        "Chunk ID: ",
        "Wall time: ",
        "Original token count: ",
        "Total output lines: ",
    ];
    for line in text.lines() {
        if let Some(code) = EXIT_CODES
            .iter()
            .find_map(|header| line.strip_prefix(header))
        {
            return code
                .trim()
                .parse::<i64>()
                .map_or(Outcome::Unknown, |code| Outcome::of(code == 0));
        }
        if !OTHER.iter().any(|header| line.starts_with(header)) {
            break;
        }
    }
    Outcome::Unknown
}

/// The outcome that the status of an item tells.
fn status_outcome(item: &Value) -> Outcome {
    match text_at(item, "/status") {
        Some("completed") => Outcome::Succeeded,
        Some("failed") => Outcome::Failed,
        _ => Outcome::Unknown,
    }
}

fn output_parts(parts: &[Value], transcript: &mut Transcript) -> String {
    let mut images = 0;
    let text = parts
        .iter()
        .map(|part| match item_kind(part) {
            "input_text" | "output_text" | "text" => part
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            "input_image" | "image" => {
                images += 1;
                IMAGE_PLACEHOLDER.to_owned()
            }
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    transcript.images(images);
    text
}

/// Close a call that the provider ran itself; the item holds its status but no result other than
/// an image.
fn hosted_result(
    item: &Value,
    call_id: &str,
    note: &str,
    origin: &Origin,
    transcript: &mut Transcript,
) {
    let status = text_at(item, "/status").unwrap_or_default();
    let result = format!("{status} {note}").trim().to_owned();
    finish(origin, call_id, result, status_outcome(item), transcript);
}

fn tool_name(item: &Value) -> &str {
    text_at(item, "/name").unwrap_or("unknown")
}

/// Arguments that are not JSON are wrapped, so that they stay readable as a call.
fn json_text(arguments: &str) -> String {
    if serde_json::from_str::<Value>(arguments).is_ok() {
        arguments.to_owned()
    } else {
        json!({ "input": arguments }).to_string()
    }
}

fn field_json(item: &Value, field: &str) -> String {
    item.get(field)
        .filter(|value| !value.is_null())
        .map_or_else(|| "{}".to_owned(), ToString::to_string)
}

fn content(item: &Value) -> impl Iterator<Item = &Value> {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn injected(transcript: &mut Transcript) {
    transcript.count(
        "injected_context",
        "text(s) that Codex added for the model left out",
    );
}

fn side_chain(transcript: &mut Transcript) {
    transcript.count("side_chains", "message(s) between agents left out");
}
