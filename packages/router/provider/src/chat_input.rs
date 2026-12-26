//! Reading of `OpenAI` chat requests for routes that rebuild them.
//!
//! What is known to change the answer and no such route can translate is an error
//! here, so that it is not lost in silence. Unknown fields are ignored. Error
//! texts complete the sentence "the provider cannot serve this request: ...".

use brouter_api_models::{ChatCompletionRequest, ChatMessage, MessageContent};
use brouter_config_models::ProviderConfig;
use serde_json::Value;

/// Piece of message content that a route has to translate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part<'a> {
    Text {
        text: &'a str,
        /// Prompt cache marker, an extension some clients send to Anthropic.
        cache_control: Option<&'a Value>,
    },
    Image {
        url: &'a str,
        detail: Option<&'a str>,
        cache_control: Option<&'a Value>,
    },
    /// Image or document block in Anthropic's own format, an extension like
    /// `cache_control`.
    AnthropicBlock(&'a Value),
}

/// Function call in the history of a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolCall<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub arguments: &'a str,
}

/// Function a model may call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool<'a> {
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub parameters: Option<&'a Value>,
    pub strict: Option<bool>,
    pub cache_control: Option<&'a Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice<'a> {
    Auto,
    None,
    Required,
    Function(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseFormat<'a> {
    JsonObject,
    /// The `json_schema` object with its `name`, `schema` and `strict`.
    JsonSchema(&'a Value),
}

/// Removes the fields that the configuration says not to send.
pub fn without_omitted_fields(
    provider: &ProviderConfig,
    request: &ChatCompletionRequest,
) -> ChatCompletionRequest {
    let mut request = request.clone();
    for field in provider.effective_omit_request_fields() {
        match field.as_str() {
            "temperature" => request.temperature = None,
            "top_p" => request.top_p = None,
            "max_tokens" => request.max_tokens = None,
            "reasoning_effort" => request.reasoning_effort = None,
            "tools" => request.tools = None,
            "tool_choice" => request.tool_choice = None,
            "response_format" => request.response_format = None,
            "metadata" => request.metadata = None,
            field => {
                request.extra.remove(field);
            }
        }
    }
    request
}

/// Rejects options that change the answer and that no rebuilding route has.
pub fn reject_untranslatable_options(request: &ChatCompletionRequest) -> Result<(), String> {
    for (name, value) in &request.extra {
        let is_default = match name.as_str() {
            "n" => value.as_u64() == Some(1),
            "logprobs" => value == &Value::Bool(false),
            "top_logprobs" | "frequency_penalty" | "presence_penalty" => {
                value.as_f64() == Some(0.0)
            }
            "logit_bias" => value.as_object().is_some_and(serde_json::Map::is_empty),
            "modalities" => value
                .as_array()
                .is_some_and(|values| values.iter().all(|value| value == "text")),
            "functions" | "function_call" | "audio" | "web_search_options" => false,
            _ => true,
        };
        if !is_default && !value.is_null() {
            return Err(format!("it does not support `{name}`"));
        }
    }
    Ok(())
}

/// Returns the output limit, given by its current or its older name.
pub fn output_limit(request: &ChatCompletionRequest) -> Result<Option<u32>, String> {
    let is_limit = |value: &Value| {
        value
            .as_u64()
            .is_some_and(|limit| u32::try_from(limit).is_ok())
    };
    if option(request, "max_completion_tokens").is_some_and(|value| !is_limit(value)) {
        return Err("`max_completion_tokens` must be a whole number".to_string());
    }
    Ok(request.output_token_limit())
}

/// Returns the texts that end the output.
pub fn stop_sequences(request: &ChatCompletionRequest) -> Result<Vec<&str>, String> {
    let invalid = || "`stop` must be a string or an array of strings".to_string();
    match option(request, "stop") {
        None => Ok(Vec::new()),
        Some(Value::String(stop)) => Ok(vec![stop]),
        Some(Value::Array(stops)) => stops
            .iter()
            .map(|stop| stop.as_str().ok_or_else(invalid))
            .collect(),
        Some(_) => Err(invalid()),
    }
}

/// Returns whether the model may call several tools at once, if stated.
pub fn parallel_tool_calls(request: &ChatCompletionRequest) -> Result<Option<bool>, String> {
    option(request, "parallel_tool_calls")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| "`parallel_tool_calls` must be a boolean".to_string())
        })
        .transpose()
}

fn option<'a>(request: &'a ChatCompletionRequest, name: &str) -> Option<&'a Value> {
    request.extra.get(name).filter(|value| !value.is_null())
}

pub fn is_instruction(message: &ChatMessage) -> bool {
    matches!(message.role.as_str(), "system" | "developer")
}

/// Returns the text parts of each system and developer message, in their order.
pub fn instructions(request: &ChatCompletionRequest) -> Result<Vec<Vec<Part<'_>>>, String> {
    let mut instructions = Vec::new();
    for message in request
        .messages
        .iter()
        .filter(|message| is_instruction(message))
    {
        let parts = content_parts(&message.content)?;
        if parts.iter().any(|part| !matches!(part, Part::Text { .. })) {
            return Err(format!("`{}` messages may contain only text", message.role));
        }
        if !parts.is_empty() {
            instructions.push(parts);
        }
    }
    Ok(instructions)
}

/// Returns the content of a message without blank texts, which say nothing and
/// which Anthropic refuses.
pub fn content_parts(content: &MessageContent) -> Result<Vec<Part<'_>>, String> {
    let parts = match content {
        MessageContent::Null => Vec::new(),
        MessageContent::Text(text) => vec![Part::Text {
            text,
            cache_control: None,
        }],
        MessageContent::Parts(parts) => parts.iter().map(content_part).collect::<Result<_, _>>()?,
    };
    Ok(parts
        .into_iter()
        .filter(|part| !matches!(part, Part::Text { text, .. } if text.trim().is_empty()))
        .collect())
}

fn content_part(part: &Value) -> Result<Part<'_>, String> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
    let cache_control = part.get("cache_control").filter(|value| !value.is_null());
    match kind {
        "text" | "refusal" => part
            .get(kind)
            .and_then(Value::as_str)
            .map(|text| Part::Text {
                text,
                cache_control,
            })
            .ok_or_else(|| format!("a `{kind}` content part has no text")),
        "image_url" => {
            let image = part.get("image_url");
            image
                .and_then(|image| image.get("url").or(Some(image)))
                .and_then(Value::as_str)
                .map(|url| Part::Image {
                    url,
                    detail: image
                        .and_then(|image| image.get("detail"))
                        .and_then(Value::as_str),
                    cache_control,
                })
                .ok_or_else(|| "an `image_url` content part has no URL".to_string())
        }
        "image" | "document" if part.get("source").is_some() => Ok(Part::AnthropicBlock(part)),
        kind => Err(format!(
            "it does not support content parts of type `{kind}`"
        )),
    }
}

/// Returns the content of an assistant message, with a refusal as text.
pub fn assistant_parts(message: &ChatMessage) -> Result<Vec<Part<'_>>, String> {
    for name in ["function_call", "audio"] {
        if message
            .extra
            .get(name)
            .is_some_and(|value| !value.is_null())
        {
            return Err(format!("it does not support `{name}` in messages"));
        }
    }
    let mut parts = content_parts(&message.content)?;
    if parts.iter().any(|part| !matches!(part, Part::Text { .. })) {
        return Err("it supports only text in assistant messages".to_string());
    }
    if let Some(text) = message
        .extra
        .get("refusal")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        parts.push(Part::Text {
            text,
            cache_control: None,
        });
    }
    Ok(parts)
}

pub fn tool_calls(message: &ChatMessage) -> Result<Vec<ToolCall<'_>>, String> {
    message
        .tool_calls
        .iter()
        .flatten()
        .map(|call| {
            let function = call.get("function");
            let name = function
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str);
            let id = call.get("id").and_then(Value::as_str);
            let arguments = function
                .and_then(|function| function.get("arguments"))
                .and_then(Value::as_str);
            match (id, name) {
                (Some(id), Some(name)) => Ok(ToolCall {
                    id,
                    name,
                    arguments: arguments
                        .filter(|arguments| !arguments.trim().is_empty())
                        .unwrap_or("{}"),
                }),
                _ => Err("a tool call needs an `id` and a function `name`".to_string()),
            }
        })
        .collect()
}

/// Returns the id of the call that a `tool` message answers.
pub fn tool_result_id(message: &ChatMessage) -> Result<&str, String> {
    message
        .tool_call_id
        .as_deref()
        .ok_or_else(|| "a `tool` message needs a `tool_call_id`".to_string())
}

pub fn unsupported_role(role: &str) -> String {
    format!("it does not support messages with role `{role}`")
}

pub fn tools(request: &ChatCompletionRequest) -> Result<Vec<Tool<'_>>, String> {
    request
        .tools
        .iter()
        .flatten()
        .map(|tool| {
            let function = match tool.get("type").and_then(Value::as_str) {
                Some("function") | None => tool.get("function"),
                Some(kind) => return Err(format!("it does not support tools of type `{kind}`")),
            };
            let name = function
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .ok_or_else(|| "a tool needs a function `name`".to_string())?;
            let field = |name: &str| {
                function
                    .and_then(|function| function.get(name))
                    .filter(|value| !value.is_null())
            };
            Ok(Tool {
                name,
                description: field("description").and_then(Value::as_str),
                parameters: field("parameters"),
                strict: field("strict").and_then(Value::as_bool),
                cache_control: tool.get("cache_control").or_else(|| field("cache_control")),
            })
        })
        .collect()
}

pub fn tool_choice(request: &ChatCompletionRequest) -> Result<Option<ToolChoice<'_>>, String> {
    let Some(choice) = request
        .tool_choice
        .as_ref()
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let choice = match choice.as_str() {
        Some("auto") => ToolChoice::Auto,
        Some("none") => ToolChoice::None,
        Some("required") => ToolChoice::Required,
        _ => choice
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .map(ToolChoice::Function)
            .ok_or_else(|| format!("it does not support the `tool_choice` {choice}"))?,
    };
    let has_tool = match choice {
        ToolChoice::Auto | ToolChoice::None => true,
        ToolChoice::Required => request.tools.iter().flatten().next().is_some(),
        ToolChoice::Function(name) => tools(request)?.iter().any(|tool| tool.name == name),
    };
    if !has_tool {
        return Err("`tool_choice` asks for a tool that is not in `tools`".to_string());
    }
    Ok(Some(choice))
}

pub fn response_format(
    request: &ChatCompletionRequest,
) -> Result<Option<ResponseFormat<'_>>, String> {
    let Some(format) = request
        .response_format
        .as_ref()
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    match format.get("type").and_then(Value::as_str) {
        Some("text") => Ok(None),
        Some("json_object") => Ok(Some(ResponseFormat::JsonObject)),
        Some("json_schema") => format
            .get("json_schema")
            .filter(|schema| schema.get("schema").is_some_and(Value::is_object))
            .map(|schema| Some(ResponseFormat::JsonSchema(schema)))
            .ok_or_else(|| "a `json_schema` response format needs a `schema`".to_string()),
        _ => Err(format!(
            "it does not support the `response_format` {format}"
        )),
    }
}
