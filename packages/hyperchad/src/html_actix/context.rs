//! HTML/Actix presentation routing context.

use crate::RenderSubscriptionScope;
use bcode_hyperchad_ui::context::{
    HistoryPosition, PresentationAction, PresentationContext, SeenState,
};
use bcode_session_models::SessionId;

/// Selected-backend capability context for guarded browser routes and event scopes.
#[derive(Clone)]
pub struct HtmlActixPresentationContext {
    access_token: std::sync::Arc<str>,
    /// Whether the page names an event scope, and so receives updates as they happen.
    streaming: bool,
}

impl std::fmt::Debug for HtmlActixPresentationContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HtmlActixPresentationContext")
            .field("access_token", &"[REDACTED]")
            .field("streaming", &self.streaming)
            .finish()
    }
}

impl HtmlActixPresentationContext {
    #[must_use]
    pub const fn new(access_token: std::sync::Arc<str>) -> Self {
        Self {
            access_token,
            streaming: true,
        }
    }

    /// Render for a page whose URL names no event scope, which has to ask for updates.
    #[must_use]
    pub const fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// Construct the opaque renderer scope for one session.
    #[must_use]
    pub fn render_scope(&self, session_id: SessionId) -> RenderSubscriptionScope {
        RenderSubscriptionScope(format!("{}:{session_id}", self.access_token))
    }

    fn guarded(&self, path: &str) -> String {
        format!("{path}?token={}", self.access_token)
    }
}

impl PresentationContext for HtmlActixPresentationContext {
    fn action_target(&self, action: PresentationAction) -> String {
        let path = match action {
            PresentationAction::SubmitMessage => "/actions/submit-message".to_owned(),
            PresentationAction::PrepareSubmissionResume => {
                "/actions/prepare-submission-resume".to_owned()
            }
            PresentationAction::ResumeSubmission => "/actions/resume-submission".to_owned(),
            PresentationAction::CancelPendingSubmission => {
                "/actions/cancel-pending-submission".to_owned()
            }
            PresentationAction::CancelTurn => "/actions/cancel-turn".to_owned(),
            PresentationAction::StopBackgroundJob => "/actions/stop-background-job".to_owned(),
            PresentationAction::UpdateDraft { session_id } => {
                format!("/actions/update-draft/{session_id}")
            }
            PresentationAction::ResolvePermission => "/actions/permission".to_owned(),
            PresentationAction::ResolvePermissionBatch => "/actions/permission-batch".to_owned(),
            PresentationAction::MoveHistoryWindow => "/actions/history-window".to_owned(),
            PresentationAction::ResolveInteraction => "/actions/interaction".to_owned(),
            PresentationAction::SetModel => "/actions/set-model".to_owned(),
            PresentationAction::SetAgent => "/actions/set-agent".to_owned(),
            PresentationAction::SetReasoning => "/actions/set-reasoning".to_owned(),
            PresentationAction::RenameSession => "/actions/rename-session".to_owned(),
            PresentationAction::CompactContext => "/actions/compact-context".to_owned(),
        };
        self.guarded(&path)
    }

    fn session_target(&self, session_id: SessionId) -> String {
        format!(
            "/session/{session_id}?token={}&hyperchad-event-scope={}:{session_id}",
            self.access_token, self.access_token
        )
    }

    fn artifact_target(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        reference_key: &str,
    ) -> Option<String> {
        if artifact_id.is_empty() || reference_key.is_empty() {
            return None;
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", &self.access_token)
            .append_pair("artifact_id", artifact_id)
            .append_pair("reference_key", reference_key)
            .finish();
        Some(format!("/artifacts/{session_id}?{query}"))
    }

    fn interaction_value_target(
        &self,
        session_id: SessionId,
        interaction_id: &str,
        control_id: &str,
    ) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", &self.access_token)
            .append_pair("interaction_id", interaction_id)
            .append_pair("control_id", control_id)
            .finish();
        format!("/actions/interaction-value/{session_id}?{query}")
    }

    fn liveness_target(&self, session_id: SessionId, seen: SeenState) -> Option<String> {
        Some(format!(
            "/live/session/{session_id}?token={}&seen={}&interactions={}&permissions={}&streaming={}",
            self.access_token,
            seen.revision,
            seen.requests.interactions,
            seen.requests.permissions,
            self.streaming
        ))
    }

    fn history_refresh_target(
        &self,
        session_id: SessionId,
        position: HistoryPosition,
        seen_revision: u64,
    ) -> Option<String> {
        let direction = if position.older { "older" } else { "newer" };
        Some(format!(
            "/live/history/{session_id}?token={}&direction={direction}&anchor_sequence={}&seen={seen_revision}",
            self.access_token, position.anchor_sequence
        ))
    }
}
