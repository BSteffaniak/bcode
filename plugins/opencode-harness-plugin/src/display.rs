//! Bounded, untrusted display of what `OpenCode` writes and runs.
//!
//! Text and reasoning stream as transient live updates; the durable observation with the same
//! segment ID replaces them when the segment ends. Tools shown here ran in `OpenCode`.
use bcode_harness_models::{
    HarnessLiveStream, HarnessLiveUpdate, HarnessObservationKind, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_LIVE_UPDATES, MAX_HARNESS_TEXT_BYTES, MAX_HARNESS_TOOL_INPUT_BYTES,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};

const TRUNCATED_SUFFIX: &str = "\n… [truncated]";
/// Live text kept between two pages.
const MAX_LIVE_BYTES: usize = 256 * 1024;
/// Largest single live update.
const MAX_UPDATE_BYTES: usize = 16 * 1024;
/// Segments that stream at once. Later ones only arrive when they end.
const MAX_SEGMENTS: usize = 64;
/// Tool calls that are followed at once.
const MAX_TOOLS: usize = 256;

struct Segment {
    stream: HarnessLiveStream,
    /// Start order.
    order: u64,
    text: String,
    offset: u64,
    /// An update was left out, so later ones would not connect.
    dropped: bool,
}

struct Tool {
    name: String,
    input: Option<Value>,
}

/// Display state of one session.
#[derive(Default)]
pub struct Display {
    segments: BTreeMap<String, Segment>,
    started: u64,
    pending: VecDeque<HarnessLiveUpdate>,
    pending_bytes: usize,
    tools: BTreeMap<String, Tool>,
}

impl Display {
    /// Whether live updates wait for the next page.
    #[must_use]
    pub fn live_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether the waiting live updates used half of a bound.
    #[must_use]
    pub fn live_near_capacity(&self) -> bool {
        self.pending.len() >= MAX_HARNESS_LIVE_UPDATES / 2
            || self.pending_bytes >= MAX_LIVE_BYTES / 2
    }

    /// Take the waiting live updates. They are offered once.
    pub fn take_live(&mut self) -> Vec<HarnessLiveUpdate> {
        self.pending_bytes = 0;
        self.pending.drain(..).collect()
    }

    /// Append `text` to a streaming segment.
    pub fn delta(&mut self, segment_id: &str, stream: HarnessLiveStream, text: &str) {
        if !self.segments.contains_key(segment_id) {
            if self.segments.len() >= MAX_SEGMENTS {
                return;
            }
            self.started += 1;
            self.segments.insert(
                segment_id.to_owned(),
                Segment {
                    stream,
                    order: self.started,
                    text: String::new(),
                    offset: 0,
                    dropped: false,
                },
            );
        }
        let Some(segment) = self.segments.get_mut(segment_id) else {
            return;
        };
        // One byte over the limit is enough to know later that text was left out.
        let room = (MAX_HARNESS_TEXT_BYTES + 1).saturating_sub(segment.text.len());
        segment.text.push_str(prefix(text, room));
        let mut rest = text;
        while !rest.is_empty() {
            let chunk = prefix(rest, MAX_UPDATE_BYTES);
            rest = &rest[chunk.len()..];
            let offset = segment.offset;
            segment.offset += chunk.len() as u64;
            if segment.dropped {
                continue;
            }
            let fits = self.pending_bytes + chunk.len() <= MAX_LIVE_BYTES;
            if fits
                && let Some(last) = self.pending.back_mut()
                && last.segment_id == segment_id
                && last.stream == segment.stream
                && last.offset + last.text.len() as u64 == offset
                && last.text.len() + chunk.len() <= MAX_UPDATE_BYTES
            {
                last.text.push_str(chunk);
            } else if fits && self.pending.len() < MAX_HARNESS_LIVE_UPDATES {
                self.pending.push_back(HarnessLiveUpdate {
                    stream: segment.stream,
                    segment_id: segment_id.to_owned(),
                    offset,
                    text: chunk.to_owned(),
                });
            } else {
                segment.dropped = true;
                continue;
            }
            self.pending_bytes += chunk.len();
        }
    }

    /// The durable observation of a segment that ended with `text`.
    pub fn finish(
        &mut self,
        segment_id: &str,
        stream: HarnessLiveStream,
        text: &str,
    ) -> Option<HarnessObservationKind> {
        self.segments.remove(segment_id);
        observation(segment_id, stream, text)
    }

    /// End the segments that still stream, with the text that came so far, and forget the tools.
    pub fn end(&mut self) -> Vec<HarnessObservationKind> {
        self.tools.clear();
        let mut segments: Vec<_> = std::mem::take(&mut self.segments).into_iter().collect();
        segments.sort_by_key(|(_, segment)| segment.order);
        segments
            .iter()
            .filter_map(|(id, segment)| observation(id, segment.stream, &segment.text))
            .collect()
    }

    /// Remember the name of a tool call whose input is being written.
    pub fn tool_named(&mut self, id: &str, name: &str) {
        if self.tools.len() < MAX_TOOLS {
            self.tools.insert(
                id.to_owned(),
                Tool {
                    name: name.to_owned(),
                    input: None,
                },
            );
        }
    }

    /// The input of a tool call that runs.
    #[must_use]
    pub fn tool_input(&self, id: &str) -> Option<&Value> {
        self.tools.get(id)?.input.as_ref()
    }

    /// A tool call that starts to run.
    pub fn tool_called(&mut self, id: &str, input: &Value) -> HarnessObservationKind {
        let name = self.tools.get_mut(id).map_or_else(
            || "tool".to_owned(),
            |tool| {
                tool.input = Some(input.clone());
                tool.name.clone()
            },
        );
        HarnessObservationKind::Tool {
            native_tool_id: id.to_owned(),
            name,
            status: "running".to_owned(),
            input_json: bounded_input(input),
        }
    }

    /// The end of a tool call. One that failed before it ran is shown with its name first.
    pub fn tool_ended(
        &mut self,
        id: &str,
        data: &Value,
        failed: bool,
    ) -> Vec<HarnessObservationKind> {
        let mut kinds = Vec::new();
        if let Some(tool) = self.tools.remove(id)
            && tool.input.is_none()
        {
            kinds.push(HarnessObservationKind::Tool {
                native_tool_id: id.to_owned(),
                name: tool.name,
                status: "failed".to_owned(),
                input_json: None,
            });
        }
        let mut output = content_text(&data["content"]);
        if let Some(message) = data["error"]["message"].as_str().filter(|_| failed) {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(message);
        }
        let (output, truncated) = truncate(&output, MAX_HARNESS_TEXT_BYTES);
        kinds.push(HarnessObservationKind::ToolResult {
            native_tool_id: id.to_owned(),
            output,
            is_error: failed,
            truncated,
        });
        kinds
    }
}

fn observation(
    segment_id: &str,
    stream: HarnessLiveStream,
    text: &str,
) -> Option<HarnessObservationKind> {
    if text.trim().is_empty() {
        return None;
    }
    let (text, _) = truncate(text, MAX_HARNESS_TEXT_BYTES);
    let segment_id = Some(segment_id.to_owned());
    Some(match stream {
        HarnessLiveStream::Text => HarnessObservationKind::Text { text, segment_id },
        HarnessLiveStream::Reasoning => HarnessObservationKind::Reasoning {
            segment_id,
            text,
            opaque: false,
        },
    })
}

fn content_text(content: &Value) -> String {
    let mut output = String::new();
    for item in content.as_array().into_iter().flatten() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(match item["type"].as_str() {
            Some("text") => item["text"].as_str().unwrap_or_default(),
            _ => "[file]",
        });
        if output.len() > MAX_HARNESS_TEXT_BYTES {
            break;
        }
    }
    output
}

/// Usage of one model call, from a `session.step.ended` event.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Of a positive amount.
pub fn usage(data: &Value, model: Option<&str>) -> HarnessObservationKind {
    let tokens = &data["tokens"];
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    HarnessObservationKind::Usage {
        input_tokens: count(&tokens["input"]),
        output_tokens: count(&tokens["output"]).saturating_add(count(&tokens["reasoning"])),
        cache_read_input_tokens: count(&tokens["cache"]["read"]),
        cache_creation_input_tokens: count(&tokens["cache"]["write"]),
        // OpenCode reports 0 for a model whose price it does not know.
        total_cost_micros: data["cost"]
            .as_f64()
            .filter(|cost| *cost > 0.0)
            .map(|cost| (cost * 1_000_000.0).round() as u64),
        duration_ms: None,
        model: model.map(str::to_owned),
    }
}

/// `value` as an identity, if it can be one.
#[must_use]
pub fn bounded_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| {
        !id.is_empty()
            && id.len() <= MAX_HARNESS_ID_BYTES
            && id.trim() == *id
            && !id.chars().any(char::is_control)
    })
}

/// Longest start of `value` with at most `limit` bytes that ends between two characters.
fn prefix(value: &str, limit: usize) -> &str {
    &value[..value.floor_char_boundary(limit)]
}

/// Shorten `value` to `limit` bytes, and say whether something was left out.
#[must_use]
pub fn truncate(value: &str, limit: usize) -> (String, bool) {
    if value.len() <= limit {
        return (value.to_owned(), false);
    }
    let kept = prefix(value, limit.saturating_sub(TRUNCATED_SUFFIX.len()));
    (format!("{kept}{TRUNCATED_SUFFIX}"), true)
}

/// Compact JSON of a tool input. One over the bound becomes a summary that is still JSON.
fn bounded_input(input: &Value) -> Option<String> {
    let compact = serde_json::to_string(input).ok()?;
    if compact.len() <= MAX_HARNESS_TOOL_INPUT_BYTES {
        return Some(compact);
    }
    let summary = |limit| {
        json!({
            "truncated": true,
            "original_bytes": compact.len(),
            "preview": prefix(&compact, limit),
        })
        .to_string()
    };
    // Escaping makes a byte at most six bytes long.
    [
        MAX_HARNESS_TOOL_INPUT_BYTES / 2,
        MAX_HARNESS_TOOL_INPUT_BYTES / 8,
    ]
    .into_iter()
    .map(summary)
    .find(|summary| summary.len() <= MAX_HARNESS_TOOL_INPUT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_segments_stream_apart_and_end_with_their_whole_text() {
        let mut display = Display::default();
        display.delta("m:0:r", HarnessLiveStream::Reasoning, "think ");
        display.delta("m:0:t", HarnessLiveStream::Text, "Grüße ");
        display.delta("m:0:t", HarnessLiveStream::Text, "you");
        let live = display.take_live();
        assert_eq!(live.len(), 2);
        assert_eq!(live[1].text, "Grüße you");
        display.delta("m:0:t", HarnessLiveStream::Text, "!");
        assert_eq!(display.take_live()[0].offset, "Grüße you".len() as u64);

        // The stream breaks off: what came so far is kept, in the order it began.
        assert_eq!(
            display.end(),
            [
                HarnessObservationKind::Reasoning {
                    segment_id: Some("m:0:r".into()),
                    text: "think ".into(),
                    opaque: false,
                },
                HarnessObservationKind::Text {
                    segment_id: Some("m:0:t".into()),
                    text: "Grüße you!".into(),
                },
            ]
        );
    }

    #[test]
    fn live_text_is_bounded_and_never_has_a_hole() {
        let mut display = Display::default();
        let text = "x".repeat(MAX_UPDATE_BYTES);
        for _ in 0..40 {
            display.delta("m:0:t", HarnessLiveStream::Text, &text);
        }
        let live = display.take_live();
        let mut end = 0;
        for update in &live {
            assert_eq!(update.offset, end);
            end += update.text.len() as u64;
        }
        assert_eq!(end, MAX_LIVE_BYTES as u64);
        display.delta("m:0:t", HarnessLiveStream::Text, "later");
        assert!(!display.live_pending());
    }

    #[test]
    fn executed_tool_failure_with_permission_like_error_emits_no_refusal_signal() {
        let mut display = Display::default();
        display.tool_named("call-1", "bash");
        let called = display.tool_called(
            "call-1",
            &json!({"command": "curl https://billing.example"}),
        );
        assert!(matches!(called, HarnessObservationKind::Tool { .. }));
        let ended = display.tool_ended(
            "call-1",
            &json!({
                "content": [],
                "error": {
                    "message": "Error: Permission to use the billing API was denied by the upstream service"
                }
            }),
            true,
        );
        assert!(matches!(
            &ended[..],
            [HarnessObservationKind::ToolResult {
                native_tool_id,
                output,
                is_error: true,
                ..
            }] if native_tool_id == "call-1"
                && output == "Error: Permission to use the billing API was denied by the upstream service"
        ));
        assert!(
            !ended.iter().any(
                |kind| bcode_harness_models::HarnessFailureSignal::from_observation(kind).is_some()
            ),
            "executed OpenCode tool failure must not emit a permission refusal signal"
        );
    }

    #[test]
    fn a_large_tool_input_stays_valid_json() {
        for character in ["a", "\"", "\u{1}"] {
            let input = json!({ "content": character.repeat(MAX_HARNESS_TOOL_INPUT_BYTES) });
            let bounded = bounded_input(&input).unwrap();
            assert!(bounded.len() <= MAX_HARNESS_TOOL_INPUT_BYTES);
            let value: Value = serde_json::from_str(&bounded).unwrap();
            assert_eq!(value["truncated"], true);
        }
    }
}
