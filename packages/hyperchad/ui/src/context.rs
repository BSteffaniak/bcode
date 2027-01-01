//! Renderer-neutral presentation routing context.

use bcode_session_models::SessionId;

#[cfg(test)]
pub(crate) mod tests;

/// Semantic application operation rendered through a canonical `HyperChad` route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationAction {
    /// Submit a user message.
    SubmitMessage,
    /// Prepare the exact resume selection for explicit confirmation.
    PrepareSubmissionResume,
    /// Confirm and resume one prepared item.
    ResumeSubmission,
    /// Cancel one pending item.
    CancelPendingSubmission,
    /// Cancel the active turn.
    CancelTurn,
    /// Ask about stopping a background job, or stop it once confirmed.
    StopBackgroundJob,
    /// Persist the draft for a session.
    UpdateDraft { session_id: SessionId },
    /// Resolve one permission request.
    ResolvePermission,
    /// Resolve an entire permission batch.
    ResolvePermissionBatch,
    /// Move through bounded transcript history.
    MoveHistoryWindow,
    /// Deliver input to an interactive tool.
    ResolveInteraction,
    /// Change the active model for a session.
    SetModel,
    /// Change the active agent profile for a session.
    SetAgent,
    /// Change the active reasoning effort for a session.
    SetReasoning,
    /// Rename a session.
    RenameSession,
    /// Compact the current conversation context.
    CompactContext,
}

/// Position of a history window: next to one source event, on its older or newer side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryPosition {
    /// Whether the window ends before the anchor rather than beginning after it.
    pub older: bool,
    /// Sequence of the source event next to the window.
    pub anchor_sequence: u64,
}

/// What a page shows of its session, as its next request tells the host.
///
/// The page learns the revision only from answers to its own requests. Updates that reach it by
/// another way can be newer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SeenState {
    /// Newest revision of the session that the page is known to show, or zero.
    pub revision: u64,
    /// Pending requests that the page showed at that revision.
    pub requests: ShownRequests,
}

/// Names the content of pending interactions and permissions.
///
/// The names depend on nothing else, so they stay valid when the host watches a session anew.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShownRequests {
    /// Names the pending interactions.
    pub interactions: u64,
    /// Names the pending permissions.
    pub permissions: u64,
}

/// Supplies opaque application destinations for portable presentation components.
///
/// Components select destinations by semantic operation and treat them as opaque strings. A
/// destination may embed a host's access credential, but components never receive credentials,
/// backend origins, bind configuration, or transport request state as separate inputs.
pub trait PresentationContext {
    /// Resolve a semantic action to a canonical `HyperChad` route target.
    fn action_target(&self, action: PresentationAction) -> String;

    /// Resolve navigation to a session.
    fn session_target(&self, session_id: SessionId) -> String;

    /// Resolve a guarded resource target for one canonical session artifact reference.
    ///
    /// Renderers that cannot expose artifact bytes should return `None`.
    fn artifact_target(
        &self,
        session_id: SessionId,
        artifact_id: &str,
        reference_key: &str,
    ) -> Option<String>;

    /// Resolve the request that saves the value typed in one control of an interaction.
    ///
    /// The control sends nothing but its value, so the target names the control.
    fn interaction_value_target(
        &self,
        session_id: SessionId,
        interaction_id: &str,
        control_id: &str,
    ) -> String;

    /// Resolve the request with which an open page keeps its session watched and catches up.
    ///
    /// Renderers whose host sees its viewers leave return `None`.
    fn liveness_target(&self, _session_id: SessionId, _seen: SeenState) -> Option<String> {
        None
    }

    /// Resolve the request that refreshes the history window that a page shows.
    fn history_refresh_target(
        &self,
        _session_id: SessionId,
        _position: HistoryPosition,
        _seen_revision: u64,
    ) -> Option<String> {
        None
    }
}

/// Unguarded canonical application routes for static rendering and renderer-neutral tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct StaticPresentationContext;

impl PresentationContext for StaticPresentationContext {
    fn action_target(&self, action: PresentationAction) -> String {
        match action {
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
        }
    }

    fn session_target(&self, session_id: SessionId) -> String {
        format!("/session/{session_id}")
    }

    fn artifact_target(
        &self,
        _session_id: SessionId,
        _artifact_id: &str,
        _reference_key: &str,
    ) -> Option<String> {
        None
    }

    fn interaction_value_target(
        &self,
        session_id: SessionId,
        _interaction_id: &str,
        _control_id: &str,
    ) -> String {
        format!("/actions/interaction-value/{session_id}")
    }
}
