//! Bounded session transcript capture for feedback reports.
//!
//! Opt-in via `[plugins.config."bcode.feedback"] include_transcript = true`.
//!
//! **Privacy note:** A captured transcript can contain anything the agent has read or written
//! during the session, including source code, file contents, command output, or sensitive data.
//! Capture is off by default and bounded to `max_transcript_bytes`.

use std::fmt::Write as _;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_models::{MAX_TRANSCRIPT_BYTES_LIMIT, OccurrenceTranscript};
use bcode_session_models::{
    MAX_SESSION_HISTORY_READ_EVENTS, SessionEvent, SessionEventKind, SessionHistoryDirection,
    SessionHistoryQuery, SessionId,
};

/// Timeout for reading bounded session history during report capture.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum bytes formatted for any single event line before clipping.
const MAX_EVENT_SNIPPET_BYTES: usize = 8 * 1024;

/// Capture a bounded transcript snapshot around the latest events of `session_id` via the local
/// daemon (non-owning bounded history read).
///
/// Returns `None` when the session cannot be parsed, is unreachable, has no relevant events, or
/// times out. Capturing a transcript never fails or blocks a report.
pub fn capture_for_session(session_id: &str, max_bytes: usize) -> Option<OccurrenceTranscript> {
    let session_id: SessionId = session_id.parse().ok()?;
    let max_bytes = max_bytes.clamp(1, MAX_TRANSCRIPT_BYTES_LIMIT);
    let fut = async move {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let query = SessionHistoryQuery {
            cursor: None,
            limit: MAX_SESSION_HISTORY_READ_EVENTS,
            direction: SessionHistoryDirection::Backward,
        };
        let page = tokio::time::timeout(
            CAPTURE_TIMEOUT,
            client.session_history_page(session_id, query),
        )
        .await
        .ok()?
        .ok()?;
        let had_older = page.next_cursor.is_some();
        format_events_bounded(&page.events, max_bytes, had_older)
    };
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .and_then(|rt| rt.block_on(fut))
    })
    .join()
    .ok()
    .flatten()
}

/// Format `events` (in any order; sorted chronologically by sequence) into a bounded transcript
/// keeping the most recent events around the report up to `max_bytes`.
#[must_use]
pub fn format_events_bounded(
    events: &[SessionEvent],
    max_bytes: usize,
    had_older_pages: bool,
) -> Option<OccurrenceTranscript> {
    let max_bytes = max_bytes.min(MAX_TRANSCRIPT_BYTES_LIMIT);
    if max_bytes == 0 || events.is_empty() {
        return None;
    }
    let mut ordered: Vec<&SessionEvent> = events.iter().collect();
    ordered.sort_by_key(|event| event.sequence);

    let formatted: Vec<(String, bool)> = ordered.into_iter().filter_map(format_event).collect();
    if formatted.is_empty() {
        return None;
    }

    // Keep the newest entries (closest to the report) that fit within `max_bytes`.
    let mut kept = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = had_older_pages;
    for (entry, clipped) in formatted.iter().rev() {
        let sep = usize::from(!kept.is_empty());
        if total_bytes + sep + entry.len() <= max_bytes {
            total_bytes += sep + entry.len();
            kept.push(entry.clone());
            truncated |= *clipped;
        } else {
            truncated = true;
            if kept.is_empty() {
                // Keep the tail of the latest single event so it still fits within `max_bytes`.
                let clipped = tail_utf8(entry, max_bytes);
                if !clipped.is_empty() {
                    kept.push(clipped);
                }
            }
            break;
        }
    }
    if kept.is_empty() {
        return None;
    }
    kept.reverse();
    let event_count = u32::try_from(kept.len()).unwrap_or(u32::MAX);
    let text = kept.join("\n");
    if text.trim().is_empty() {
        return None;
    }
    Some(OccurrenceTranscript::new(
        text,
        truncated,
        Some(event_count),
    ))
}

fn format_event(event: &SessionEvent) -> Option<(String, bool)> {
    let mut line = String::new();
    let clipped;
    match &event.kind {
        SessionEventKind::UserMessage { text, .. } => {
            let (snippet, was_clipped) = clip_utf8(text.trim(), MAX_EVENT_SNIPPET_BYTES);
            clipped = was_clipped;
            let _ = write!(line, "[#{}] user: {snippet}", event.sequence);
        }
        SessionEventKind::AssistantMessage { text } => {
            let (snippet, was_clipped) = clip_utf8(text.trim(), MAX_EVENT_SNIPPET_BYTES);
            clipped = was_clipped;
            let _ = write!(line, "[#{}] assistant: {snippet}", event.sequence);
        }
        SessionEventKind::ToolCallRequested {
            tool_name,
            arguments_json,
            ..
        } => {
            let (snippet, was_clipped) = clip_utf8(arguments_json.trim(), 1024);
            clipped = was_clipped;
            let _ = write!(
                line,
                "[#{}] tool_call {tool_name}: {snippet}",
                event.sequence
            );
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            let status = if record.is_error { "error" } else { "ok" };
            let (snippet, was_clipped) = clip_utf8(record.model_output.trim(), 2048);
            clipped = was_clipped;
            let _ = write!(
                line,
                "[#{}] tool_result {} ({status}): {snippet}",
                event.sequence, record.invocation_id
            );
        }
        SessionEventKind::SystemMessage { text } => {
            let (snippet, was_clipped) = clip_utf8(text.trim(), 1024);
            clipped = was_clipped;
            let _ = write!(line, "[#{}] system: {snippet}", event.sequence);
        }
        SessionEventKind::ModelTurnFinished {
            turn_id,
            outcome,
            message,
        } => {
            let _ = write!(
                line,
                "[#{}] turn {turn_id} finished: {outcome:?}",
                event.sequence
            );
            if let Some(message) = message {
                let (snippet, was_clipped) = clip_utf8(message.trim(), 512);
                clipped = was_clipped;
                let _ = write!(line, " — {snippet}");
            } else {
                clipped = false;
            }
        }
        _ => return None,
    }
    Some((line, clipped))
}

fn clip_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use bcode_session_models::{
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, ModelTurnOutcome,
        ToolInvocationResultRecord, TurnAdmissionMetadata,
    };

    use super::*;

    fn event(sequence: u64, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence * 1000,
            session_id: SessionId::new(),
            provenance: None,
            kind,
        }
    }

    #[test]
    fn keeps_newest_events_within_byte_limit_and_marks_truncation() {
        let events = vec![
            event(
                1,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "first old prompt with lots of text".into(),
                    admission: TurnAdmissionMetadata::default(),
                },
            ),
            event(
                2,
                SessionEventKind::AssistantMessage {
                    text: "middle reply".into(),
                },
            ),
            event(
                3,
                SessionEventKind::ToolCallRequested {
                    tool_call_id: "tc-1".into(),
                    producer_plugin_id: None,
                    tool_name: "page_create".into(),
                    arguments_json: "{}".into(),
                    working_directory: None,
                },
            ),
        ];
        let full = format_events_bounded(&events, 4096, false).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.events, Some(3));
        assert!(full.text.contains("first old prompt"));
        assert!(full.text.contains("page_create"));

        // Tight limit drops older events and keeps the newest around the report.
        let small = format_events_bounded(&events, 60, false).unwrap();
        assert!(small.truncated);
        assert!(small.text.len() <= 60);
        assert!(small.text.contains("page_create"));
        assert!(!small.text.contains("first old prompt"));
    }

    #[test]
    fn per_event_clipping_sets_truncated_even_below_overall_budget() {
        let budget = 64 * 1024;

        // 12 KiB assistant message clipped to 8 KiB fits comfortably inside 64 KiB budget.
        let big_assistant = event(
            1,
            SessionEventKind::AssistantMessage {
                text: "a".repeat(12 * 1024),
            },
        );
        let assistant_tx = format_events_bounded(&[big_assistant], budget, false).unwrap();
        assert!(assistant_tx.text.len() < budget);
        assert_eq!(assistant_tx.events, Some(1));
        assert!(
            assistant_tx.truncated,
            "12 KiB assistant message clipped to 8 KiB must mark transcript truncated"
        );

        // 12 KiB user message clipped to 8 KiB.
        let big_user = event(
            2,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "u".repeat(12 * 1024),
                admission: TurnAdmissionMetadata::default(),
            },
        );
        let user_tx = format_events_bounded(&[big_user], budget, false).unwrap();
        assert!(user_tx.text.len() < budget);
        assert!(user_tx.truncated);

        // 4 KiB tool result clipped to 2 KiB.
        let big_tool_result = event(
            3,
            SessionEventKind::ToolInvocationResultRecorded {
                record: ToolInvocationResultRecord {
                    invocation_id: "inv-1".into(),
                    model_output: "r".repeat(4 * 1024),
                    is_error: false,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            },
        );
        let tool_result_tx = format_events_bounded(&[big_tool_result], budget, false).unwrap();
        assert!(tool_result_tx.text.len() < budget);
        assert!(
            tool_result_tx.truncated,
            "4 KiB tool result clipped to 2 KiB must mark transcript truncated"
        );

        // 2 KiB tool call args clipped to 1 KiB.
        let big_tool_call = event(
            4,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "tc-big".into(),
                producer_plugin_id: None,
                tool_name: "shell.run".into(),
                arguments_json: "x".repeat(2 * 1024),
                working_directory: None,
            },
        );
        let tool_call_tx = format_events_bounded(&[big_tool_call], budget, false).unwrap();
        assert!(tool_call_tx.text.len() < budget);
        assert!(tool_call_tx.truncated);

        // 2 KiB system message clipped to 1 KiB and 1 KiB turn-finished message clipped to 512 B.
        let big_system = event(
            5,
            SessionEventKind::SystemMessage {
                text: "s".repeat(2 * 1024),
            },
        );
        assert!(
            format_events_bounded(&[big_system], budget, false)
                .unwrap()
                .truncated
        );

        let big_turn = event(
            6,
            SessionEventKind::ModelTurnFinished {
                turn_id: "turn-6".into(),
                outcome: ModelTurnOutcome::Error,
                message: Some("m".repeat(1024)),
            },
        );
        assert!(
            format_events_bounded(&[big_turn], budget, false)
                .unwrap()
                .truncated
        );
    }

    #[test]
    fn per_event_utf8_boundary_clipping_and_unclipped_controls() {
        let budget = 64 * 1024;

        // Multi-byte UTF-8 straddling the 8 KiB message boundary: 8190 ASCII bytes + 4-byte emoji
        // = 8194 bytes (> 8192) must back up to char boundary (8190) and set `truncated = true`.
        let mut boundary_msg = "a".repeat(MAX_EVENT_SNIPPET_BYTES - 2);
        boundary_msg.push('🦀');
        assert_eq!(boundary_msg.len(), MAX_EVENT_SNIPPET_BYTES + 2);
        let clipped_utf8_msg = format_events_bounded(
            &[event(
                1,
                SessionEventKind::AssistantMessage { text: boundary_msg },
            )],
            budget,
            false,
        )
        .unwrap();
        assert!(clipped_utf8_msg.truncated);
        assert!(!clipped_utf8_msg.text.contains('🦀'));
        assert!(clipped_utf8_msg.text.ends_with("aaaa"));

        // Multi-byte UTF-8 straddling the 2 KiB tool-result boundary: 2046 ASCII + 3-byte CJK
        // = 2049 bytes (> 2048) must back up to char boundary and set `truncated = true`.
        let mut boundary_tool = "t".repeat(2046);
        boundary_tool.push('漢');
        let clipped_utf8_tool = format_events_bounded(
            &[event(
                2,
                SessionEventKind::ToolInvocationResultRecorded {
                    record: ToolInvocationResultRecord {
                        invocation_id: "inv-utf8".into(),
                        model_output: boundary_tool,
                        is_error: true,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            )],
            budget,
            false,
        )
        .unwrap();
        assert!(clipped_utf8_tool.truncated);
        assert!(!clipped_utf8_tool.text.contains('漢'));

        // Unclipped controls: exact-boundary ASCII and multi-byte UTF-8 messages & tool results
        // within their per-event limits and overall budget must keep `truncated == false`.
        let mut exact_utf8_msg = "b".repeat(MAX_EVENT_SNIPPET_BYTES - 4);
        exact_utf8_msg.push('🦀');
        assert_eq!(exact_utf8_msg.len(), MAX_EVENT_SNIPPET_BYTES);

        let mut exact_utf8_tool = "r".repeat(2045);
        exact_utf8_tool.push('漢');
        assert_eq!(exact_utf8_tool.len(), 2048);

        let unclipped = format_events_bounded(
            &[
                event(
                    1,
                    SessionEventKind::AssistantMessage {
                        text: exact_utf8_msg,
                    },
                ),
                event(
                    2,
                    SessionEventKind::ToolInvocationResultRecorded {
                        record: ToolInvocationResultRecord {
                            invocation_id: "inv-exact".into(),
                            model_output: exact_utf8_tool,
                            is_error: false,
                            presentation: None,
                            result: None,
                            content: Vec::new(),
                        },
                    },
                ),
            ],
            budget,
            false,
        )
        .unwrap();
        assert!(
            !unclipped.truncated,
            "exact-boundary unclipped UTF-8 events must not mark transcript truncated"
        );
        assert_eq!(unclipped.events, Some(2));
        assert!(unclipped.text.contains('🦀'));
        assert!(unclipped.text.contains('漢'));
    }
}
