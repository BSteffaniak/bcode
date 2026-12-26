//! Translation between `OpenAI` chat completions and the Anthropic Messages API.

use std::collections::BTreeMap;

use brouter_api_models::{ChatCompletionRequest, ReasoningEffort};
use brouter_provider_models::RouteableModel;
use serde_json::{Map, Value, json};

use crate::answer::{
    Answer, AnswerDecoder, AnswerEvent, FinishReason, UpstreamFailure, usage_object,
};
use crate::chat_input::{self, Part, ResponseFormat, ToolChoice};

/// Output limit for the answer when neither the request nor the metadata of the
/// model has one. Anthropic requires one, and every model accepts this.
const FALLBACK_MAX_TOKENS: u32 = 4_096;
/// Smallest thinking budget that Anthropic accepts.
const MIN_THINKING_BUDGET: u32 = 1_024;

/// Builds the Messages API request, or says what cannot be translated.
pub fn request_body(
    model: &RouteableModel,
    request: &ChatCompletionRequest,
    stream: bool,
) -> Result<Value, String> {
    chat_input::reject_untranslatable_options(request)?;
    let tool_choice = chat_input::tool_choice(request)?;
    let limit = chat_input::output_limit(request)?
        .or_else(|| model.metadata.max_output_tokens.filter(|limit| *limit > 0));
    let desired_budget = request.reasoning_effort.and_then(desired_thinking_budget);
    let thinking_budget = desired_budget
        .filter(|_| allows_thinking(request, tool_choice))
        .and_then(|budget| fitting_thinking_budget(budget, limit));

    let mut body = Map::new();
    body.insert("model".to_string(), json!(model.upstream_model));
    body.insert(
        "max_tokens".to_string(),
        // The fallback does not depend on whether thinking is allowed just now.
        // Otherwise it would shrink in the middle of a tool loop.
        json!(limit.unwrap_or_else(|| FALLBACK_MAX_TOKENS + desired_budget.unwrap_or_default())),
    );
    if let Some(budget) = thinking_budget {
        body.insert(
            "thinking".to_string(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
    } else if let Some(temperature) = request.temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    // With thinking, Anthropic takes no temperature and only a high `top_p`.
    if let Some(top_p) = request
        .top_p
        .filter(|top_p| thinking_budget.is_none() || *top_p >= 0.95)
    {
        body.insert("top_p".to_string(), json!(top_p));
    }
    let stop_sequences = chat_input::stop_sequences(request)?;
    if !stop_sequences.is_empty() {
        body.insert("stop_sequences".to_string(), json!(stop_sequences));
    }
    if stream {
        body.insert("stream".to_string(), json!(true));
    }
    match chat_input::response_format(request)? {
        None => {}
        Some(ResponseFormat::JsonSchema(format)) => {
            body.insert(
                "output_config".to_string(),
                json!({"format": {"type": "json_schema", "schema": format["schema"]}}),
            );
        }
        Some(ResponseFormat::JsonObject) => {
            return Err(
                "it has no `json_object` response format; use `json_schema` instead".to_string(),
            );
        }
    }
    let tools = tools(request)?;
    if !tools.is_empty() {
        body.insert("tools".to_string(), Value::Array(tools));
        let parallel = chat_input::parallel_tool_calls(request)?;
        if let Some(choice) = tool_choice_body(tool_choice, parallel) {
            body.insert("tool_choice".to_string(), choice);
        }
    }
    let system = blocks(chat_input::instructions(request)?.concat())?;
    if !system.is_empty() {
        body.insert("system".to_string(), Value::Array(system));
    }
    body.insert("messages".to_string(), Value::Array(messages(request)?));
    Ok(Value::Object(body))
}

/// Anthropic refuses thinking together with a forced tool, and when it goes on
/// after a tool call whose own thinking blocks are missing. The `OpenAI` format
/// has no place for those blocks, so they always are.
fn allows_thinking(request: &ChatCompletionRequest, choice: Option<ToolChoice<'_>>) -> bool {
    let continues_tool_call = request
        .messages
        .iter()
        .rev()
        .take_while(|message| message.role != "user")
        .any(|message| message.role == "tool" || message.tool_calls.is_some());
    !continues_tool_call && !matches!(choice, Some(ToolChoice::Required | ToolChoice::Function(_)))
}

const fn desired_thinking_budget(effort: ReasoningEffort) -> Option<u32> {
    match effort {
        ReasoningEffort::None => None,
        ReasoningEffort::Minimal => Some(1_024),
        ReasoningEffort::Low => Some(2_048),
        ReasoningEffort::Medium => Some(4_096),
        ReasoningEffort::High => Some(8_192),
        ReasoningEffort::Max => Some(16_384),
    }
}

/// Fits a thinking budget into an output limit. At least half of the limit stays
/// for the answer; a limit too small for that turns thinking off.
fn fitting_thinking_budget(desired: u32, limit: Option<u32>) -> Option<u32> {
    let budget = limit.map_or(desired, |limit| desired.min(limit / 2));
    (budget >= MIN_THINKING_BUDGET).then_some(budget)
}

fn tools(request: &ChatCompletionRequest) -> Result<Vec<Value>, String> {
    Ok(chat_input::tools(request)?
        .into_iter()
        .map(|tool| {
            let mut body = json!({
                "name": tool.name,
                "input_schema": tool
                    .parameters
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            });
            if let Some(description) = tool.description {
                body["description"] = json!(description);
            }
            if tool.strict == Some(true) {
                body["strict"] = json!(true);
            }
            with_cache_control(body, tool.cache_control)
        })
        .collect())
}

fn tool_choice_body(choice: Option<ToolChoice<'_>>, parallel: Option<bool>) -> Option<Value> {
    let one_at_a_time = parallel == Some(false);
    let mut body = match choice {
        None if one_at_a_time => json!({"type": "auto"}),
        None => return None,
        Some(ToolChoice::Auto) => json!({"type": "auto"}),
        Some(ToolChoice::None) => return Some(json!({"type": "none"})),
        Some(ToolChoice::Required) => json!({"type": "any"}),
        Some(ToolChoice::Function(name)) => json!({"type": "tool", "name": name}),
    };
    if one_at_a_time {
        body["disable_parallel_tool_use"] = json!(true);
    }
    Some(body)
}

/// Translates the conversation. Neighboring messages of one side are joined,
/// because Anthropic wants all results of parallel calls in one message.
fn messages(request: &ChatCompletionRequest) -> Result<Vec<Value>, String> {
    let mut turns = Vec::<(&str, Vec<Value>)>::new();
    for message in &request.messages {
        if chat_input::is_instruction(message) {
            continue;
        }
        let (role, blocks) = match message.role.as_str() {
            "user" => (
                "user",
                blocks(chat_input::content_parts(&message.content)?)?,
            ),
            "assistant" => {
                let mut blocks = blocks(chat_input::assistant_parts(message)?)?;
                for call in chat_input::tool_calls(message)? {
                    let input = serde_json::from_str::<Value>(call.arguments)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or_else(|| {
                            format!(
                                "the arguments of tool call `{}` are not a JSON object",
                                call.id
                            )
                        })?;
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                ("assistant", blocks)
            }
            "tool" => {
                let mut result = json!({
                    "type": "tool_result",
                    "tool_use_id": chat_input::tool_result_id(message)?,
                });
                let content = blocks(chat_input::content_parts(&message.content)?)?;
                if !content.is_empty() {
                    result["content"] = Value::Array(content);
                }
                ("user", vec![result])
            }
            role => return Err(chat_input::unsupported_role(role)),
        };
        if blocks.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((last_role, last)) if *last_role == role => last.extend(blocks),
            _ => turns.push((role, blocks)),
        }
    }
    if turns.is_empty() {
        return Err("it needs at least one user message with content".to_string());
    }
    Ok(turns
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect())
}

fn blocks(parts: Vec<Part<'_>>) -> Result<Vec<Value>, String> {
    parts
        .into_iter()
        .map(|part| match part {
            Part::Text {
                text,
                cache_control,
            } => Ok(with_cache_control(
                json!({"type": "text", "text": text}),
                cache_control,
            )),
            Part::Image {
                url, cache_control, ..
            } => Ok(with_cache_control(
                json!({"type": "image", "source": image_source(url)?}),
                cache_control,
            )),
            Part::AnthropicBlock(block) => Ok(block.clone()),
        })
        .collect()
}

fn with_cache_control(mut block: Value, cache_control: Option<&Value>) -> Value {
    if let Some(cache_control) = cache_control {
        block["cache_control"] = cache_control.clone();
    }
    block
}

fn image_source(url: &str) -> Result<Value, String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return Ok(json!({"type": "url", "url": url}));
    }
    let (media_type, data) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .ok_or_else(|| "an image needs an HTTP URL or a base64 `data:` URL".to_string())?;
    let media_type = match media_type {
        "image/jpg" => "image/jpeg",
        "image/jpeg" | "image/png" | "image/gif" | "image/webp" => media_type,
        _ => return Err(format!("it does not support images of type `{media_type}`")),
    };
    Ok(json!({"type": "base64", "media_type": media_type, "data": data}))
}

/// Converts a complete Messages API response, or returns `None` if it is none.
pub fn response_to_openai(response: &Value, model: &str) -> Option<Value> {
    let content = response.get("content")?.as_array()?;
    let stop_reason = response.get("stop_reason")?.as_str()?;
    let mut answer = Answer::default();
    if let Some(id) = response.get("id").and_then(Value::as_str) {
        answer.add(AnswerEvent::Started { id: id.to_string() });
    }
    let mut calls = 0;
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => answer.add(AnswerEvent::Text(text_field(block, "text"))),
            Some("tool_use") => {
                answer.add(tool_call(block));
                answer.add(AnswerEvent::ToolArguments {
                    index: calls,
                    text: input_text(block),
                });
                calls += 1;
            }
            _ => {}
        }
    }
    if let Some(refusal) = refusal(stop_reason, response) {
        answer.add(refusal);
    }
    answer.add(AnswerEvent::Finished {
        reason: finish_reason(stop_reason),
        usage: response
            .get("usage")
            .and_then(Value::as_object)
            .and_then(usage),
    });
    Some(answer.into_completion(model))
}

fn finish_reason(stop_reason: &str) -> FinishReason {
    match stop_reason {
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "tool_use" => FinishReason::ToolCalls,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

/// Returns the explanation of a refusal, which comes beside the stop reason.
fn refusal(stop_reason: &str, holder: &Value) -> Option<AnswerEvent> {
    if stop_reason != "refusal" {
        return None;
    }
    holder
        .get("stop_details")?
        .get("explanation")?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(|text| AnswerEvent::Refusal(text.to_string()))
}

/// Anthropic counts input read from or written to its cache separately.
fn usage(usage: &Map<String, Value>) -> Option<Value> {
    let field = |name: &str| usage.get(name).and_then(Value::as_u64);
    let input = field("input_tokens")?;
    let cached = field("cache_read_input_tokens");
    let prompt = input
        .saturating_add(cached.unwrap_or_default())
        .saturating_add(field("cache_creation_input_tokens").unwrap_or_default());
    let output = field("output_tokens").unwrap_or_default();
    Some(usage_object(prompt, output, cached, None))
}

fn text_field(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn tool_call(block: &Value) -> AnswerEvent {
    AnswerEvent::ToolCall {
        id: text_field(block, "id"),
        name: text_field(block, "name"),
    }
}

fn input_text(block: &Value) -> String {
    block
        .get("input")
        .filter(|input| !input.is_null())
        .map_or_else(|| "{}".to_string(), Value::to_string)
}

/// Tool call whose content block is still open.
#[derive(Debug)]
struct OpenToolCall {
    index: usize,
    /// Input from the start of the block, used if no other follows.
    initial_input: String,
    has_arguments: bool,
}

/// Decodes the events of a streamed Messages API response.
#[derive(Debug, Default)]
pub struct Decoder {
    calls: usize,
    open_calls: BTreeMap<u64, OpenToolCall>,
    stop_reason: Option<String>,
    usage: Map<String, Value>,
}

impl Decoder {
    fn merge_usage(&mut self, usage: Option<&Value>) {
        for (name, value) in usage.and_then(Value::as_object).into_iter().flatten() {
            if !value.is_null() {
                self.usage.insert(name.clone(), value.clone());
            }
        }
    }

    fn block_start(&mut self, block_index: u64, event: &Value) -> Vec<AnswerEvent> {
        let Some(block) = event.get("content_block") else {
            return Vec::new();
        };
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text_event(block, "text"),
            Some("tool_use") => {
                self.open_calls.insert(
                    block_index,
                    OpenToolCall {
                        index: self.calls,
                        initial_input: input_text(block),
                        has_arguments: false,
                    },
                );
                self.calls += 1;
                vec![tool_call(block)]
            }
            _ => Vec::new(),
        }
    }

    fn block_delta(&mut self, block_index: u64, event: &Value) -> Vec<AnswerEvent> {
        let Some(delta) = event.get("delta") else {
            return Vec::new();
        };
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => text_event(delta, "text"),
            Some("input_json_delta") => {
                let text = text_field(delta, "partial_json");
                match self.open_calls.get_mut(&block_index) {
                    Some(call) if !text.is_empty() => {
                        call.has_arguments = true;
                        vec![AnswerEvent::ToolArguments {
                            index: call.index,
                            text,
                        }]
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn message_stop(&self) -> AnswerEvent {
        self.stop_reason.as_deref().map_or_else(
            || {
                AnswerEvent::Failed(UpstreamFailure {
                    error_type: "upstream_error".to_string(),
                    message: "the upstream ended the answer without a stop reason".to_string(),
                })
            },
            |reason| AnswerEvent::Finished {
                reason: finish_reason(reason),
                usage: usage(&self.usage),
            },
        )
    }
}

fn text_event(holder: &Value, name: &str) -> Vec<AnswerEvent> {
    let text = text_field(holder, name);
    if text.is_empty() {
        Vec::new()
    } else {
        vec![AnswerEvent::Text(text)]
    }
}

impl AnswerDecoder for Decoder {
    fn usage(&self) -> Option<Value> {
        usage(&self.usage)
    }

    fn decode(&mut self, data: &str) -> Vec<AnswerEvent> {
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return vec![AnswerEvent::Failed(UpstreamFailure::unreadable_event())];
        };
        let block_index = event
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                let message = event.get("message");
                self.merge_usage(message.and_then(|message| message.get("usage")));
                message
                    .and_then(|message| message.get("id"))
                    .and_then(Value::as_str)
                    .map(|id| AnswerEvent::Started { id: id.to_string() })
                    .into_iter()
                    .collect()
            }
            Some("content_block_start") => self.block_start(block_index, &event),
            Some("content_block_delta") => self.block_delta(block_index, &event),
            Some("content_block_stop") => self
                .open_calls
                .remove(&block_index)
                .filter(|call| !call.has_arguments)
                .map(|call| AnswerEvent::ToolArguments {
                    index: call.index,
                    text: call.initial_input,
                })
                .into_iter()
                .collect(),
            Some("message_delta") => {
                self.merge_usage(event.get("usage"));
                let Some(delta) = event.get("delta") else {
                    return Vec::new();
                };
                let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) else {
                    return Vec::new();
                };
                self.stop_reason = Some(reason.to_string());
                refusal(reason, delta).into_iter().collect()
            }
            Some("message_stop") => vec![self.message_stop()],
            Some("error") => vec![AnswerEvent::Failed(UpstreamFailure::from_error(
                event.get("error"),
            ))],
            _ => Vec::new(),
        }
    }
}
