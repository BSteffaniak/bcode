//! Taking envelopes off the calls that a provider streams.

use std::collections::BTreeMap;

use bcode_model::{ProviderOutputEvent, ProviderTurnEvent, ToolCall};

use super::{CALL_TOOL, OnDemandTools};

/// Argument text kept back while the envelope has not named its tool.
const MAX_UNNAMED_BYTES: usize = 8 * 1024;

/// The open envelopes of one provider response.
///
/// A streamed envelope is published as a call of the real tool with only that tool's argument
/// text, so live views of the call are the same as without envelopes. Its start is held back
/// until the name of the tool has arrived.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeStreams {
    open: BTreeMap<String, Envelope>,
}

#[derive(Debug, Clone, Default)]
struct Envelope {
    reader: EnvelopeReader,
    received: usize,
    started: bool,
    /// Argument text of the real call that was not published yet.
    unpublished: String,
}

/// The tool-call part of a provider event.
enum CallEvent {
    Started { call_id: String, name: String },
    Delta { call_id: String, delta: String },
    Finished { call: ToolCall },
}

impl EnvelopeStreams {
    /// The events to handle in place of `event`.
    pub fn open(
        &mut self,
        tools: &OnDemandTools,
        event: ProviderTurnEvent,
    ) -> Vec<ProviderTurnEvent> {
        let (position, event) = match split(event) {
            Ok(parts) => parts,
            Err(event) => {
                if matches!(*event, ProviderTurnEvent::RetryScheduled { .. }) {
                    self.open.clear();
                }
                return vec![*event];
            }
        };
        self.open_call(tools, event)
            .into_iter()
            .map(|event| join(position, event))
            .collect()
    }

    /// The calls that started and never named their tool, once the response has ended.
    pub fn unnamed(&self) -> impl Iterator<Item = &String> {
        self.open
            .iter()
            .filter(|(_, envelope)| !envelope.started)
            .map(|(call_id, _)| call_id)
    }

    fn open_call(&mut self, tools: &OnDemandTools, event: CallEvent) -> Vec<CallEvent> {
        match event {
            CallEvent::Started { call_id, name } if name == CALL_TOOL => {
                self.open.insert(call_id, Envelope::default());
                Vec::new()
            }
            CallEvent::Delta { call_id, delta } if self.open.contains_key(&call_id) => {
                let Some(envelope) = self.open.get_mut(&call_id) else {
                    return Vec::new();
                };
                envelope.received = envelope.received.saturating_add(delta.len());
                envelope.reader.read(&delta, &mut envelope.unpublished);
                let mut events = Vec::new();
                if !envelope.started {
                    // An endless text without a name must still reach the checks on argument text.
                    let name = match &envelope.reader.name {
                        Some(name) => tools.resolve(name),
                        None if envelope.received > MAX_UNNAMED_BYTES => CALL_TOOL,
                        None => return events,
                    };
                    envelope.started = true;
                    events.push(CallEvent::Started {
                        call_id: call_id.clone(),
                        name: name.to_owned(),
                    });
                }
                if !envelope.unpublished.is_empty() {
                    let delta = std::mem::take(&mut envelope.unpublished);
                    events.push(CallEvent::Delta { call_id, delta });
                }
                events
            }
            CallEvent::Finished { call } => {
                let unstarted = self
                    .open
                    .remove(&call.id)
                    .is_some_and(|envelope| !envelope.started);
                let call = tools.open(call);
                let started = unstarted.then(|| CallEvent::Started {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                });
                started
                    .into_iter()
                    .chain([CallEvent::Finished { call }])
                    .collect()
            }
            event => vec![event],
        }
    }
}

/// The tool-call part of `event` with its output position, or `event` when it has none.
fn split(event: ProviderTurnEvent) -> Result<(Option<u64>, CallEvent), Box<ProviderTurnEvent>> {
    match event {
        ProviderTurnEvent::ToolCallStarted { call_id, name } => {
            Ok((None, CallEvent::Started { call_id, name }))
        }
        ProviderTurnEvent::ToolCallDelta { call_id, delta } => {
            Ok((None, CallEvent::Delta { call_id, delta }))
        }
        ProviderTurnEvent::ToolCallFinished { call } => Ok((None, CallEvent::Finished { call })),
        ProviderTurnEvent::Output { position, event } => {
            let event = match event {
                ProviderOutputEvent::ToolCallStarted { call_id, name } => {
                    CallEvent::Started { call_id, name }
                }
                ProviderOutputEvent::ToolCallDelta { call_id, delta } => {
                    CallEvent::Delta { call_id, delta }
                }
                ProviderOutputEvent::ToolCallFinished { call } => CallEvent::Finished { call },
                event => return Err(Box::new(ProviderTurnEvent::Output { position, event })),
            };
            Ok((Some(position), event))
        }
        event => Err(Box::new(event)),
    }
}

fn join(position: Option<u64>, event: CallEvent) -> ProviderTurnEvent {
    let Some(position) = position else {
        return match event {
            CallEvent::Started { call_id, name } => {
                ProviderTurnEvent::ToolCallStarted { call_id, name }
            }
            CallEvent::Delta { call_id, delta } => {
                ProviderTurnEvent::ToolCallDelta { call_id, delta }
            }
            CallEvent::Finished { call } => ProviderTurnEvent::ToolCallFinished { call },
        };
    };
    let event = match event {
        CallEvent::Started { call_id, name } => {
            ProviderOutputEvent::ToolCallStarted { call_id, name }
        }
        CallEvent::Delta { call_id, delta } => {
            ProviderOutputEvent::ToolCallDelta { call_id, delta }
        }
        CallEvent::Finished { call } => ProviderOutputEvent::ToolCallFinished { call },
    };
    ProviderTurnEvent::Output { position, event }
}

/// Reads the name and the text of the arguments from the JSON text of an envelope as it arrives.
///
/// It only serves live views. The finished call is parsed as a whole.
#[derive(Debug, Clone, Default)]
struct EnvelopeReader {
    depth: usize,
    in_string: bool,
    escaped: bool,
    /// Whether the envelope's current member has reached its value.
    in_value: bool,
    key: String,
    /// The current member name, or the value of `name`, as JSON text.
    literal: String,
    name: Option<String>,
}

impl EnvelopeReader {
    fn read(&mut self, text: &str, arguments: &mut String) {
        for character in text.chars() {
            let inside = self.in_value && self.key == "arguments";
            if self.in_string {
                self.read_in_string(character);
            } else {
                match character {
                    '"' => {
                        self.in_string = true;
                        self.literal.clear();
                    }
                    '{' | '[' => self.depth += 1,
                    '}' | ']' => self.depth = self.depth.saturating_sub(1),
                    ':' if self.depth == 1 => {
                        self.in_value = true;
                        continue;
                    }
                    ',' if self.depth == 1 => self.in_value = false,
                    _ => {}
                }
            }
            if inside && self.in_value && self.depth > 0 {
                arguments.push(character);
            }
        }
    }

    fn read_in_string(&mut self, character: char) {
        // Strings inside the arguments are only passed on.
        let kept = self.depth == 1 && (!self.in_value || self.key == "name");
        if self.escaped {
            self.escaped = false;
        } else if character == '\\' {
            self.escaped = true;
        } else if character == '"' {
            self.in_string = false;
            if kept {
                let text = serde_json::from_str(&format!("\"{}\"", self.literal));
                let text: String = text.unwrap_or_default();
                if self.in_value {
                    self.name = Some(text).filter(|name| !name.is_empty());
                } else {
                    self.key = text;
                }
            }
            return;
        }
        if kept {
            self.literal.push(character);
        }
    }
}
