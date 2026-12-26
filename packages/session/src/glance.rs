//! Bounded non-owning card-band projection reads.
//!
//! Glances read only maintained derived rows (selected model, usage totals and the latest
//! transcript items). They never replay events, rebuild projections, or acquire ownership. A
//! projection behind canonical history is reported as an issue instead of being repaired.

use crate::db::{MaterializedProjection, SessionDb, SessionDbResult, TranscriptItem};
use crate::db_row::optional_string;
use crate::{SessionError, SessionManager};
use bcode_session_models::{
    MAX_SESSION_GLANCE_PREVIEW_BYTES, SESSION_GLANCE_PREVIEW_SCAN, SessionEvent, SessionEventKind,
    SessionGlancePreview, SessionGlancePreviewRole, SessionGlanceProjection, SessionGlanceUsage,
    SessionId, SessionUsageSummary, bounded_preview_text,
};
use switchy::database::query::FilterableQuery;

pub fn glance_usage(summary: &SessionUsageSummary) -> SessionGlanceUsage {
    SessionGlanceUsage {
        cumulative_metered_tokens: summary.cumulative_metered_tokens,
        totals_micros: summary.totals_micros.clone(),
        cost_complete: summary.unavailable_usage_count == 0
            && summary.estimated_usage_count == summary.observed_usage_count,
    }
}

fn preview(role: SessionGlancePreviewRole, text: &str) -> Option<SessionGlancePreview> {
    let (text, truncated) = bounded_preview_text(text, MAX_SESSION_GLANCE_PREVIEW_BYTES);
    (!text.is_empty()).then_some(SessionGlancePreview {
        role,
        text,
        truncated,
    })
}

fn preview_from_items(items: &[TranscriptItem]) -> Option<SessionGlancePreview> {
    items
        .iter()
        .filter(|item| item.kind == "message")
        .max_by_key(|item| item.transcript_seq)
        .and_then(|item| {
            let role = match item.role.as_str() {
                "assistant" => SessionGlancePreviewRole::Assistant,
                "user" => SessionGlancePreviewRole::User,
                _ => return None,
            };
            preview(role, item.content.as_deref()?)
        })
}

/// Preview from the bounded tail of an in-memory event list.
pub fn preview_from_events(events: &[SessionEvent]) -> Option<SessionGlancePreview> {
    events
        .iter()
        .rev()
        .take(SESSION_GLANCE_PREVIEW_SCAN * 8)
        .find_map(|event| match &event.kind {
            SessionEventKind::AssistantMessage { text }
            | SessionEventKind::AssistantResponseSegment { text, .. }
            | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => {
                preview(SessionGlancePreviewRole::Assistant, text)
            }
            SessionEventKind::UserMessage { text, .. } => {
                preview(SessionGlancePreviewRole::User, text)
            }
            _ => None,
        })
}

impl SessionDb {
    /// Read the bounded card-band projection from maintained derived rows.
    ///
    /// # Errors
    /// Fails when the selected-model row, canonical tail or transcript projection cannot be read.
    /// Unavailable usage and a transcript projection behind history are reported as issues in the
    /// result.
    pub async fn glance_projection(&self) -> SessionDbResult<SessionGlanceProjection> {
        let database = self.database();
        let mut projection = SessionGlanceProjection::default();
        if let Some(row) = database
            .select("session_state")
            .columns(&["current_provider", "current_model"])
            .where_eq("session_id", self.session_id().to_string())
            .execute_first(database)
            .await?
        {
            projection.provider_plugin_id = optional_string(&row, "current_provider");
            projection.model_id = optional_string(&row, "current_model");
        }
        match self.session_usage_summary().await {
            Ok(summary) => projection.usage = Some(glance_usage(&summary)),
            Err(_) => projection
                .issues
                .push("usage projection is stale or unavailable".into()),
        }
        let tail = self.last_event_sequence().await?;
        let checkpoint = self
            .materialized_projection_checkpoint(MaterializedProjection::Transcript)
            .await?;
        if tail.is_some() && checkpoint != tail {
            projection
                .issues
                .push("transcript projection is behind canonical history".into());
        } else {
            projection.preview = preview_from_items(
                &self
                    .latest_transcript_items(SESSION_GLANCE_PREVIEW_SCAN)
                    .await?,
            );
        }
        let (work, model) = self.glance_work().await?;
        projection.work = work;
        if projection.model_id.is_none() {
            projection.model_id = model;
        }
        Ok(projection)
    }
}

impl SessionManager {
    /// Read one session's glance projection without acquiring ownership or replaying history.
    ///
    /// Resident sessions answer through their actor; others open an operation-local read
    /// handle that is closed before returning.
    ///
    /// # Errors
    /// Returns `NotFound` for absent sessions and storage errors for unreadable databases.
    pub async fn session_glance_projection(
        &self,
        session_id: SessionId,
    ) -> Result<SessionGlanceProjection, SessionError> {
        let resident = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = resident {
            return handle.glance_projection().await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !crate::db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let database =
            SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        let result = async {
            database.validate_read_readiness().await?;
            database.glance_projection().await
        }
        .await;
        let close = database.close().await;
        let projection = result?;
        close?;
        Ok(projection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(seq: u64, role: &str, kind: &str, content: &str) -> TranscriptItem {
        TranscriptItem {
            transcript_seq: seq,
            event_seq_start: seq,
            event_seq_end: seq,
            role: role.into(),
            kind: kind.into(),
            status: "complete".into(),
            content: Some(content.into()),
        }
    }

    #[test]
    fn preview_selects_latest_message_and_bounds_it() {
        let long = "x".repeat(MAX_SESSION_GLANCE_PREVIEW_BYTES * 2);
        let items = [
            item(1, "user", "message", "question"),
            item(2, "assistant", "message", &long),
            item(3, "tool", "invocation", "ignored"),
        ];
        let preview = preview_from_items(&items).unwrap();
        assert_eq!(preview.role, SessionGlancePreviewRole::Assistant);
        assert_eq!(preview.text.len(), MAX_SESSION_GLANCE_PREVIEW_BYTES);
        assert!(preview.truncated);
        assert!(preview_from_items(&[item(1, "tool", "invocation", "x")]).is_none());
    }
}
