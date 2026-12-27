//! Reasoning of models behind Chat Completions.
//!
//! Compatible servers stream reasoning beside the answer as `reasoning_content` or `reasoning`.
//!
//! * [`ReasoningStream`] turns either form into the normal reasoning activity events.
//! * [`ReplayRecorder`] keeps the reasoning of a response as the plugin's opaque `provider_state`,
//!   which the host stores and returns without reading it.
//! * [`attach`] puts recorded reasoning back on the assistant messages of the next request.
//!
//! Reasoning goes back only when the catalog or a setting names the field for it; see
//! [`ReasoningReplay`]. State is bound to the endpoint and model that produced it.
//!
//! The types here that hold recorded reasoning implement no `Debug`, to keep it out of logs.
//! [`ChatMessage`], which carries it in a request, implements `Debug` and prints it.

use super::{
    ChatMessage, ChatMessageContent, OpenAiCompatibleDialect, ProviderErrorCategory, Settings,
    ToolCallAccumulator, TurnState, catalog_provider_id, provider_error, sha256_prefix, startup,
};
use bcode_model::{
    ContentBlock, ModelTurnRequest, ProviderError, ProviderMetadata, ProviderTurnEvent,
};
use bcode_model_catalog::ModelCatalog;
use bcode_model_catalog_models::{CatalogReasoningField, ModelSupportTarget};
use bcode_session_models::{
    ReasoningActivityEvent, ReasoningActivityStatus, ReasoningContentKind, ReasoningContentRole,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Setting that decides which field carries reasoning back to the server.
pub const REPLAY_SETTING: &str = "reasoning_replay";
/// Metadata key under which the host stores opaque provider state.
const PROVIDER_STATE_KEY: &str = "provider_state";
/// Version of the persisted [`ReplayState`]. Other versions are ignored, never guessed.
const STATE_VERSION: u8 = 1;
/// Most responses whose reasoning one conversation retains.
const MAX_RETAINED_RESPONSES: usize = 128;
/// Most reasoning bytes one conversation retains.
const MAX_RETAINED_BYTES: usize = 512 * 1024;
/// Stands in `reasoning_content` for reasoning that was not recorded. Servers that insist on the
/// field may refuse an empty one like a missing one.
const NO_REASONING: &str = " ";

/// How reasoning goes back to a Chat Completions server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningReplay {
    /// No setting decides; the catalog entry of the model does, and without one nothing goes back.
    Catalog,
    /// Nothing goes back.
    Off,
    /// Reasoning goes back in this field of its assistant message.
    Field(CatalogReasoningField),
    /// The setting holds an unknown value; requests are refused with it.
    Invalid(String),
}

impl ReasoningReplay {
    /// Parse the configured value, if there is one.
    pub fn from_setting(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None | Some("") => Self::Catalog,
            Some("off") => Self::Off,
            Some("reasoning_content") => Self::Field(CatalogReasoningField::ReasoningContent),
            Some("reasoning") => Self::Field(CatalogReasoningField::Reasoning),
            Some(other) => Self::Invalid(other.to_owned()),
        }
    }

    /// The field that carries reasoning back, once the catalog was consulted.
    pub const fn field(&self) -> Option<CatalogReasoningField> {
        match self {
            Self::Field(field) => Some(*field),
            Self::Catalog | Self::Off | Self::Invalid(_) => None,
        }
    }

    /// Refuse a value that names no known way to send reasoning back.
    pub fn validate(&self) -> Result<(), ProviderError> {
        let Self::Invalid(value) = self else {
            return Ok(());
        };
        Err(provider_error(
            "invalid_reasoning_replay",
            ProviderErrorCategory::InvalidRequest,
            format!(
                "unknown {REPLAY_SETTING} value '{value}'; use off, reasoning_content or reasoning"
            ),
        ))
    }
}

/// The replay choice for `model_id`, with the catalog consulted where no setting decides.
pub fn resolve(
    settings: &Settings,
    catalog: Option<&ModelCatalog>,
    model_id: &str,
) -> ReasoningReplay {
    if settings.dialect != OpenAiCompatibleDialect::ChatCompletions {
        return ReasoningReplay::Off;
    }
    if settings.reasoning_replay != ReasoningReplay::Catalog {
        return settings.reasoning_replay.clone();
    }
    catalog_provider_id(settings)
        .zip(catalog)
        .and_then(|(provider_id, catalog)| {
            let target = ModelSupportTarget::new(
                provider_id,
                "api_key",
                settings.dialect.metadata_value(),
                Some("bcode"),
            );
            catalog
                .model(provider_id, model_id)?
                .deployments
                .iter()
                .find(|deployment| deployment.target.matches(&target))?
                .reasoning_replay
        })
        .map_or(ReasoningReplay::Off, ReasoningReplay::Field)
}

/// The catalog, loaded only when [`resolve`] needs it for these settings.
pub fn catalog_for(settings: &Settings) -> Option<ModelCatalog> {
    (settings.dialect == OpenAiCompatibleDialect::ChatCompletions
        && settings.reasoning_replay == ReasoningReplay::Catalog
        && catalog_provider_id(settings).is_some())
    .then(startup::offline_catalog)
    .flatten()
}

/// Reports streamed reasoning text as reasoning activities.
///
/// One activity spans the reasoning between two other kinds of output.
#[derive(Default)]
pub struct ReasoningStream {
    /// Text of the open activity; empty when none is open.
    open: String,
    /// Order of the open or next activity.
    order: u32,
}

impl ReasoningStream {
    /// Report streamed reasoning text.
    pub fn delta(&mut self, turn: &TurnState, text: String) {
        if text.is_empty() {
            return;
        }
        if self.open.is_empty() {
            push(
                turn,
                ReasoningActivityEvent::Started {
                    activity_id: self.activity_id(),
                    order: self.order,
                },
            );
        }
        self.open.push_str(&text);
        push(
            turn,
            ReasoningActivityEvent::PartDelta {
                activity_id: self.activity_id(),
                activity_order: self.order,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 0,
                text,
            },
        );
    }

    /// Complete the open activity, because other output or the end of the response follows it.
    pub fn finish(&mut self, turn: &TurnState) {
        if self.open.is_empty() {
            return;
        }
        push(
            turn,
            ReasoningActivityEvent::PartCompleted {
                activity_id: self.activity_id(),
                activity_order: self.order,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 0,
                text: std::mem::take(&mut self.open),
            },
        );
        push(
            turn,
            ReasoningActivityEvent::Finished {
                activity_id: self.activity_id(),
                activity_order: self.order,
                status: ReasoningActivityStatus::Completed,
            },
        );
        self.order = self.order.saturating_add(1);
    }

    fn activity_id(&self) -> String {
        format!("chat-reasoning-{}", self.order)
    }
}

fn push(turn: &TurnState, event: ReasoningActivityEvent) {
    turn.push(ProviderTurnEvent::ReasoningActivity { event });
}

/// Opaque state the host stores between requests.
#[derive(Serialize, Deserialize)]
struct ReplayState {
    version: u8,
    /// Endpoint and model that produced the reasoning.
    origin: String,
    /// Oldest first.
    responses: Vec<RecordedResponse>,
}

/// The reasoning of one response, and what identifies the response in the transcript.
///
/// A response without reasoning is recorded as well, with empty `reasoning`. Otherwise its message
/// could match a later response with the same text and get the reasoning of that one.
#[derive(Serialize, Deserialize)]
struct RecordedResponse {
    /// Digest of the answer text without surrounding whitespace.
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    call_ids: Vec<String>,
    reasoning: String,
}

fn text_digest(text: &str) -> String {
    sha256_prefix(text.trim().as_bytes(), 32)
}

/// Identity of the endpoint and model that reasoning belongs to.
///
/// The host keeps one state per session, plugin, account and model id, whatever effort, tools or
/// prompt a request has. One plugin serves many endpoints, so the state names its own.
fn origin(settings: &Settings, model_id: &str) -> String {
    let endpoint = settings.base_url.trim_end_matches('/');
    sha256_prefix(format!("{endpoint}\n{model_id}").as_bytes(), 32)
}

fn load(settings: &Settings, request: &ModelTurnRequest, model_id: &str) -> Vec<RecordedResponse> {
    request
        .conversation_reuse
        .provider_state
        .as_ref()
        .and_then(|state| ReplayState::deserialize(state).ok())
        .filter(|state| {
            state.version == STATE_VERSION && state.origin == origin(settings, model_id)
        })
        .map_or_default(|state| state.responses)
}

/// Put recorded reasoning back on the assistant messages it came with.
///
/// The transcript can hold the text of a response in its own message before the tool calls. Such
/// messages become one again, because the server sent one. An assistant message without recorded
/// reasoning gets [`NO_REASONING`] where `reasoning_content` is used: servers that want the field
/// refuse messages that lack it.
pub fn attach(
    settings: &Settings,
    request: &ModelTurnRequest,
    model_id: &str,
    messages: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let Some(field) = settings.reasoning_replay.field() else {
        return messages;
    };
    let mut recorded = load(settings, request, model_id);
    // Without responses whose calls left the transcript, the rest is in the order of the messages.
    recorded.retain(|response| {
        response.call_ids.is_empty()
            || messages
                .iter()
                .any(|message| has_calls(message, &response.call_ids))
    });
    let mut remaining = recorded.as_slice();
    let mut output = Vec::with_capacity(messages.len());
    let mut group = Vec::new();
    for message in messages {
        if message.role != "assistant" {
            attach_group(&mut output, &mut group, &mut remaining);
            output.push(message);
            continue;
        }
        let ends_group = !message.tool_calls.is_empty();
        group.push(message);
        if ends_group {
            attach_group(&mut output, &mut group, &mut remaining);
        }
    }
    attach_group(&mut output, &mut group, &mut remaining);
    for message in &mut output {
        if message.role != "assistant" {
            continue;
        }
        let reasoning = message.reasoning.take().filter(|text| !text.is_empty());
        match field {
            CatalogReasoningField::ReasoningContent => {
                message.reasoning_content =
                    Some(reasoning.unwrap_or_else(|| NO_REASONING.to_owned()));
            }
            CatalogReasoningField::Reasoning => message.reasoning = reasoning,
        }
    }
    output
}

/// Match consecutive assistant messages, of which only the last may call tools.
///
/// Responses and messages are both in order, so a match never goes back before an earlier one, and
/// text alone never matches beyond a response whose calls are still to come.
fn attach_group(
    output: &mut Vec<ChatMessage>,
    group: &mut Vec<ChatMessage>,
    remaining: &mut &[RecordedResponse],
) {
    while !group.is_empty() {
        let found = (1..=group.len()).rev().find_map(|length| {
            let text = group[..length].iter().map(message_text).collect::<String>();
            let digest = text_digest(&text);
            let last = &group[length - 1];
            let position = remaining
                .iter()
                .take_while(|response| !last.tool_calls.is_empty() || response.call_ids.is_empty())
                .position(|response| {
                    response.text == digest && has_calls(last, &response.call_ids)
                })?;
            Some((length, text, position))
        });
        let (mut message, position) = if let Some((length, text, position)) = found {
            let mut matched = group.drain(..length);
            let Some(mut message) = matched.next_back() else {
                return;
            };
            drop(matched);
            message.content = (!text.is_empty()).then_some(ChatMessageContent::Text(text));
            (message, Some(position))
        } else {
            let message = group.remove(0);
            // Call ids alone identify a response whose text the transcript holds differently.
            let position = (!message.tool_calls.is_empty())
                .then(|| {
                    remaining
                        .iter()
                        .position(|response| has_calls(&message, &response.call_ids))
                })
                .flatten();
            (message, position)
        };
        if let Some(position) = position {
            message.reasoning = Some(remaining[position].reasoning.clone());
            *remaining = &remaining[position + 1..];
        }
        output.push(message);
    }
}

fn has_calls(message: &ChatMessage, call_ids: &[String]) -> bool {
    message
        .tool_calls
        .iter()
        .map(|call| &call.id)
        .eq(call_ids.iter())
}

fn message_text(message: &ChatMessage) -> String {
    super::chat_message_text_content(message)
}

/// Collects the reasoning of one streamed response into the next provider state.
///
/// The default recorder records nothing.
#[derive(Default)]
pub struct ReplayRecorder {
    target: Option<RecordingTarget>,
    text: String,
    reasoning: String,
}

struct RecordingTarget {
    origin: String,
    earlier: Vec<RecordedResponse>,
}

impl ReplayRecorder {
    /// A recorder for the response to `request`. It records nothing when reasoning does not go back
    /// or the host keeps no provider state for the request.
    pub fn new(settings: &Settings, request: &ModelTurnRequest, model_id: &str) -> Self {
        if settings.reasoning_replay.field().is_none()
            || !request.conversation_reuse.mode.is_enabled()
            || request
                .metadata
                .contains_key("suppress_provider_reuse_state")
        {
            return Self::default();
        }
        let present = request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolCall { call } => Some(call.id.as_str()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let mut earlier = load(settings, request, model_id);
        earlier.retain(|response| {
            response
                .call_ids
                .iter()
                .all(|id| present.contains(id.as_str()))
        });
        Self {
            target: Some(RecordingTarget {
                origin: origin(settings, model_id),
                earlier,
            }),
            ..Self::default()
        }
    }

    /// Record streamed answer text.
    pub fn text(&mut self, delta: &str) {
        if self.target.is_some() {
            self.text.push_str(delta);
        }
    }

    /// Record streamed reasoning text.
    pub fn reasoning(&mut self, delta: &str) {
        if self.target.is_some() {
            self.reasoning.push_str(delta);
        }
    }

    /// Hand the state to the host once the response ended, unless it left nothing in the
    /// transcript that reasoning could return with.
    pub fn finish(&mut self, turn: &TurnState, tool_calls: &BTreeMap<u32, ToolCallAccumulator>) {
        let Some(target) = self.target.take() else {
            return;
        };
        if self.text.trim().is_empty() && tool_calls.is_empty() {
            return;
        }
        let latest = RecordedResponse {
            text: text_digest(&self.text),
            call_ids: tool_calls
                .values()
                .filter_map(|call| call.id.clone())
                .collect(),
            reasoning: std::mem::take(&mut self.reasoning),
        };
        let state = ReplayState {
            version: STATE_VERSION,
            origin: target.origin,
            responses: retained(target.earlier, latest),
        };
        if let Ok(value) = serde_json::to_string(&state) {
            turn.push(ProviderTurnEvent::ProviderMetadata {
                metadata: ProviderMetadata {
                    key: PROVIDER_STATE_KEY.to_owned(),
                    value,
                },
            });
        }
    }
}

/// The responses to keep after `latest`, which always stays.
///
/// When a bound is exceeded, the oldest go until half of each bound is free. Dropping one changes
/// the request prefix and so costs the prompt cache; doing it in bulk keeps that rare.
fn retained(mut earlier: Vec<RecordedResponse>, latest: RecordedResponse) -> Vec<RecordedResponse> {
    earlier.push(latest);
    let mut bytes = earlier
        .iter()
        .map(|response| response.reasoning.len())
        .sum::<usize>();
    if earlier.len() > MAX_RETAINED_RESPONSES || bytes > MAX_RETAINED_BYTES {
        let mut dropped = 0;
        while dropped + 1 < earlier.len()
            && (earlier.len() - dropped > MAX_RETAINED_RESPONSES / 2
                || bytes > MAX_RETAINED_BYTES / 2)
        {
            bytes -= earlier[dropped].reasoning.len();
            dropped += 1;
        }
        earlier.drain(..dropped);
    }
    earlier
}

#[cfg(test)]
mod tests;
