//! Version-one normalized model-host operations for admitted integration plugins.
//!
//! These requests never select credentials, provider settings, model profiles, or URLs.
//! The host binds those from admission configuration and binds caller identity from its bridge.
//!
//! The contract (`model-host/v1`, [`contract`]) is declared in `bpdl/model-host.bpdl`. The host
//! serves it over the tool-invocation bridge, so a call carries the JSON of the generated
//! request frame ([`bridge_call`]) and the host reads it back with the public-content checks
//! the generated types cannot express ([`decode_start_turn`], [`decode_start_structured_turn`]).
use serde::Deserialize;

/// The model-host contract generated from `bpdl/model-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/model_host.rs"));
}

/// The endpoint trait the generated client's endpoints implement.
#[cfg(not(target_arch = "wasm32"))]
pub use bmux_plugin_sdk::TypedServiceEndpoint;
/// Interface identity, operations and endpoints of `model-host/v1`.
pub use bpdl::model_host as contract;
pub use bpdl::model_host::{
    ModelHostAck, PollRequest, PollResponse, RecoveryIdentity, RecoveryIdentityParts,
    SequencedEvent, StartRequest, StartResponse, StructuredStartRequest, TurnRequest,
};

/// The bridge operation and payload of a call to `E`: its operation name and the JSON of its
/// generated request frame.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded as JSON.
#[cfg(not(target_arch = "wasm32"))]
pub fn bridge_call<E: TypedServiceEndpoint>(
    request: &E::Request,
) -> Result<(String, serde_json::Value), serde_json::Error> {
    Ok((
        E::OPERATION.as_str().to_owned(),
        serde_json::to_value(request)?,
    ))
}

/// The request a generated frame (`{"request": ...}`) carries, refusing anything else in it.
fn frame_request(payload: serde_json::Value) -> Result<serde_json::Value, &'static str> {
    let serde_json::Value::Object(mut frame) = payload else {
        return Err("invalid_request");
    };
    let request = frame.remove("request").ok_or("invalid_request")?;
    if !frame.is_empty() {
        return Err("invalid_request");
    }
    Ok(request)
}

/// Read a `start-turn` call's payload (its generated request frame), refusing unknown fields
/// nested in messages, tools and the tool policy, and unbounded lists, before decoding.
///
/// # Errors
///
/// Returns the refusal's stable code: `invalid_request` for a frame or request the contract
/// does not describe, or the public-content check that failed.
pub fn decode_start_turn(payload: serde_json::Value) -> Result<StartRequest, &'static str> {
    let request = frame_request(payload)?;
    check_message_wire(request.get("messages").ok_or("invalid_messages")?)?;
    if let Some(tools) = request.get("tools") {
        check_tools_wire(tools)?;
    }
    if let Some(policy) = request.get("tool_call_policy") {
        check_tool_policy_wire(policy)?;
    }
    serde_json::from_value(request).map_err(|_| "invalid_request")
}

/// Read a `start-structured-turn` call's payload (its generated request frame), admitting only
/// text and image blocks without provider extensions or image paths.
///
/// Roles, image types and bounds are left to [`StructuredStartRequest::validate_public`].
///
/// # Errors
///
/// Returns the refusal's stable code: the public-content check that failed, or
/// `unsupported_wire_shape` for a frame or request the contract does not describe.
pub fn decode_start_structured_turn(
    payload: serde_json::Value,
) -> Result<StructuredStartRequest, &'static str> {
    let request = frame_request(payload).map_err(|_| "unsupported_wire_shape")?;
    check_structured_messages(request.get("messages").ok_or("invalid_messages")?)?;
    serde_json::from_value(request).map_err(|_| "unsupported_wire_shape")
}

fn check_structured_messages(value: &serde_json::Value) -> Result<(), &'static str> {
    let messages = value.as_array().ok_or("invalid_messages")?;
    for message in messages {
        fields(message, &["role", "content"])?;
        let blocks = message
            .get("content")
            .and_then(serde_json::Value::as_array)
            .ok_or("invalid_content")?;
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => fields(block, &["type", "text"])?,
                Some("image") => {
                    fields(block, &["type", "image"])?;
                    let image = block.get("image").ok_or("invalid_image")?;
                    fields(image, &["mime_type", "data_base64", "metadata"])?;
                    if let Some(metadata) = image.get("metadata") {
                        fields(metadata, &["width", "height", "byte_len", "source_path"])?;
                        if metadata
                            .get("source_path")
                            .is_some_and(|value| !value.is_null())
                        {
                            return Err("image_path_not_admitted");
                        }
                    }
                }
                _ => return Err("unsupported_public_content"),
            }
        }
    }
    Ok(())
}

impl StructuredStartRequest {
    /// Validate portable content without admitting provider extensions or tool execution.
    ///
    /// # Errors
    /// Rejects no or more than 128 messages, empty messages or ones with more than 256 blocks,
    /// more than 900,000 encoded bytes, tool-role messages, content other than text and
    /// non-empty PNG, JPEG or WebP user images, image metadata paths, output names that are not
    /// 1–128 ASCII letters, digits, `_` or `-`, and schemas that are not objects or break the
    /// schema rules of [`StartRequest::validate_public`].
    pub fn validate_public(&self) -> Result<(), &'static str> {
        if self.messages.is_empty()
            || self.messages.len() > 128
            || serde_json::to_vec(self)
                .map_err(|_| "invalid_request")?
                .len()
                > 900_000
            || !valid_name(&self.output.name)
            || !self.output.schema.is_object()
        {
            return Err("request_bounds_exceeded");
        }
        validate_schema_tree(&self.output.schema)?;
        for message in &self.messages {
            if message.role == crate::MessageRole::Tool
                || message.content.is_empty()
                || message.content.len() > 256
            {
                return Err("invalid_message");
            }
            for block in &message.content {
                match block {
                    crate::ContentBlock::Text { .. } => {}
                    crate::ContentBlock::Image { image }
                        if message.role == crate::MessageRole::User
                            && matches!(
                                image.mime_type.as_str(),
                                "image/png" | "image/jpeg" | "image/webp"
                            )
                            && !image.data_base64.is_empty()
                            && image.metadata.source_path.is_none() => {}
                    _ => return Err("unsupported_public_content"),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod structured_tests {
    use super::*;
    fn request() -> StructuredStartRequest {
        StructuredStartRequest {
            scope_id: "scope".into(),
            expires_at: 200,
            request_id: "request".into(),
            messages: vec![crate::ModelMessage {
                role: crate::MessageRole::User,
                content: vec![crate::ContentBlock::Image {
                    image: crate::ImageContent {
                        mime_type: "image/png".into(),
                        data_base64: "aW1hZ2U=".into(),
                        metadata: crate::ImageMetadata::default(),
                    },
                }],
            }],
            output: crate::StructuredOutputRequest {
                name: "recap".into(),
                schema: serde_json::json!({"type":"object"}),
                strict: true,
            },
            max_output_tokens: Some(1024),
        }
    }
    #[test]
    fn structured_images_round_trip_but_legacy_and_private_content_fail() {
        let input = request();
        assert!(input.validate_public().is_ok());
        let encoded = serde_json::to_value(&input).unwrap();
        let frame = |request: &serde_json::Value| serde_json::json!({ "request": request });
        assert_eq!(
            decode_start_structured_turn(frame(&encoded)).unwrap(),
            input
        );
        let mut private = encoded.clone();
        private["messages"][0]["content"][0]["image"]["provider_token"] = "secret".into();
        assert!(decode_start_structured_turn(frame(&private)).is_err());
        let mut path = encoded.clone();
        path["messages"][0]["content"][0]["image"]["metadata"]["source_path"] = "/etc/x".into();
        assert_eq!(
            decode_start_structured_turn(frame(&path)),
            Err("image_path_not_admitted")
        );
        let mut legacy = encoded;
        let object = legacy.as_object_mut().unwrap();
        object.remove("output");
        object.insert("tools".into(), serde_json::json!([]));
        assert!(decode_start_turn(frame(&legacy)).is_err());
    }
    #[test]
    fn structured_requests_reject_external_schema_svg_and_oversized_images() {
        let mut input = request();
        input.output.schema = serde_json::json!({"$ref":"https://example.com/schema"});
        assert!(input.validate_public().is_err());
        input = request();
        if let crate::ContentBlock::Image { image } = &mut input.messages[0].content[0] {
            image.mime_type = "image/svg+xml".into();
        }
        assert!(input.validate_public().is_err());
        input = request();
        if let crate::ContentBlock::Image { image } = &mut input.messages[0].content[0] {
            image.data_base64 = "a".repeat(900_001);
        }
        assert!(input.validate_public().is_err());
    }
}

/// Decode normalized messages without silently ignoring continuation/private fields.
///
/// # Errors
/// Rejects unknown message/content fields, unsupported content, non-text tool-result content,
/// more than 128 messages, and more than 256 blocks in a message or tool result.
pub fn deserialize_public_messages<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::ModelMessage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    check_message_wire(&value).map_err(D::Error::custom)?;
    serde_json::from_value(value).map_err(D::Error::custom)
}

/// Decode tool definitions while rejecting extra provider-owned fields.
///
/// # Errors
/// Rejects unknown fields, invalid definitions, or more than 128 tools.
pub fn deserialize_public_tools<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::ToolDefinition>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    check_tools_wire(&value).map_err(D::Error::custom)?;
    serde_json::from_value(value).map_err(D::Error::custom)
}

fn check_tools_wire(value: &serde_json::Value) -> Result<(), &'static str> {
    let tools = value.as_array().ok_or("invalid_tools")?;
    if tools.len() > 128 {
        return Err("tool_bounds_exceeded");
    }
    for tool in tools {
        fields(tool, &["name", "description", "input_schema"])?;
    }
    Ok(())
}

/// Decode normalized tool policy without ignoring provider-private fields.
///
/// # Errors
/// Rejects unknown fields or unrecognized tool selection policy.
pub fn deserialize_public_tool_policy<'de, D>(
    deserializer: D,
) -> Result<crate::ToolCallRequestPolicy, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = serde_json::Value::deserialize(deserializer)?;
    check_tool_policy_wire(&value).map_err(D::Error::custom)?;
    serde_json::from_value(value).map_err(D::Error::custom)
}

fn check_tool_policy_wire(value: &serde_json::Value) -> Result<(), &'static str> {
    fields(value, &["parallel", "choice"])?;
    if let Some(choice) = value.get("choice") {
        let allowed = if choice.get("mode").and_then(serde_json::Value::as_str) == Some("tool") {
            &["mode", "name"][..]
        } else {
            &["mode"][..]
        };
        fields(choice, allowed)?;
    }
    Ok(())
}

fn fields(value: &serde_json::Value, allowed: &[&str]) -> Result<(), &'static str> {
    let object = value.as_object().ok_or("invalid_public_content")?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("unknown_public_content_field");
    }
    Ok(())
}

fn check_message_wire(value: &serde_json::Value) -> Result<(), &'static str> {
    let messages = value.as_array().ok_or("invalid_messages")?;
    if messages.len() > 128 {
        return Err("message_bounds_exceeded");
    }
    for message in messages {
        fields(message, &["role", "content"])?;
        let blocks = message
            .get("content")
            .and_then(serde_json::Value::as_array)
            .ok_or("invalid_content")?;
        if blocks.len() > 256 {
            return Err("content_bounds_exceeded");
        }
        for block in blocks {
            check_block_wire(block)?;
        }
    }
    Ok(())
}

fn check_block_wire(block: &serde_json::Value) -> Result<(), &'static str> {
    match block.get("type").and_then(serde_json::Value::as_str) {
        Some("text") => fields(block, &["type", "text"]),
        Some("tool_call") => {
            fields(block, &["type", "call"])?;
            fields(
                block.get("call").ok_or("invalid_call")?,
                &["id", "name", "arguments"],
            )
        }
        Some("tool_result") => {
            fields(block, &["type", "result"])?;
            let result = block.get("result").ok_or("invalid_result")?;
            fields(result, &["call_id", "output", "is_error", "content"])?;
            if let Some(contents) = result.get("content") {
                let contents = contents.as_array().ok_or("invalid_result")?;
                if contents.len() > 256 {
                    return Err("content_bounds_exceeded");
                }
                for content in contents {
                    fields(content, &["type", "text"])?;
                    if content.get("type").and_then(serde_json::Value::as_str) != Some("text") {
                        return Err("unsupported_result_content");
                    }
                }
            }
            Ok(())
        }
        _ => Err("unsupported_public_content"),
    }
}

impl StartRequest {
    /// Validate bounded public content before reserving or dispatching a turn.
    ///
    /// # Errors
    /// Rejects empty requests or messages, private extensions, images, invalid tool definitions,
    /// calls, choices or relationships (including calls without results), duplicate tool names,
    /// more than 128 messages or tools, more than 256 blocks in a message, and more than 196,608
    /// encoded bytes.
    ///
    /// Tool names are 1–128 ASCII letters, digits, `_` or `-`; descriptions are at most 8,192
    /// bytes; input schemas declare type `object` and encode to at most 32,768 bytes. Call ids
    /// are 1–256 bytes without control characters. Schema rules: `$ref` only into `#/$defs/` or
    /// `#/definitions/`; no `$id`, `$dynamicRef` or `$recursiveRef`; only a draft-07, 2019-09 or
    /// 2020-12 `$schema`; at most 4,096 values, nested at most 32 deep.
    pub fn validate_public(&self) -> Result<(), &'static str> {
        use crate::{ContentBlock, MessageRole, ToolChoice, ToolResultContent};
        use std::collections::{BTreeMap, BTreeSet};
        if self.messages.is_empty()
            || self.messages.len() > 128
            || self.tools.len() > 128
            || serde_json::to_vec(self)
                .map_err(|_| "invalid_request")?
                .len()
                > 196_608
        {
            return Err("request_bounds_exceeded");
        }
        let mut names = BTreeSet::new();
        for tool in &self.tools {
            if !valid_name(&tool.name)
                || !names.insert(tool.name.as_str())
                || tool.description.len() > 8192
                || !tool.input_schema.is_object()
                || tool
                    .input_schema
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    != Some("object")
                || serde_json::to_vec(&tool.input_schema)
                    .map_err(|_| "invalid_schema")?
                    .len()
                    > 32_768
            {
                return Err("invalid_tool_definition");
            }
            validate_schema_tree(&tool.input_schema)?;
        }
        match &self.tool_call_policy.choice {
            ToolChoice::Tool { name } if !names.contains(name.as_str()) => {
                return Err("unknown_selected_tool");
            }
            ToolChoice::Required if self.tools.is_empty() => return Err("tools_required"),
            _ => {}
        }
        if self.tools.is_empty()
            && (self.tool_schema_mode.is_some() || self.tool_call_policy.parallel == Some(true))
        {
            return Err("tools_required");
        }
        let mut calls = BTreeMap::new();
        for message in &self.messages {
            if message.content.is_empty() || message.content.len() > 256 {
                return Err("invalid_message");
            }
            for block in &message.content {
                match block {
                    ContentBlock::Text { .. } if message.role != MessageRole::Tool => {}
                    ContentBlock::ToolCall { call } if message.role == MessageRole::Assistant => {
                        if !valid_id(&call.id)
                            || !valid_name(&call.name)
                            || !call.arguments.is_object()
                            || calls.insert(call.id.as_str(), false).is_some()
                        {
                            return Err("invalid_tool_call");
                        }
                    }
                    ContentBlock::ToolResult { result } if message.role == MessageRole::Tool => {
                        let completed = calls
                            .get_mut(result.call_id.as_str())
                            .ok_or("unknown_tool_result")?;
                        if *completed
                            || result
                                .content
                                .iter()
                                .any(|content| !matches!(content, ToolResultContent::Text { .. }))
                        {
                            return Err("invalid_tool_result");
                        }
                        *completed = true;
                    }
                    _ => return Err("unsupported_public_content"),
                }
            }
        }
        if calls.values().any(|completed| !completed) {
            return Err("missing_tool_result");
        }
        Ok(())
    }
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn validate_schema_tree(schema: &serde_json::Value) -> Result<(), &'static str> {
    let mut pending = vec![(schema, 0_u8)];
    let mut nodes = 0;
    while let Some((value, depth)) = pending.pop() {
        nodes += 1;
        if nodes > 4096 || depth > 32 {
            return Err("schema_bounds_exceeded");
        }
        match value {
            serde_json::Value::Object(object) => {
                // Never let caller schemas initiate remote resolution or alter reference bases.
                if object.contains_key("$id")
                    || object.contains_key("$dynamicRef")
                    || object.get("$schema").is_some_and(|value| {
                        !matches!(
                            value.as_str(),
                            Some(
                                "http://json-schema.org/draft-07/schema#"
                                    | "https://json-schema.org/draft/2020-12/schema"
                                    | "https://json-schema.org/draft/2019-09/schema"
                            )
                        )
                    })
                    || object.contains_key("$recursiveRef")
                    || object.get("$ref").is_some_and(|value| {
                        value.as_str().is_none_or(|reference| {
                            !reference.starts_with("#/$defs/")
                                && !reference.starts_with("#/definitions/")
                        })
                    })
                {
                    return Err("external_schema_reference");
                }
                pending.extend(object.values().map(|child| (child, depth + 1)));
            }
            serde_json::Value::Array(array) => {
                pending.extend(array.iter().map(|child| (child, depth + 1)));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_tool_round_trip_and_private_rejection() {
        let base = serde_json::json!({
            "scope_id":"s", "expires_at":200, "request_id":"r", "max_output_tokens":1024,
            "messages":[
                {"role":"user","content":[{"type":"text","text":"read file"}]},
                {"role":"assistant","content":[{"type":"tool_call","call":{"id":"call1","name":"read_file","arguments":{"path":"src/lib.rs"}}}]},
                {"role":"tool","content":[{"type":"tool_result","result":{"call_id":"call1","output":"contents","is_error":false,"content":[]}}]}
            ],
            "tools":[{"name":"read_file","description":"Read a file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}],
            "tool_call_policy":{"choice":{"mode":"auto"},"parallel":false}
        });
        let frame = |request: &serde_json::Value| serde_json::json!({ "request": request });
        let request = decode_start_turn(frame(&base)).unwrap();
        assert!(request.validate_public().is_ok());
        let mut private = base.clone();
        private["messages"][1]["content"][0]["call"]["provider_private_data"] =
            serde_json::json!({"opaque":"secret"});
        assert!(decode_start_turn(frame(&private)).is_err());
        let mut image = base.clone();
        image["messages"][0]["content"][0] = serde_json::json!({"type":"image","image":{}});
        assert!(decode_start_turn(frame(&image)).is_err());
        // The frame carries the request alone.
        let mut extra = frame(&base);
        extra["other"] = serde_json::json!(1);
        assert!(decode_start_turn(extra).is_err());
        assert!(decode_start_turn(base).is_err());
        let mut remote = request.clone();
        remote.tools[0].input_schema =
            serde_json::json!({"type":"object","$ref":"https://untrusted/schema"});
        assert!(remote.validate_public().is_err());
        let mut missing = request;
        missing.messages.pop();
        assert!(missing.validate_public().is_err());
    }

    #[test]
    fn recovery_identity_keeps_its_form() {
        // Integrations keep `identity` in their journals and compare it on replay.
        let stored = serde_json::json!({"version": 1, "identity": "ab12"});
        let identity: RecoveryIdentity = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!((identity.version, identity.identity.as_str()), (1, "ab12"));
        assert_eq!(serde_json::to_value(&identity).unwrap(), stored);
        let mut extended = stored;
        extended["credential"] = "secret".into();
        assert!(serde_json::from_value::<RecoveryIdentity>(extended).is_err());
    }

    #[test]
    fn rejects_provider_context_and_unknown_roles() {
        let input = r#"{"scope_id":"s","expires_at":1,"request_id":"r","messages":[],"max_output_tokens":null,"provider_context":{"auth":{}}}"#;
        assert!(serde_json::from_str::<StartRequest>(input).is_err());
        let frame = serde_json::json!({ "request": serde_json::from_str::<serde_json::Value>(input).unwrap() });
        assert!(decode_start_turn(frame).is_err());
    }
}
