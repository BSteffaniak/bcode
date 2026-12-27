//! Replay of Claude's signed thinking between the tool rounds of a conversation.
//!
//! Claude expects the thinking of a response that called tools back together with the tool results:
//! every block unchanged and in its place. The canonical transcript holds readable reasoning only,
//! so this module keeps the signed form as the plugin's opaque `provider_state`, which the host
//! stores and returns for the same session, provider, model and account without reading it.
//!
//! * [`ThinkingRecorder`] collects the block layout of one response while it streams.
//! * [`prepare`] puts the recorded rounds back into the next request.
//!
//! When the service refuses a request that carried thinking back, the stored state is discarded and,
//! unless the stream was already open, the turn is sent once more without it; see [`refusal`].
//!
//! A round goes back completely unchanged or not at all. When it no longer matches the transcript
//! (compaction, a cut turn, another model or wire surface) it is left out, and the request stays
//! valid without it.
//!
//! The types here that hold signatures or thinking do not derive `Debug`: neither may reach logs.

use base64::Engine as _;
use bcode_model::{
    ContentBlock, MessageRole, ModelMessage, ModelParameters, ModelTurnRequest, ProviderError,
    ProviderErrorCategory, ProviderMetadata, ProviderTurnEvent, ReasoningControl, ToolCall,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Metadata key under which the host stores opaque provider state.
const PROVIDER_STATE_KEY: &str = "provider_state";
/// Version of the persisted [`ThinkingState`]. Other versions are ignored, never guessed.
const STATE_VERSION: u8 = 1;
/// Key that marks a provider extension block as a replayed thinking block of this module.
const EXTENSION_KEY: &str = "bcode.bedrock.thinking";
/// Most tool rounds one conversation retains for replay.
const MAX_RETAINED_ROUNDS: usize = 128;
/// Most bytes of thinking, signatures and text one conversation retains for replay.
const MAX_RETAINED_BYTES: usize = 512 * 1024;

/// Wire surface that produced a round.
///
/// The surfaces encode redacted thinking differently, so a round returns only where it came from.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingSurface {
    /// Bedrock Converse.
    Converse,
    /// Anthropic Messages, through Bedrock Runtime or Mantle.
    Messages,
}

/// Opaque state the host stores between requests.
#[derive(Serialize, Deserialize)]
struct ThinkingState {
    version: u8,
    surface: ThinkingSurface,
    model_id: String,
    rounds: Vec<Round>,
}

/// The layout of one response that called tools.
#[derive(Clone, Serialize, Deserialize)]
struct Round {
    blocks: Vec<Block>,
}

/// One content block of a response.
///
/// The thinking variants serialize to the Anthropic Messages wire form.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// Readable or omitted thinking with its signature.
    Thinking {
        /// Thinking text exactly as received; empty when the provider omitted it.
        thinking: String,
        /// Provider signature over the thinking.
        signature: String,
    },
    /// Thinking the provider returned only in encrypted form.
    RedactedThinking {
        /// Messages: the `data` string as received. Converse: the received bytes as base64.
        data: String,
    },
    /// Assistant text between the other blocks.
    Text {
        /// Text exactly as streamed.
        text: String,
    },
    /// Position of a tool call; the transcript owns its name and arguments.
    ToolUse {
        /// Provider call id.
        id: String,
    },
}

impl Block {
    /// Bytes that count against [`MAX_RETAINED_BYTES`].
    const fn retained_bytes(&self) -> usize {
        match self {
            Self::Thinking {
                thinking,
                signature,
            } => thinking.len() + signature.len(),
            Self::RedactedThinking { data } => data.len(),
            Self::Text { text } => text.len(),
            Self::ToolUse { id } => id.len(),
        }
    }

    const fn is_thinking(&self) -> bool {
        matches!(self, Self::Thinking { .. } | Self::RedactedThinking { .. })
    }
}

impl Round {
    fn retained_bytes(&self) -> usize {
        self.blocks.iter().map(Block::retained_bytes).sum()
    }

    fn call_ids(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().filter_map(|block| match block {
            Block::ToolUse { id } => Some(id.as_str()),
            _ => None,
        })
    }

    /// Whether every redacted block still decodes to the bytes that Converse takes.
    fn has_valid_bytes(&self) -> bool {
        self.blocks.iter().all(|block| match block {
            Block::RedactedThinking { data } => base64::engine::general_purpose::STANDARD
                .decode(data)
                .is_ok(),
            _ => true,
        })
    }

    fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Whether a model can return signed Claude thinking.
///
/// An ARN of an inference profile or a provisioned model does not name the model behind it, so it
/// counts as a possible Claude model.
pub fn may_be_claude(model_id: &str) -> bool {
    let model_id = model_id.trim().to_ascii_lowercase();
    model_id.contains("claude")
        || model_id.contains("anthropic.")
        || model_id.starts_with("arn:") && !model_id.contains(":foundation-model/")
}

/// The replayed thinking block held by a content block, if [`prepare`] put one there.
pub fn thinking_block(content: &ContentBlock) -> Option<Block> {
    let ContentBlock::ProviderExtension { value } = content else {
        return None;
    };
    Block::deserialize(value.get(EXTENSION_KEY)?)
        .ok()
        .filter(Block::is_thinking)
}

fn load_rounds(request: &ModelTurnRequest, surface: ThinkingSurface, model_id: &str) -> Vec<Round> {
    request
        .conversation_reuse
        .provider_state
        .as_ref()
        .and_then(|state| ThinkingState::deserialize(state).ok())
        .filter(|state| {
            state.version == STATE_VERSION && state.surface == surface && state.model_id == model_id
        })
        .map_or_default(|state| state.rounds)
        .into_iter()
        .filter(|round| surface != ThinkingSurface::Converse || round.has_valid_bytes())
        .collect()
}

/// The request to encode for `model_id`: with the recorded thinking back in its place, and valid
/// where recorded thinking is missing.
///
/// With a thinking budget Claude refuses to go on after a tool call unless the thinking that began
/// the tool loop is there. A request that lost it goes out without thinking. Adaptive thinking has
/// no such rule. A request that does not ask for thinking carries none back.
pub fn prepare<'a>(
    request: &'a ModelTurnRequest,
    surface: ThinkingSurface,
    model_id: &str,
) -> Cow<'a, ModelTurnRequest> {
    let adaptive = request.parameters.reasoning_control == Some(ReasoningControl::Adaptive);
    if !adaptive && crate::resolve_reasoning_budget_tokens(&request.parameters).is_none() {
        return Cow::Borrowed(request);
    }
    let mut prepared = Cow::Borrowed(request);
    let rounds = load_rounds(request, surface, model_id);
    if !rounds.is_empty() {
        let owned = prepared.to_mut();
        owned.messages = insert_rounds(std::mem::take(&mut owned.messages), &rounds);
    }
    if !adaptive
        && may_be_claude(model_id)
        && tool_loop_start(&prepared.messages).is_some_and(|start| {
            prepared.messages[start]
                .content
                .first()
                .is_none_or(|first| thinking_block(first).is_none())
        })
    {
        disable_thinking(&mut prepared.to_mut().parameters);
    }
    prepared
}

/// How the service refused a request that replayed thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayRefusal {
    /// It refused the request itself. Nothing was produced, so the turn can be sent once more.
    BeforeStream,
    /// It failed the open stream as invalid. Output may be out already, so nothing is sent again.
    DuringStream,
}

/// Whether `error` refuses as invalid a request that carried thinking back.
///
/// The service does not say in a stable way which block it objects to, so every refusal as invalid
/// counts, as long as the refused request really held replayed thinking. The error code names the
/// wire surface, because a Converse turn can end on the Messages surface.
pub fn refusal(
    request: &ModelTurnRequest,
    model_ids: &[String],
    error: &ProviderError,
) -> Option<ReplayRefusal> {
    if error.category != ProviderErrorCategory::InvalidRequest {
        return None;
    }
    let (surface, refusal) = match error.code.as_str() {
        "bedrock_request_failed" => (ThinkingSurface::Converse, ReplayRefusal::BeforeStream),
        "bedrock_messages_request_failed" => {
            (ThinkingSurface::Messages, ReplayRefusal::BeforeStream)
        }
        "bedrock_mantle_http_error"
            if error
                .sources
                .iter()
                .any(|source| matches!(source.code.as_deref(), Some("400" | "422"))) =>
        {
            (ThinkingSurface::Messages, ReplayRefusal::BeforeStream)
        }
        "bedrock_stream_failed" => (ThinkingSurface::Converse, ReplayRefusal::DuringStream),
        "bedrock_messages_stream_failed" | "bedrock_anthropic_invalid_request_error" => {
            (ThinkingSurface::Messages, ReplayRefusal::DuringStream)
        }
        _ => return None,
    };
    model_ids
        .iter()
        .any(|model_id| {
            prepare(request, surface, model_id)
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| thinking_block(block).is_some())
        })
        .then_some(refusal)
}

/// The event that makes the host forget all recorded thinking of the conversation.
///
/// Not only the open tool loop: the refused block may as well belong to an earlier one.
pub fn discarded_state() -> ProviderTurnEvent {
    state_event("{}".to_owned())
}

fn state_event(value: String) -> ProviderTurnEvent {
    ProviderTurnEvent::ProviderMetadata {
        metadata: ProviderMetadata {
            key: PROVIDER_STATE_KEY.to_owned(),
            value,
        },
    }
}

fn disable_thinking(parameters: &mut ModelParameters) {
    parameters.reasoning_budget_tokens = None;
    parameters.reasoning_effort = None;
    parameters.reasoning_effort_value = None;
}

fn insert_rounds(messages: Vec<ModelMessage>, rounds: &[Round]) -> Vec<ModelMessage> {
    let by_call = rounds
        .iter()
        .filter_map(|round| Some((round.call_ids().next()?, round)))
        .collect::<BTreeMap<_, _>>();
    let mut output = Vec::with_capacity(messages.len());
    for message in messages {
        let round = tool_calls(&message)
            .next()
            .and_then(|call| by_call.get(call.id.as_str()));
        let message = match round {
            Some(round) => insert_round(&mut output, message, round),
            None => message,
        };
        output.push(message);
    }
    output
}

/// Rebuild one response in its original block order.
///
/// The transcript keeps the text of a response in its own assistant messages before the calls;
/// those become part of the rebuilt message. Unless calls and text are exactly the recorded ones,
/// the message is returned as it is.
fn insert_round(
    preceding: &mut Vec<ModelMessage>,
    message: ModelMessage,
    round: &Round,
) -> ModelMessage {
    if !tool_calls(&message)
        .map(|call| call.id.as_str())
        .eq(round.call_ids())
    {
        return message;
    }
    let recorded_text = round.text();
    let mut start = preceding.len();
    let mut text = message_text(&message);
    while text.len() < recorded_text.len() && start > 0 && is_assistant_text(&preceding[start - 1])
    {
        start -= 1;
        text.insert_str(0, &message_text(&preceding[start]));
    }
    if text != recorded_text {
        return message;
    }
    let cache_point = preceding[start..]
        .iter()
        .chain(std::iter::once(&message))
        .flat_map(|message| &message.content)
        .rfind(|block| matches!(block, ContentBlock::CachePoint { .. }))
        .cloned();
    preceding.truncate(start);
    let mut calls = message
        .content
        .into_iter()
        .filter(|block| matches!(block, ContentBlock::ToolCall { .. }));
    let content = round
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Thinking { .. } | Block::RedactedThinking { .. } => {
                Some(ContentBlock::ProviderExtension {
                    value: serde_json::json!({ EXTENSION_KEY: block }),
                })
            }
            // Claude refuses text blocks that hold only whitespace, even its own.
            Block::Text { text } => {
                (!text.trim().is_empty()).then(|| ContentBlock::Text { text: text.clone() })
            }
            Block::ToolUse { .. } => calls.next(),
        })
        .chain(cache_point)
        .collect();
    ModelMessage {
        role: MessageRole::Assistant,
        content,
    }
}

fn tool_calls(message: &ModelMessage) -> impl Iterator<Item = &ToolCall> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolCall { call } if message.role == MessageRole::Assistant => Some(call),
        _ => None,
    })
}

fn message_text(message: &ModelMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn is_assistant_text(message: &ModelMessage) -> bool {
    message.role == MessageRole::Assistant
        && message.content.iter().all(|block| {
            matches!(
                block,
                ContentBlock::Text { .. } | ContentBlock::CachePoint { .. }
            )
        })
}

/// Index of the assistant message that began the tool loop the request continues, if it does.
///
/// Text the user adds after the last tool results does not end the loop, because it joins the
/// results in one user turn. Text before that does: the assistant began anew after it.
fn tool_loop_start(messages: &[ModelMessage]) -> Option<usize> {
    let mut start = None;
    let mut in_loop = false;
    for (index, message) in messages.iter().enumerate().rev() {
        match message.role {
            MessageRole::Assistant if in_loop => start = Some(index),
            MessageRole::Assistant => return None,
            MessageRole::User | MessageRole::Tool if holds_tool_result(message) => in_loop = true,
            MessageRole::User | MessageRole::Tool if in_loop => break,
            MessageRole::System | MessageRole::User | MessageRole::Tool => {}
        }
    }
    start
}

fn holds_tool_result(message: &ModelMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// Collects the block layout of one streamed response and turns it into the next provider state.
///
/// The default recorder records nothing.
#[derive(Default)]
pub struct ThinkingRecorder {
    target: Option<RecordingTarget>,
    blocks: BTreeMap<u32, Block>,
    /// Converse redacted thinking, which may arrive in several parts; encoded at the end.
    redacted_bytes: BTreeMap<u32, Vec<u8>>,
}

struct RecordingTarget {
    surface: ThinkingSurface,
    model_id: String,
    /// Earlier rounds that the transcript still holds.
    earlier: Vec<Round>,
    /// First call of the open tool loop; its round is never evicted.
    loop_start_call: Option<String>,
}

impl std::fmt::Debug for ThinkingRecorder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ThinkingRecorder")
            .field("blocks", &self.blocks.len())
            .finish_non_exhaustive()
    }
}

impl ThinkingRecorder {
    /// A recorder for the response to `request`. It records nothing when the host keeps no provider
    /// state for the request or the model cannot be Claude.
    #[must_use]
    pub fn new(request: &ModelTurnRequest, surface: ThinkingSurface, model_id: &str) -> Self {
        if !request.conversation_reuse.mode.is_enabled() || !may_be_claude(model_id) {
            return Self::default();
        }
        let present = request
            .messages
            .iter()
            .flat_map(tool_calls)
            .map(|call| call.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut earlier = load_rounds(request, surface, model_id);
        earlier.retain(|round| round.call_ids().all(|id| present.contains(id)));
        let loop_start_call = tool_loop_start(&request.messages).and_then(|start| {
            request.messages[start..]
                .iter()
                .flat_map(tool_calls)
                .next()
                .map(|call| call.id.clone())
        });
        Self {
            target: Some(RecordingTarget {
                surface,
                model_id: model_id.to_owned(),
                earlier,
                loop_start_call,
            }),
            blocks: BTreeMap::new(),
            redacted_bytes: BTreeMap::new(),
        }
    }

    /// Record streamed assistant text of the block at `index`.
    pub fn text(&mut self, index: u32, delta: &str) {
        if self.target.is_none() || delta.is_empty() {
            return;
        }
        if let Block::Text { text } = self.blocks.entry(index).or_insert_with(|| Block::Text {
            text: String::new(),
        }) {
            text.push_str(delta);
        }
    }

    /// Record the start of the host tool call at `index`.
    pub fn tool_use(&mut self, index: u32, id: &str) {
        if self.target.is_some() {
            self.blocks
                .insert(index, Block::ToolUse { id: id.to_owned() });
        }
    }

    /// Record streamed thinking text and signature of the block at `index`. Both may be empty.
    pub fn thinking(&mut self, index: u32, thinking_delta: &str, signature_delta: &str) {
        if self.target.is_none() {
            return;
        }
        if let Block::Thinking {
            thinking,
            signature,
        } = self.blocks.entry(index).or_insert_with(|| Block::Thinking {
            thinking: String::new(),
            signature: String::new(),
        }) {
            thinking.push_str(thinking_delta);
            signature.push_str(signature_delta);
        }
    }

    /// Record the redacted thinking of the block at `index` as received on the Messages surface.
    pub fn redacted(&mut self, index: u32, data: &str) {
        if self.target.is_some() {
            self.blocks.insert(
                index,
                Block::RedactedThinking {
                    data: data.to_owned(),
                },
            );
        }
    }

    /// Record streamed redacted thinking bytes of the block at `index` on the Converse surface.
    pub fn redacted_bytes(&mut self, index: u32, delta: &[u8]) {
        if self.target.is_some() {
            self.redacted_bytes
                .entry(index)
                .or_default()
                .extend_from_slice(delta);
        }
    }

    /// The state to store once the tool calls of the response are complete.
    ///
    /// Returns `None` when there is nothing to send back: the response called no tool, had no
    /// thinking, or held thinking without a signature, which the provider would refuse.
    pub fn finish(&mut self) -> Option<ProviderTurnEvent> {
        for (index, bytes) in std::mem::take(&mut self.redacted_bytes) {
            self.redacted(
                index,
                &base64::engine::general_purpose::STANDARD.encode(bytes),
            );
        }
        let target = self.target.take()?;
        let round = Round {
            blocks: std::mem::take(&mut self.blocks).into_values().collect(),
        };
        let returnable = round.call_ids().next().is_some()
            && round.blocks.iter().any(Block::is_thinking)
            && round.blocks.iter().all(|block| match block {
                Block::Thinking { signature, .. } => !signature.is_empty(),
                Block::RedactedThinking { data } => !data.is_empty(),
                Block::Text { .. } | Block::ToolUse { .. } => true,
            });
        if !returnable {
            return None;
        }
        let state = ThinkingState {
            version: STATE_VERSION,
            surface: target.surface,
            model_id: target.model_id,
            rounds: retained_rounds(target.earlier, round, target.loop_start_call.as_deref()),
        };
        Some(state_event(serde_json::to_string(&state).ok()?))
    }
}

/// The rounds to keep after `latest`.
///
/// Rounds stay in place while the conversation grows, so that the request prefix and with it the
/// prompt cache stay stable. When a bound is exceeded, the oldest rounds go until half of each
/// bound is free, which keeps such prefix changes rare. The round that began the open tool loop
/// stays, because the API needs it until the loop ends.
fn retained_rounds(
    mut earlier: Vec<Round>,
    latest: Round,
    loop_start_call: Option<&str>,
) -> Vec<Round> {
    let mut count = earlier.len() + 1;
    let mut bytes = earlier
        .iter()
        .chain(std::iter::once(&latest))
        .map(Round::retained_bytes)
        .sum::<usize>();
    if count > MAX_RETAINED_ROUNDS || bytes > MAX_RETAINED_BYTES {
        earlier.retain(|round| {
            let keep = count <= MAX_RETAINED_ROUNDS / 2 && bytes <= MAX_RETAINED_BYTES / 2
                || loop_start_call.is_some_and(|start| round.call_ids().any(|id| id == start));
            if !keep {
                count -= 1;
                bytes -= round.retained_bytes();
            }
            keep
        });
    }
    earlier.push(latest);
    earlier
}

#[cfg(test)]
mod tests;
