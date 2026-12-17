//! One replaceable, read-only child peek. Only accepted pages advance the per-child cursor.

use std::collections::VecDeque;

use bcode_client::{BcodeClient, ClientError};
use bcode_session_models::{
    ProjectionHistoryPage, ProjectionWindowAnchor, ProjectionWindowDirection,
    ProjectionWindowLimits, ProjectionWindowRequest, ProjectionWindowTarget, SessionId,
    SessionProjectionKind,
};
use bcode_session_view::navigation::SessionNavigationKey;
use bcode_session_view_models::TranscriptViewItemKind;

use super::BmuxApp;

const ITEMS: usize = 16;
const EVENTS: usize = 128;
const OUTPUT_BYTES: usize = 1024;

/// Identifies a child preview and its starting cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekRequest {
    root: SessionId,
    child: SessionNavigationKey,
    nonce: SessionId,
    since: Option<u64>,
}

/// Projected preview text and the resulting cursor.
#[derive(Debug, Clone)]
pub struct Preview {
    end: Option<u64>,
    text: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct PreviewState {
    active: Option<(PeekRequest, Option<String>)>,
    cursors: VecDeque<(SessionNavigationKey, u64)>,
}

impl BmuxApp {
    fn preview_target(&self) -> Option<SessionNavigationKey> {
        let id = self.selected_monitor_session()?;
        self.child_summaries
            .iter()
            .find(|s| {
                s.id == id
                    && Some(id) != self.session_id
                    && !s
                        .location
                        .as_ref()
                        .is_some_and(|location| location.ambiguous)
            })
            .map(SessionNavigationKey::from_summary)
    }

    /// Start a new read, invalidating even a previous read of the same row.
    pub(crate) fn begin_workspace_preview(&mut self, root: SessionId) -> Option<PeekRequest> {
        self.clear_workspace_preview();
        if self.session_id != Some(root) {
            return None;
        }
        let child = self.preview_target()?;
        let since = self
            .preview
            .cursors
            .iter()
            .find(|(key, _)| key == &child)
            .map(|(_, end)| *end);
        let request = PeekRequest {
            root,
            child,
            nonce: SessionId::new(),
            since,
        };
        self.preview.active = Some((request.clone(), None));
        Some(request)
    }

    /// Keep stale, duplicate and failed responses from advancing the comparison point.
    pub(crate) fn finish_workspace_preview(
        &mut self,
        root: Option<SessionId>,
        request: &PeekRequest,
        result: Result<Preview, ClientError>,
    ) {
        if !matches!(&self.preview.active, Some((pending, None)) if pending == request) {
            return;
        }
        if root != Some(request.root) || !self.preview_current(request) {
            self.clear_workspace_preview();
            return;
        }
        let text = if let Ok(preview) = result {
            self.mark_workspace_read();
            if let Some(end) = preview.end {
                self.preview
                    .cursors
                    .retain(|(key, _)| key != &request.child);
                self.preview
                    .cursors
                    .push_front((request.child.clone(), end));
                self.preview.cursors.truncate(256);
            }
            preview.text
        } else {
            "Preview unavailable · retry peek".to_owned()
        };
        self.preview.active = Some((request.clone(), Some(text)));
    }

    fn preview_current(&self, request: &PeekRequest) -> bool {
        self.session_id == Some(request.root)
            && self.preview_target().as_ref() == Some(&request.child)
    }

    /// Presentation for the currently selected identity only.
    pub(crate) fn workspace_preview(&self) -> Option<String> {
        let (request, text) = self.preview.active.as_ref()?;
        self.preview_current(request).then(|| {
            text.clone()
                .unwrap_or_else(|| "Loading latest output…".to_owned())
        })
    }

    /// Dismiss the preview and invalidate its request, retaining successful peek cursors.
    pub(crate) fn clear_workspace_preview(&mut self) {
        self.preview.active = None;
    }
}

impl PeekRequest {
    /// Read through ordinary daemon admission, without opening or subscribing to the child.
    pub(crate) async fn load(&self, client: &BcodeClient) -> Result<Preview, ClientError> {
        let page = client
            .session_projection_history_page(
                self.child.session_id,
                ProjectionWindowRequest {
                    projection: SessionProjectionKind::Transcript,
                    anchor: ProjectionWindowAnchor::Latest,
                    direction: ProjectionWindowDirection::Backward,
                    target: ProjectionWindowTarget {
                        min_items: Some(ITEMS),
                        ..Default::default()
                    },
                    limits: ProjectionWindowLimits {
                        max_items: ITEMS,
                        max_events_scanned: EVENTS,
                        max_bytes: 64 * 1024,
                    },
                },
            )
            .await?;
        self.project(&page)
    }

    /// Validate identity and source coverage before reducing the bounded page.
    pub(crate) fn project(&self, page: &ProjectionHistoryPage) -> Result<Preview, ClientError> {
        let window = &page.window;
        let end = window.source_range.map(|range| range.end_sequence);
        if page.session_id != self.child.session_id
            || window.projection != SessionProjectionKind::Transcript
            || window.has_newer
            || end < self.since
            || window.scanned_events > EVENTS
            || window.transcript_items.len() > ITEMS
            || page.events.len() > EVENTS
            || page
                .events
                .iter()
                .any(|event| event.session_id != page.session_id)
            || page.events.first().map(|event| event.sequence)
                != window.source_range.map(|range| range.start_sequence)
            || page.events.last().map(|event| event.sequence) != end
            || page
                .events
                .windows(2)
                .any(|pair| pair[0].sequence >= pair[1].sequence)
        {
            return Err(ClientError::Protocol(
                "Inconsistent child preview page".into(),
            ));
        }
        let view =
            bcode_session_view::build_session_view_snapshot_for(page.session_id, &page.events);
        let mut messages = 0;
        let mut tools = 0;
        let mut latest = None;
        for item in &view.transcript.items {
            let new = item.sequence > self.since;
            match &item.kind {
                TranscriptViewItemKind::AssistantMessage { message } => {
                    messages += usize::from(new);
                    if !message.text.trim().is_empty() {
                        latest = Some(("Assistant", message.text.as_str()));
                    }
                }
                TranscriptViewItemKind::ToolInvocation { tool } => {
                    tools += usize::from(new);
                    if let Some(text) = tool.result_text.as_deref().filter(|s| !s.trim().is_empty())
                    {
                        latest = Some(("Tool result", text));
                    }
                }
                _ => {}
            }
        }
        let changes = match (self.since, window.source_range) {
            (Some(previous), Some(range)) if previous == range.end_sequence => {
                "No changes since last peek".to_owned()
            }
            (Some(previous), Some(range)) => {
                let gap = if range.start_sequence > previous.saturating_add(1) {
                    "partial · "
                } else {
                    ""
                };
                format!(
                    "Since last peek: {gap}events: {} · messages: {messages} · tools: {tools}",
                    page.events
                        .iter()
                        .filter(|event| event.sequence > previous)
                        .count()
                )
            }
            _ => "First peek".to_owned(),
        };
        let output = latest.map_or_else(
            || "No output in recent history".to_owned(),
            |(label, text)| {
                let start = text.ceil_char_boundary(text.len().saturating_sub(OUTPUT_BYTES));
                let prefix = if start == 0 { "" } else { "…" };
                let tail = text[start..].replace(char::is_control, " ");
                format!("{label}: {prefix}{tail}")
            },
        );
        Ok(Preview {
            end,
            text: format!("{changes} · {output}"),
        })
    }
}
