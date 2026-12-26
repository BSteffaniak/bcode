//! Conversation projection for the `OpenAI` Responses API.
//!
//! Turns normalized Bcode messages into Responses input items, including the tool-protocol
//! sanitization that keeps `function_call` / `function_call_output` pairs well-formed.
//!
//! This module is provider-neutral. Tool-name mapping is supplied by the caller so provider naming
//! policy stays provider-owned.

use crate::{ResponsesContent, ResponsesInputItem};
use std::collections::BTreeSet;

/// Placeholder output recorded for a tool call that never produced a result.
pub const INTERRUPTED_TOOL_OUTPUT: &str =
    "tool invocation was interrupted before Bcode could persist a result";

/// Build the top-level instruction bundle from the system prompt and system messages.
///
/// The Responses API carries instructions out-of-band rather than as a system message, so system
/// content is concatenated here and system messages project to nothing in the input list.
/// Returns `None` when there is no non-blank system content.
#[must_use]
pub fn response_instruction_bundle(
    system_prompt: Option<&str>,
    messages: &[bcode_model::ModelMessage],
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(system_prompt) = system_prompt.filter(|prompt| !prompt.trim().is_empty()) {
        parts.push(system_prompt.to_string());
    }
    parts.extend(
        messages
            .iter()
            .filter(|message| message.role == bcode_model::MessageRole::System)
            .map(joined_text_content)
            .filter(|text| !text.trim().is_empty()),
    );
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Concatenate the text blocks of a message, ignoring non-text content.
#[must_use]
pub fn joined_text_content(message: &bcode_model::ModelMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            bcode_model::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render image content as a data URL.
#[must_use]
pub fn image_data_url(image: &bcode_model::ImageContent) -> String {
    format!("data:{};base64,{}", image.mime_type, image.data_base64)
}

/// Project one message into a role-tagged input item with its text and image content.
///
/// `input_text` selects the caller-side (`input_text`) versus model-side (`output_text`) content
/// discriminator for text; images are always `input_image`. When `input_text` is set, a
/// provider-neutral cache point on the message is projected onto the `input_text` block; images
/// never receive it, so a message without text gets no breakpoint. Returns an empty vector when the
/// message carries no projectable content.
#[must_use]
pub fn responses_message(
    role: &str,
    message: &bcode_model::ModelMessage,
    input_text: bool,
) -> Vec<ResponsesInputItem> {
    let mut content = Vec::new();
    let text = joined_text_content(message);
    if !text.is_empty() {
        content.push(if input_text {
            ResponsesContent::InputText {
                text,
                prompt_cache_breakpoint: None,
            }
        } else {
            ResponsesContent::OutputText { text }
        });
    }
    for block in &message.content {
        if let bcode_model::ContentBlock::Image { image } = block {
            content.push(ResponsesContent::InputImage {
                image_url: image_data_url(image),
            });
        }
    }
    if content.is_empty() {
        return Vec::new();
    }
    if input_text
        && message
            .content
            .iter()
            .any(|block| matches!(block, bcode_model::ContentBlock::CachePoint { .. }))
        && let Some(ResponsesContent::InputText {
            prompt_cache_breakpoint,
            ..
        }) = content
            .iter_mut()
            .rev()
            .find(|content| matches!(content, ResponsesContent::InputText { .. }))
    {
        *prompt_cache_breakpoint = Some(crate::ResponsesPromptCacheBreakpoint {
            mode: "explicit".to_string(),
        });
    }
    vec![ResponsesInputItem::Message {
        role: role.to_string(),
        content,
    }]
}

/// Project an assistant message, including any tool calls it issued.
///
/// `provider_tool_name` maps a Bcode tool name to the name the provider expects.
#[must_use]
pub fn responses_assistant_items(
    message: &bcode_model::ModelMessage,
    provider_tool_name: &dyn Fn(&str) -> String,
) -> Vec<ResponsesInputItem> {
    let mut items = responses_message("assistant", message, false);
    items.extend(message.content.iter().filter_map(|block| match block {
        bcode_model::ContentBlock::ToolCall { call } => Some(ResponsesInputItem::FunctionCall {
            call_id: call.id.clone(),
            name: provider_tool_name(&call.name),
            arguments: serde_json::to_string(&call.arguments).unwrap_or_default(),
        }),
        _ => None,
    }));
    items
}

/// Describe an image reference returned by a tool call.
///
/// Image references are not inlined as data URLs, so they are rendered as descriptive text
/// including whatever dimensions and size metadata the tool reported.
#[must_use]
pub fn image_ref_text(call_id: &str, image: &bcode_model::ImageRefContent) -> String {
    let dimensions = image
        .metadata
        .width
        .zip(image.metadata.height)
        .map_or_else(String::new, |(width, height)| format!(" {width}x{height}"));
    let byte_len = image
        .metadata
        .byte_len
        .map_or_else(String::new, |byte_len| format!(" {byte_len} bytes"));
    format!(
        "Image reference returned by tool call {call_id}: {} {}{}{}",
        image.path, image.mime_type, dimensions, byte_len
    )
}

/// Project a tool message into function-call outputs, plus follow-up messages for extra content.
///
/// All outputs come first, in result order, because a Responses input may not place another item
/// between a call and its output. Every `ToolResultContent` variant is projected: inline images
/// become data URLs, image references become descriptive text, and text content becomes a user
/// message. Each follow-up message names the call it belongs to.
#[must_use]
pub fn responses_tool_items(message: &bcode_model::ModelMessage) -> Vec<ResponsesInputItem> {
    let results = message.content.iter().filter_map(|block| match block {
        bcode_model::ContentBlock::ToolResult { result } => Some(result),
        _ => None,
    });
    let mut items = results
        .clone()
        .map(|result| ResponsesInputItem::FunctionCallOutput {
            call_id: result.call_id.clone(),
            output: result.output.clone(),
        })
        .collect::<Vec<_>>();
    items.extend(results.flat_map(|result| {
        result
            .content
            .iter()
            .map(|content| tool_result_follow_up(&result.call_id, content))
    }));
    items
}

fn tool_result_follow_up(
    call_id: &str,
    content: &bcode_model::ToolResultContent,
) -> ResponsesInputItem {
    match content {
        bcode_model::ToolResultContent::Image { image } => ResponsesInputItem::Message {
            role: "user".to_string(),
            content: vec![
                ResponsesContent::InputText {
                    text: format!("Image content returned by tool call {call_id}:"),
                    prompt_cache_breakpoint: None,
                },
                ResponsesContent::InputImage {
                    image_url: image_data_url(image),
                },
            ],
        },
        bcode_model::ToolResultContent::ImageRef { image } => {
            user_text_item(image_ref_text(call_id, image))
        }
        bcode_model::ToolResultContent::Text { text } => user_text_item(format!(
            "Text content returned by tool call {call_id}:\n{text}"
        )),
    }
}

fn user_text_item(text: String) -> ResponsesInputItem {
    ResponsesInputItem::Message {
        role: "user".to_string(),
        content: vec![ResponsesContent::InputText {
            text,
            prompt_cache_breakpoint: None,
        }],
    }
}

/// A tool call of the open round, with its output once a result arrived.
#[derive(Debug)]
struct OpenToolCall {
    call_id: String,
    output: Option<String>,
}

/// Assembles projected items into a well-formed Responses input.
///
/// Providers reject a `function_call` without its `function_call_output`, and an output without its
/// call. A round of calls therefore stays open while tool messages arrive, whether they carry one
/// result each or all of them. It is written when any other item, or the end of the input, closes
/// it:
///
/// * the outputs, in the order of the calls; a call that has no result gets
///   [`INTERRUPTED_TOOL_OUTPUT`];
/// * the follow-up messages of the results, in the order they arrived;
/// * with stable cache boundaries, one fixed boundary message.
///
/// Duplicated tool calls and orphaned tool results become plain messages.
#[derive(Debug, Default)]
pub struct ResponsesInputAssembler {
    input: Vec<ResponsesInputItem>,
    seen_tool_call_ids: BTreeSet<String>,
    open_calls: Vec<OpenToolCall>,
    follow_ups: Vec<ResponsesInputItem>,
    stable_tool_cache_boundaries: bool,
    /// The boundary owed to the open round, and whether it carries a cache breakpoint.
    boundary: Option<bool>,
}

impl ResponsesInputAssembler {
    /// Start an input.
    ///
    /// When `stable_tool_cache_boundaries` is set, each round of tool results is followed by a
    /// fixed user message. That message receives a cache breakpoint only if a tool message of the
    /// round carries a portable cache point.
    #[must_use]
    pub fn new(stable_tool_cache_boundaries: bool) -> Self {
        Self {
            stable_tool_cache_boundaries,
            ..Self::default()
        }
    }

    /// Start an input that continues a stored response covering all of `covered`.
    ///
    /// Tool calls at the end of `covered` were issued by the stored response, which still waits for
    /// their outputs. They are open here without being part of the input. Calls followed by a
    /// covered user or tool message were already answered.
    #[must_use]
    pub fn continuing(
        covered: &[bcode_model::ModelMessage],
        stable_tool_cache_boundaries: bool,
    ) -> Self {
        let call_ids = |messages: &[bcode_model::ModelMessage]| {
            messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|block| match block {
                    bcode_model::ContentBlock::ToolCall { call } => Some(call.id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let response_start = covered
            .iter()
            .rposition(|message| {
                !matches!(
                    message.role,
                    bcode_model::MessageRole::Assistant | bcode_model::MessageRole::System
                )
            })
            .map_or(0, |index| index + 1);
        Self {
            seen_tool_call_ids: call_ids(covered).into_iter().collect(),
            open_calls: call_ids(&covered[response_start..])
                .into_iter()
                .map(|call_id| OpenToolCall {
                    call_id,
                    output: None,
                })
                .collect(),
            ..Self::new(stable_tool_cache_boundaries)
        }
    }

    /// Append the items projected from `message`.
    ///
    /// Returns, for each item, whether it kept its structured form. An item that would violate the
    /// tool protocol is kept as plain text instead.
    pub fn push_message(
        &mut self,
        message: &bcode_model::ModelMessage,
        items: Vec<ResponsesInputItem>,
    ) -> Vec<bool> {
        let replayed = message
            .content
            .iter()
            .any(|block| provider_extension_item(block).is_some());
        let tool_results = message.role == bcode_model::MessageRole::Tool && !replayed;
        if tool_results && self.stable_tool_cache_boundaries && !items.is_empty() {
            let marked = message
                .content
                .iter()
                .any(|block| matches!(block, bcode_model::ContentBlock::CachePoint { .. }));
            self.boundary = Some(marked || self.boundary == Some(true));
        }
        // New calls after the first result start the next round. Replayed provider items are exempt:
        // the provider itself may have interleaved them.
        if !replayed
            && !tool_results
            && !items.is_empty()
            && self.open_calls.iter().any(|call| call.output.is_some())
        {
            self.close_round();
        }
        items
            .into_iter()
            .map(|item| self.push_item(item, tool_results))
            .collect()
    }

    fn push_item(&mut self, item: ResponsesInputItem, from_tool_results: bool) -> bool {
        match item {
            ResponsesInputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                if self.open_calls.iter().all(|call| call.output.is_some()) {
                    self.close_round();
                }
                if !self.seen_tool_call_ids.insert(call_id.clone()) {
                    self.follow_ups.push(user_text_item(format!(
                        "Historical assistant tool call omitted from structured tool protocol because its call id was duplicated. Call id: {call_id}; tool: {name}; arguments: {arguments}"
                    )));
                    return false;
                }
                self.open_calls.push(OpenToolCall {
                    call_id: call_id.clone(),
                    output: None,
                });
                self.input.push(ResponsesInputItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                });
                true
            }
            ResponsesInputItem::FunctionCallOutput { call_id, output } => {
                if let Some(call) = self
                    .open_calls
                    .iter_mut()
                    .find(|call| call.call_id == call_id && call.output.is_none())
                {
                    call.output = Some(output);
                    return true;
                }
                self.follow_ups.push(user_text_item(format!(
                    "Historical tool result omitted from structured tool protocol because its matching assistant tool call is unavailable. Call id: {call_id}; result: {output}"
                )));
                false
            }
            ResponsesInputItem::Message { .. } if from_tool_results => {
                self.follow_ups.push(item);
                true
            }
            ResponsesInputItem::Message { .. }
            | ResponsesInputItem::Reasoning { .. }
            | ResponsesInputItem::Compaction { .. } => {
                self.close_round();
                self.input.push(item);
                true
            }
        }
    }

    fn close_round(&mut self) {
        self.input.extend(self.open_calls.drain(..).map(|call| {
            ResponsesInputItem::FunctionCallOutput {
                call_id: call.call_id,
                output: call
                    .output
                    .unwrap_or_else(|| INTERRUPTED_TOOL_OUTPUT.to_string()),
            }
        }));
        self.input.append(&mut self.follow_ups);
        if let Some(marked) = self.boundary.take() {
            self.input.push(ResponsesInputItem::Message {
                role: "user".to_string(),
                content: vec![ResponsesContent::InputText {
                    text: "Tool results received.".to_string(),
                    prompt_cache_breakpoint: marked.then(|| {
                        crate::ResponsesPromptCacheBreakpoint {
                            mode: "explicit".to_string(),
                        }
                    }),
                }],
            });
        }
    }

    /// Close the last round and return the input.
    #[must_use]
    pub fn finish(mut self) -> Vec<ResponsesInputItem> {
        self.close_round();
        self.input
    }
}

/// The input item a provider extension block carries, when it decodes as one.
fn provider_extension_item(block: &bcode_model::ContentBlock) -> Option<ResponsesInputItem> {
    match block {
        bcode_model::ContentBlock::ProviderExtension { value } => {
            serde_json::from_value(value.clone()).ok()
        }
        _ => None,
    }
}

/// Project one message into input items, honoring provider-extension passthrough.
///
/// When any `ProviderExtension` block of a message decodes as an input item, only those decoded
/// items are returned and the message's other content is dropped. This preserves opaque provider
/// state such as reasoning items.
#[must_use]
pub fn model_message_to_responses_input(
    message: &bcode_model::ModelMessage,
    provider_tool_name: &dyn Fn(&str) -> String,
) -> Vec<ResponsesInputItem> {
    let extension_items = message
        .content
        .iter()
        .filter_map(provider_extension_item)
        .collect::<Vec<_>>();
    if !extension_items.is_empty() {
        return extension_items;
    }
    match message.role {
        bcode_model::MessageRole::System => Vec::new(),
        bcode_model::MessageRole::User => responses_message("user", message, true),
        bcode_model::MessageRole::Assistant => {
            responses_assistant_items(message, provider_tool_name)
        }
        bcode_model::MessageRole::Tool => responses_tool_items(message),
    }
}

/// Project a message slice into sanitized Responses input items.
///
/// `start` skips already-transmitted history when the caller reuses server-side conversation
/// state; pass `0` to project the full history. The skipped messages must be exactly what the stored
/// response covers: results of the calls that end them are sent as outputs of those calls.
#[must_use]
pub fn model_messages_to_responses_input(
    messages: &[bcode_model::ModelMessage],
    start: usize,
    provider_tool_name: &dyn Fn(&str) -> String,
) -> Vec<ResponsesInputItem> {
    model_messages_to_responses_input_with_cache_boundaries(
        messages,
        start,
        provider_tool_name,
        false,
    )
}

/// Project a message slice like [`model_messages_to_responses_input`], optionally retaining stable
/// cacheable boundary content after tool results.
///
/// When `stable_tool_cache_boundaries` is set, each round of tool results is followed by one fixed
/// user message. See [`ResponsesInputAssembler::new`].
#[must_use]
pub fn model_messages_to_responses_input_with_cache_boundaries(
    messages: &[bcode_model::ModelMessage],
    start: usize,
    provider_tool_name: &dyn Fn(&str) -> String,
    stable_tool_cache_boundaries: bool,
) -> Vec<ResponsesInputItem> {
    let (covered, new_messages) = messages.split_at(start.min(messages.len()));
    let mut assembler = ResponsesInputAssembler::continuing(covered, stable_tool_cache_boundaries);
    for message in new_messages {
        let items = model_message_to_responses_input(message, provider_tool_name);
        assembler.push_message(message, items);
    }
    assembler.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_message(role: bcode_model::MessageRole, text: &str) -> bcode_model::ModelMessage {
        bcode_model::ModelMessage {
            role,
            content: vec![bcode_model::ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    fn identity(name: &str) -> String {
        name.to_string()
    }

    #[test]
    fn cache_point_projects_to_the_message_input_text() {
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::User,
            content: vec![
                bcode_model::ContentBlock::Text {
                    text: "stable prefix".to_string(),
                },
                bcode_model::ContentBlock::CachePoint {
                    hint: bcode_model::PromptCachePoint::default(),
                },
            ],
        };

        let input = model_message_to_responses_input(&message, &identity);
        assert!(matches!(
            &input[0],
            ResponsesInputItem::Message { content, .. }
                if matches!(
                    &content[0],
                    ResponsesContent::InputText {
                        prompt_cache_breakpoint: Some(_),
                        ..
                    }
                )
        ));
    }

    #[test]
    fn instruction_bundle_joins_system_prompt_and_system_messages() {
        let messages = vec![
            text_message(bcode_model::MessageRole::System, "second"),
            text_message(bcode_model::MessageRole::User, "ignored"),
            text_message(bcode_model::MessageRole::System, "third"),
        ];

        assert_eq!(
            response_instruction_bundle(Some("first"), &messages).as_deref(),
            Some("first\n\nsecond\n\nthird")
        );
        // Blank prompts and blank system messages are skipped entirely.
        assert_eq!(
            response_instruction_bundle(Some("   "), &messages).as_deref(),
            Some("second\n\nthird")
        );
        assert_eq!(response_instruction_bundle(None, &[]), None);
        assert_eq!(
            response_instruction_bundle(
                None,
                &[text_message(bcode_model::MessageRole::System, "  ")]
            ),
            None
        );
    }

    #[test]
    fn text_blocks_join_with_newlines_and_ignore_other_content() {
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::User,
            content: vec![
                bcode_model::ContentBlock::Text {
                    text: "a".to_string(),
                },
                bcode_model::ContentBlock::Image {
                    image: bcode_model::ImageContent {
                        mime_type: "image/png".to_string(),
                        data_base64: "AAAA".to_string(),
                        metadata: bcode_model::ImageMetadata::default(),
                    },
                },
                bcode_model::ContentBlock::Text {
                    text: "b".to_string(),
                },
            ],
        };
        assert_eq!(joined_text_content(&message), "a\nb");
    }

    #[test]
    fn images_render_as_data_urls() {
        let image = bcode_model::ImageContent {
            mime_type: "image/webp".to_string(),
            data_base64: "QUJD".to_string(),
            metadata: bcode_model::ImageMetadata::default(),
        };
        assert_eq!(image_data_url(&image), "data:image/webp;base64,QUJD");
    }

    #[test]
    fn system_messages_project_to_nothing() {
        let message = text_message(bcode_model::MessageRole::System, "instructions");
        assert!(model_message_to_responses_input(&message, &identity).is_empty());
    }

    #[test]
    fn empty_messages_project_to_nothing() {
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::User,
            content: Vec::new(),
        };
        assert!(responses_message("user", &message, true).is_empty());
    }

    #[test]
    fn assistant_tool_calls_use_the_provider_tool_name() {
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: vec![bcode_model::ContentBlock::ToolCall {
                call: bcode_model::ToolCall {
                    id: "call_1".to_string(),
                    name: "filesystem.read".to_string(),
                    arguments: serde_json::json!({"path": "a"}),
                },
            }],
        };

        let items = model_message_to_responses_input(&message, &|name| name.replace('.', "_"));
        assert!(matches!(
            &items[0],
            ResponsesInputItem::FunctionCall { call_id, name, .. }
                if call_id == "call_1" && name == "filesystem_read"
        ));
    }

    #[test]
    fn interrupted_tool_calls_are_closed_before_later_items() {
        let assistant = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: vec![bcode_model::ContentBlock::ToolCall {
                call: bcode_model::ToolCall {
                    id: "call_1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::json!({}),
                },
            }],
        };
        let later = text_message(bcode_model::MessageRole::User, "next");

        let input = model_messages_to_responses_input(&[assistant, later], 0, &identity);

        // The unmatched call must be closed with a placeholder before the user message.
        assert!(matches!(&input[0], ResponsesInputItem::FunctionCall { .. }));
        assert!(matches!(
            &input[1],
            ResponsesInputItem::FunctionCallOutput { call_id, output, .. }
                if call_id == "call_1" && output == INTERRUPTED_TOOL_OUTPUT
        ));
        assert!(matches!(&input[2], ResponsesInputItem::Message { .. }));
    }

    #[test]
    fn duplicate_tool_call_ids_are_downgraded_to_messages() {
        let input = model_messages_to_responses_input(&[calls(&["dup", "dup"])], 0, &identity);

        assert!(matches!(&input[0], ResponsesInputItem::FunctionCall { .. }));
        // The duplicate degrades to a plain message behind the outputs of its round.
        assert!(matches!(
            &input[1],
            ResponsesInputItem::FunctionCallOutput { call_id, .. } if call_id == "dup"
        ));
        assert!(matches!(&input[2], ResponsesInputItem::Message { .. }));
    }

    #[test]
    fn orphaned_tool_results_are_downgraded_to_messages() {
        let input = model_messages_to_responses_input(
            &results(&["orphan"], None, None, false),
            0,
            &identity,
        );

        assert_eq!(input.len(), 1);
        assert!(matches!(&input[0], ResponsesInputItem::Message { .. }));
    }

    #[test]
    fn every_tool_result_content_variant_is_projected() {
        // Regression guard: an earlier refactor silently dropped the `ImageRef` and `Text`
        // variants, which would have lost tool output without any error.
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Tool,
            content: vec![bcode_model::ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call_1".to_string(),
                    output: "primary".to_string(),
                    content: vec![
                        bcode_model::ToolResultContent::Image {
                            image: bcode_model::ImageContent {
                                mime_type: "image/png".to_string(),
                                data_base64: "AAAA".to_string(),
                                metadata: bcode_model::ImageMetadata::default(),
                            },
                        },
                        bcode_model::ToolResultContent::ImageRef {
                            image: bcode_model::ImageRefContent {
                                path: "/tmp/shot.png".to_string(),
                                mime_type: "image/png".to_string(),
                                artifact_id: None,
                                reference_key: None,
                                metadata: bcode_model::ImageMetadata {
                                    width: Some(800),
                                    height: Some(600),
                                    byte_len: Some(2048),
                                    ..bcode_model::ImageMetadata::default()
                                },
                            },
                        },
                        bcode_model::ToolResultContent::Text {
                            text: "extra".to_string(),
                        },
                    ],
                    is_error: false,
                },
            }],
        };

        let items = responses_tool_items(&message);
        assert_eq!(items.len(), 4, "output plus one item per content variant");
        assert!(matches!(
            &items[0],
            ResponsesInputItem::FunctionCallOutput { output, .. } if output == "primary"
        ));

        let rendered = serde_json::to_string(&items).expect("items serialize");
        assert!(rendered.contains("base64,AAAA"), "inline image is inlined");
        assert!(
            rendered.contains("/tmp/shot.png") && rendered.contains("800x600"),
            "image reference is described: {rendered}"
        );
        assert!(rendered.contains("extra"), "text content is preserved");
    }

    #[test]
    fn tool_image_projection_preserves_order_and_duplicates() {
        let content = ["AAAA", "BBBB", "AAAA"]
            .into_iter()
            .map(|data| bcode_model::ToolResultContent::Image {
                image: bcode_model::ImageContent {
                    mime_type: "image/png".to_string(),
                    data_base64: data.to_string(),
                    metadata: bcode_model::ImageMetadata::default(),
                },
            })
            .collect();
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Tool,
            content: vec![bcode_model::ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call_order".to_string(),
                    output: "ordered fixtures".to_string(),
                    content,
                    is_error: false,
                },
            }],
        };
        let items = serde_json::to_value(responses_tool_items(&message)).expect("items");
        let urls: Vec<_> = items
            .as_array()
            .expect("array")
            .iter()
            .skip(1)
            .map(|item| item["content"][1]["image_url"].as_str().expect("image URL"))
            .collect();
        assert_eq!(
            urls,
            [
                "data:image/png;base64,AAAA",
                "data:image/png;base64,BBBB",
                "data:image/png;base64,AAAA"
            ]
        );
    }

    #[test]
    fn image_reference_text_omits_absent_metadata() {
        let image = bcode_model::ImageRefContent {
            path: "/tmp/a.png".to_string(),
            mime_type: "image/png".to_string(),
            artifact_id: None,
            reference_key: None,
            metadata: bcode_model::ImageMetadata::default(),
        };
        let text = image_ref_text("call_9", &image);
        assert_eq!(
            text,
            "Image reference returned by tool call call_9: /tmp/a.png image/png"
        );
    }

    #[test]
    fn matched_tool_pairs_are_preserved_verbatim() {
        let assistant = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: vec![bcode_model::ContentBlock::ToolCall {
                call: bcode_model::ToolCall {
                    id: "call_1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::json!({}),
                },
            }],
        };
        let tool = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Tool,
            content: vec![bcode_model::ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call_1".to_string(),
                    output: "contents".to_string(),
                    content: Vec::new(),
                    is_error: false,
                },
            }],
        };

        let input = model_messages_to_responses_input(&[assistant, tool], 0, &identity);
        assert_eq!(input.len(), 2);
        assert!(matches!(&input[0], ResponsesInputItem::FunctionCall { .. }));
        assert!(matches!(
            &input[1],
            ResponsesInputItem::FunctionCallOutput { call_id, output, .. }
                if call_id == "call_1" && output == "contents"
        ));
    }

    #[test]
    fn tool_result_cache_point_projects_after_the_matched_output() {
        let assistant = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: vec![bcode_model::ContentBlock::ToolCall {
                call: bcode_model::ToolCall {
                    id: "call_1".to_string(),
                    name: "read".to_string(),
                    arguments: serde_json::json!({}),
                },
            }],
        };
        let tool = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Tool,
            content: vec![
                bcode_model::ContentBlock::ToolResult {
                    result: bcode_model::ToolResult {
                        call_id: "call_1".to_string(),
                        output: "contents".to_string(),
                        content: Vec::new(),
                        is_error: false,
                    },
                },
                bcode_model::ContentBlock::CachePoint {
                    hint: bcode_model::PromptCachePoint::default(),
                },
            ],
        };

        let input = model_messages_to_responses_input_with_cache_boundaries(
            &[assistant, tool],
            0,
            &identity,
            true,
        );
        assert_eq!(input.len(), 3);
        assert!(matches!(&input[0], ResponsesInputItem::FunctionCall { .. }));
        assert!(matches!(
            &input[1],
            ResponsesInputItem::FunctionCallOutput { .. }
        ));
        assert!(matches!(
            &input[2],
            ResponsesInputItem::Message { content, .. }
                if matches!(
                    content.first(),
                    Some(ResponsesContent::InputText {
                        prompt_cache_breakpoint: Some(_),
                        ..
                    })
                )
        ));
    }

    #[test]
    fn rolling_tool_boundaries_keep_rendered_history_append_stable() {
        fn tool_round(index: usize, marked: bool) -> [bcode_model::ModelMessage; 2] {
            let call_id = format!("call-{index}");
            let assistant = bcode_model::ModelMessage {
                role: bcode_model::MessageRole::Assistant,
                content: vec![bcode_model::ContentBlock::ToolCall {
                    call: bcode_model::ToolCall {
                        id: call_id.clone(),
                        name: "read".to_string(),
                        arguments: serde_json::json!({"round": index}),
                    },
                }],
            };
            let mut content = vec![bcode_model::ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id,
                    output: format!("output-{index}"),
                    content: Vec::new(),
                    is_error: false,
                },
            }];
            if marked {
                content.push(bcode_model::ContentBlock::CachePoint {
                    hint: bcode_model::PromptCachePoint::default(),
                });
            }
            let tool = bcode_model::ModelMessage {
                role: bcode_model::MessageRole::Tool,
                content,
            };
            [assistant, tool]
        }

        fn strip(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Array(values) => values.iter_mut().for_each(strip),
                serde_json::Value::Object(values) => {
                    values.remove("prompt_cache_breakpoint");
                    values.values_mut().for_each(strip);
                }
                _ => {}
            }
        }

        let mut first = Vec::new();
        first.extend(tool_round(0, true));
        first.extend(tool_round(1, true));
        first.extend(tool_round(2, true));
        let first_wire =
            model_messages_to_responses_input_with_cache_boundaries(&first, 0, &identity, true);

        let mut second = Vec::new();
        second.extend(tool_round(0, false));
        second.extend(tool_round(1, true));
        second.extend(tool_round(2, true));
        second.extend(tool_round(3, true));
        let second_wire =
            model_messages_to_responses_input_with_cache_boundaries(&second, 0, &identity, true);

        let strip_controls = |items: Vec<ResponsesInputItem>| {
            let mut value = serde_json::to_value(items).expect("wire serializes");
            strip(&mut value);
            value.as_array().expect("wire input is an array").clone()
        };
        let first_stable = strip_controls(first_wire);
        let second_stable = strip_controls(second_wire);
        assert_eq!(
            first_stable,
            second_stable[..first_stable.len()],
            "moving the three-point window must not remove prior rendered boundary content"
        );
    }

    /// Render items as short labels, so an expected order reads as one list.
    fn labels(input: &[ResponsesInputItem]) -> Vec<String> {
        input
            .iter()
            .map(|item| match item {
                ResponsesInputItem::FunctionCall { call_id, .. } => format!("call {call_id}"),
                ResponsesInputItem::FunctionCallOutput { call_id, output } => {
                    if output == INTERRUPTED_TOOL_OUTPUT {
                        format!("interrupted {call_id}")
                    } else {
                        format!("output {call_id}={output}")
                    }
                }
                ResponsesInputItem::Message { content, .. } => {
                    let marked = content.iter().any(|content| {
                        matches!(
                            content,
                            ResponsesContent::InputText {
                                prompt_cache_breakpoint: Some(_),
                                ..
                            }
                        )
                    });
                    let text = content
                        .iter()
                        .find_map(|content| match content {
                            ResponsesContent::InputText { text, .. }
                            | ResponsesContent::OutputText { text } => Some(text.as_str()),
                            ResponsesContent::InputImage { .. } => None,
                        })
                        .unwrap_or_default();
                    format!("{}{text}", if marked { "*" } else { "" })
                }
                ResponsesInputItem::Reasoning { .. } => "reasoning".to_string(),
                ResponsesInputItem::Compaction { .. } => "compaction".to_string(),
            })
            .collect()
    }

    fn calls(ids: &[&str]) -> bcode_model::ModelMessage {
        bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: ids
                .iter()
                .map(|id| bcode_model::ContentBlock::ToolCall {
                    call: bcode_model::ToolCall {
                        id: (*id).to_string(),
                        name: "read".to_string(),
                        arguments: serde_json::json!({}),
                    },
                })
                .collect(),
        }
    }

    fn result(id: &str, image: bool) -> bcode_model::ContentBlock {
        bcode_model::ContentBlock::ToolResult {
            result: bcode_model::ToolResult {
                call_id: id.to_string(),
                output: format!("ok-{id}"),
                is_error: false,
                content: if image {
                    vec![bcode_model::ToolResultContent::Image {
                        image: bcode_model::ImageContent {
                            mime_type: "image/png".to_string(),
                            data_base64: "AAAA".to_string(),
                            metadata: bcode_model::ImageMetadata::default(),
                        },
                    }]
                } else {
                    Vec::new()
                },
            },
        }
    }

    /// Tool messages for one round, with one message for each result or one for all of them.
    ///
    /// `boundary` puts a cache point behind the result at that index.
    fn results(
        ids: &[&str],
        image: Option<usize>,
        boundary: Option<usize>,
        grouped: bool,
    ) -> Vec<bcode_model::ModelMessage> {
        let blocks = ids.iter().enumerate().map(|(index, id)| {
            let mut blocks = vec![result(id, image == Some(index))];
            if boundary == Some(index) {
                blocks.push(bcode_model::ContentBlock::CachePoint {
                    hint: bcode_model::PromptCachePoint::default(),
                });
            }
            blocks
        });
        let contents = if grouped {
            vec![blocks.flatten().collect()]
        } else {
            blocks.collect::<Vec<_>>()
        };
        contents
            .into_iter()
            .map(|content| bcode_model::ModelMessage {
                role: bcode_model::MessageRole::Tool,
                content,
            })
            .collect()
    }

    #[test]
    fn parallel_outputs_precede_images_and_one_boundary() {
        for ids in [&["b", "a"][..], &["c", "a", "b"][..]] {
            for grouped in [false, true] {
                for image in std::iter::once(None).chain((0..ids.len()).map(Some)) {
                    for boundary in std::iter::once(None).chain((0..ids.len()).map(Some)) {
                        for stable in [false, true] {
                            let mut messages = vec![calls(ids)];
                            messages.extend(results(ids, image, boundary, grouped));
                            messages.push(text_message(bcode_model::MessageRole::User, "next"));
                            let input = model_messages_to_responses_input_with_cache_boundaries(
                                &messages, 0, &identity, stable,
                            );

                            let mut expected = ids
                                .iter()
                                .map(|id| format!("call {id}"))
                                .collect::<Vec<_>>();
                            expected.extend(ids.iter().map(|id| format!("output {id}=ok-{id}")));
                            if let Some(image) = image {
                                expected.push(format!(
                                    "Image content returned by tool call {}:",
                                    ids[image]
                                ));
                            }
                            if stable {
                                let mark = if boundary.is_some() { "*" } else { "" };
                                expected.push(format!("{mark}Tool results received."));
                            }
                            expected.push("next".to_string());
                            assert_eq!(
                                labels(&input),
                                expected,
                                "grouped={grouped} image={image:?} boundary={boundary:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn outputs_follow_call_order_and_only_a_missing_result_is_interrupted() {
        for grouped in [false, true] {
            let mut messages = vec![calls(&["a", "b", "c"])];
            // Results arrive out of order, and "b" never produced one.
            messages.extend(results(&["c", "a"], Some(0), Some(1), grouped));
            messages.extend([calls(&["d"])]);
            messages.extend(results(&["d"], None, None, grouped));
            let input = model_messages_to_responses_input_with_cache_boundaries(
                &messages, 0, &identity, true,
            );
            assert_eq!(
                labels(&input),
                [
                    "call a",
                    "call b",
                    "call c",
                    "output a=ok-a",
                    "interrupted b",
                    "output c=ok-c",
                    "Image content returned by tool call c:",
                    "*Tool results received.",
                    "call d",
                    "output d=ok-d",
                    "Tool results received.",
                ]
            );
        }
    }

    #[test]
    fn duplicate_call_does_not_interrupt_its_round() {
        let mut messages = vec![calls(&["a", "a", "b"])];
        messages.extend(results(&["a", "b"], None, None, true));
        let input = labels(&model_messages_to_responses_input(&messages, 0, &identity));
        assert_eq!(
            input[..4],
            ["call a", "call b", "output a=ok-a", "output b=ok-b"]
        );
        assert!(input[4].contains("call id was duplicated"));
        assert_eq!(input.len(), 5);
    }

    #[test]
    fn continued_response_answers_the_calls_it_holds() {
        for grouped in [false, true] {
            for ids in [&["a"][..], &["b", "a"][..]] {
                let mut messages = vec![
                    text_message(bcode_model::MessageRole::User, "start"),
                    text_message(bcode_model::MessageRole::Assistant, "looking"),
                    calls(ids),
                ];
                let start = messages.len();
                messages.extend(results(ids, Some(0), None, grouped));
                let input = model_messages_to_responses_input(&messages, start, &identity);
                let mut expected = ids
                    .iter()
                    .map(|id| format!("output {id}=ok-{id}"))
                    .collect::<Vec<_>>();
                expected.push(format!("Image content returned by tool call {}:", ids[0]));
                assert_eq!(labels(&input), expected);
            }
        }
    }

    #[test]
    fn continued_response_closes_only_its_own_unanswered_calls() {
        let mut messages = vec![calls(&["old"]), calls_with_text("two calls", &["a", "b"])];
        messages.insert(
            1,
            text_message(bcode_model::MessageRole::User, "never mind"),
        );
        let start = messages.len();
        messages.extend(results(&["b", "stray"], None, None, true));
        messages.push(text_message(bcode_model::MessageRole::User, "next"));
        let input = labels(&model_messages_to_responses_input(
            &messages, start, &identity,
        ));
        assert_eq!(input[..2], ["interrupted a", "output b=ok-b"]);
        assert!(input[2].contains("Call id: stray; result: ok-stray"));
        assert_eq!(input[3..], ["next"]);

        // A response that already received the results has no open call.
        let input = model_messages_to_responses_input(&messages, messages.len() - 1, &identity);
        assert_eq!(labels(&input), ["next"]);
    }

    fn calls_with_text(text: &str, ids: &[&str]) -> bcode_model::ModelMessage {
        let mut message = calls(ids);
        message.content.insert(
            0,
            bcode_model::ContentBlock::Text {
                text: text.to_string(),
            },
        );
        message
    }

    #[test]
    fn provider_extension_blocks_replay_verbatim() {
        let message = bcode_model::ModelMessage {
            role: bcode_model::MessageRole::Assistant,
            content: vec![bcode_model::ContentBlock::ProviderExtension {
                value: serde_json::json!({
                    "type": "reasoning",
                    "id": "rs_1",
                    "encrypted_content": "opaque"
                }),
            }],
        };

        let items = model_message_to_responses_input(&message, &identity);
        assert!(matches!(
            &items[0],
            ResponsesInputItem::Reasoning { id, encrypted_content, .. }
                if id == "rs_1" && encrypted_content == "opaque"
        ));
    }

    #[test]
    fn start_index_skips_already_transmitted_history() {
        let messages = vec![
            text_message(bcode_model::MessageRole::User, "first"),
            text_message(bcode_model::MessageRole::User, "second"),
        ];

        let input = model_messages_to_responses_input(&messages, 1, &identity);
        assert_eq!(input.len(), 1);

        // An out-of-range start is clamped rather than panicking.
        assert!(model_messages_to_responses_input(&messages, 99, &identity).is_empty());
    }
}
