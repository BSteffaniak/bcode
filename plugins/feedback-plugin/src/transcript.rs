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

    let formatted: Vec<String> = ordered.into_iter().filter_map(format_event).collect();
    if formatted.is_empty() {
        return None;
    }

    // Keep the newest entries (closest to the report) that fit within `max_bytes`.
    let mut kept = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = had_older_pages;
    for entry in formatted.iter().rev() {
        let sep = usize::from(!kept.is_empty());
        if total_bytes + sep + entry.len() <= max_bytes {
            total_bytes += sep + entry.len();
            kept.push(entry.clone());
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

fn format_event(event: &SessionEvent) -> Option<String> {
    let mut line = String::new();
    match &event.kind {
        SessionEventKind::UserMessage { text, .. } => {
            let _ = write!(
                line,
                "[#{}] user: {}",
                event.sequence,
                clip_utf8(text.trim(), MAX_EVENT_SNIPPET_BYTES)
            );
        }
        SessionEventKind::AssistantMessage { text } => {
            let _ = write!(
                line,
                "[#{}] assistant: {}",
                event.sequence,
                clip_utf8(text.trim(), MAX_EVENT_SNIPPET_BYTES)
            );
        }
        SessionEventKind::ToolCallRequested {
            tool_name,
            arguments_json,
            ..
        } => {
            let _ = write!(
                line,
                "[#{}] tool_call {tool_name}: {}",
                event.sequence,
                clip_utf8(arguments_json.trim(), 1024)
            );
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            let status = if record.is_error { "error" } else { "ok" };
            let _ = write!(
                line,
                "[#{}] tool_result {} ({status}): {}",
                event.sequence,
                record.invocation_id,
                clip_utf8(record.model_output.trim(), 2048)
            );
        }
        SessionEventKind::SystemMessage { text } => {
            let _ = write!(
                line,
                "[#{}] system: {}",
                event.sequence,
                clip_utf8(text.trim(), 1024)
            );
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
                let _ = write!(line, " — {}", clip_utf8(message.trim(), 512));
            }
        }
        _ => return None,
    }
    Some(line)
}

fn clip_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, TurnAdmissionMetadata,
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
}
