//! Session attachment and switching flow for the TUI.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use bcode_agent_profile::AgentInfo;
use bcode_client::{AttachedSessionHistory, BcodeClient};
use bcode_session_models::SessionId;
use bmux_tui::geometry::Rect;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::app::BmuxApp;
use super::{TuiError, history_flow};

static PRESENTATION_NOTE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Canonical attachment lifecycle for the chat's session view.
///
/// The renderer keeps exactly one representation of session attachment so identity and readiness
/// cannot contradict each other. Canonical session state remains owned by the application and
/// session layers; this only records how the current view is bound to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatSessionAttachment {
    /// No persisted session; the composer targets an unpersisted draft.
    Draft,
    /// Open in flight; identity is known but session-scoped work must not dispatch yet.
    Opening {
        session_id: SessionId,
        anchor_sequence: Option<u64>,
    },
    /// Attached with a live event stream.
    Attached { session_id: SessionId },
    /// Identity remains valid while the event stream reconnects.
    ///
    /// Commands still dispatch in this state: they travel over independent client requests rather
    /// than the event stream, so only the view is stale.
    Detached { session_id: SessionId },
}

impl ChatSessionAttachment {
    /// Return the session this view represents, including while opening or reconnecting.
    #[must_use]
    pub const fn viewing_session_id(&self) -> Option<SessionId> {
        match self {
            Self::Draft => None,
            Self::Opening { session_id, .. }
            | Self::Attached { session_id }
            | Self::Detached { session_id } => Some(*session_id),
        }
    }

    /// Return the session identity only when session-scoped work may dispatch.
    #[must_use]
    pub const fn attached_session_id(&self) -> Option<SessionId> {
        match self {
            Self::Draft | Self::Opening { .. } => None,
            Self::Attached { session_id } | Self::Detached { session_id } => Some(*session_id),
        }
    }

    /// Return the session currently being opened, if any.
    #[must_use]
    pub const fn opening_session_id(&self) -> Option<SessionId> {
        match self {
            Self::Opening { session_id, .. } => Some(*session_id),
            Self::Draft | Self::Attached { .. } | Self::Detached { .. } => None,
        }
    }

    /// Return the pending transcript anchor requested for an in-flight open.
    #[must_use]
    pub const fn opening_anchor_sequence(&self) -> Option<u64> {
        match self {
            Self::Opening {
                anchor_sequence, ..
            } => *anchor_sequence,
            Self::Draft | Self::Attached { .. } | Self::Detached { .. } => None,
        }
    }
}

/// Active chat session state shared by TUI flows.
pub struct ActiveChat {
    pub app: BmuxApp,
    pub agents: AgentCatalog,
    pub attachment: ChatSessionAttachment,
    pub event_sender: mpsc::Sender<history_flow::SessionStreamUpdate>,
    pub event_receiver: mpsc::Receiver<history_flow::SessionStreamUpdate>,
    pub event_task: Option<JoinHandle<()>>,
    pub opening_session_progress: Option<bcode_session_models::SessionOpenOperationSnapshot>,
    pub pending_effects: super::effects::TuiEffectQueue,
}

impl ActiveChat {
    /// Return the session this view represents, including while opening or reconnecting.
    #[must_use]
    pub const fn viewing_session_id(&self) -> Option<SessionId> {
        self.attachment.viewing_session_id()
    }

    /// Return the session identity only when session-scoped work may dispatch.
    #[must_use]
    pub const fn attached_session_id(&self) -> Option<SessionId> {
        self.attachment.attached_session_id()
    }

    /// Return the session currently being opened, if any.
    #[must_use]
    pub const fn opening_session_id(&self) -> Option<SessionId> {
        self.attachment.opening_session_id()
    }

    /// Record that the session view is attached with a live event stream.
    pub const fn mark_attached(&mut self, session_id: SessionId) {
        self.attachment = ChatSessionAttachment::Attached { session_id };
    }

    /// Where `id` was sent from, whose answer names `session_id`. Asked before `id` is settled.
    pub fn sent_from(
        &mut self,
        session_id: SessionId,
        id: &bcode_session_models::SubmissionId,
    ) -> SentFrom {
        // The first message creates its session, so its conversation has none yet.
        let is_it = |viewing: Option<SessionId>, app: &BmuxApp| {
            viewing.map_or_else(|| app.awaits(id), |viewing| viewing == session_id)
        };
        if is_it(self.viewing_session_id(), &self.app) {
            return SentFrom::Shown;
        }
        match self.app.parked_view() {
            Some((attachment, parked)) if is_it(attachment.viewing_session_id(), parked) => {
                SentFrom::Parked
            }
            _ => SentFrom::Left,
        }
    }

    /// Give `outcome` to the conversation it was sent from, and to no other. Returns whether that is
    /// the one that is shown.
    pub fn take_outcome(&mut self, sent_from: SentFrom, mut outcome: SentOutcome) -> bool {
        let session_id = outcome.session_id;
        match sent_from {
            SentFrom::Shown => {
                // One that is just being opened again is attached by that.
                if self.opening_session_id().is_none() {
                    self.mark_attached(session_id);
                }
                outcome.settle_in(&mut self.app);
            }
            SentFrom::Parked => {
                if let Some((attachment, parked)) = self.app.parked_view() {
                    *attachment = ChatSessionAttachment::Attached { session_id };
                    outcome.settle_in(parked);
                }
            }
            SentFrom::Left => {
                // Its session is in Sessions; nobody looks at its events here.
                if let Some(event_task) = outcome.event_task {
                    event_task.abort();
                }
                return false;
            }
        }
        if let Some(event_task) = outcome.event_task
            && let Some(previous_task) = self.event_task.replace(event_task)
        {
            previous_task.abort();
        }
        if let Some(release) = outcome.event_stream_release {
            let _released = release.send(());
        }
        sent_from == SentFrom::Shown
    }

    /// Record that the event stream was lost while identity remains valid.
    pub const fn mark_stream_detached(&mut self, session_id: SessionId) {
        self.attachment = ChatSessionAttachment::Detached { session_id };
    }

    #[cfg(test)]
    pub fn queued_effect_count(&self) -> usize {
        self.pending_effects.queued_effect_count()
    }

    /// Append a renderer-neutral durable presentation note when a session is active.
    ///
    /// Without an active canonical session, or in a managed conversation, this falls back to an
    /// explicitly ephemeral notice owned by the current TUI presentation context.
    pub fn append_durable_presentation_note(
        &mut self,
        source_id: impl Into<String>,
        text: String,
        format: bcode_command::CommandTextFormat,
    ) {
        let source_id = source_id.into();
        // A managed conversation's canonical log belongs to the native harness; host notes
        // stay ephemeral rather than being appended to it.
        if let Some(session_id) = self
            .attached_session_id()
            .filter(|_| self.app.managed_execution_session().is_none())
        {
            self.pending_effects
                .start_ordered(super::effects::TuiEffect::AppendPresentationNote {
                    session_id,
                    source_id,
                    note_id: format!(
                        "{:020}-{}",
                        PRESENTATION_NOTE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
                        uuid::Uuid::new_v4()
                    ),
                    text,
                    format,
                });
            return;
        }
        match format {
            bcode_command::CommandTextFormat::PlainText => {
                self.app.push_ephemeral_system_plain(text);
            }
            bcode_command::CommandTextFormat::Markdown => {
                self.app.push_ephemeral_system_markdown(text);
            }
            bcode_command::CommandTextFormat::Json => {
                self.app.push_ephemeral_system_json(text);
            }
        }
    }

    /// Retain a correlated ordered note before publishing its durable write.
    /// Returns false without dispatch when the actual ordered queue rejects admission.
    pub(super) fn append_frontend_presentation_note(
        &mut self,
        source_id: String,
        text: String,
        format: bcode_command::CommandTextFormat,
        parent: &mut super::plugin_tui::dynamic::FrontendEffectResponsibility,
    ) -> bool {
        let Some(session_id) = self.attached_session_id() else {
            self.append_durable_presentation_note(source_id, text, format);
            return true;
        };
        let Ok(token) = parent.follow_up() else {
            parent.recovery_required();
            return false;
        };
        let transfer = super::plugin_tui::dynamic::FrontendEffectTransfer::new(
            super::effects::TuiEffect::AppendPresentationNote {
                session_id,
                source_id,
                note_id: format!(
                    "{:020}-{}",
                    PRESENTATION_NOTE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
                    uuid::Uuid::new_v4()
                ),
                text,
                format,
            },
            token,
        );
        if let Err(returned) = self
            .pending_effects
            .try_push_frontend(super::effects::EffectSchedule::StartIfIdle, transfer)
        {
            let mut rejected = *returned;
            if rejected.responsibility.not_dispatched().is_err() {
                rejected.responsibility.recovery_required();
            }
            drop(rejected);
            parent.recovery_required();
            return false;
        }
        true
    }

    pub fn push_presentation_markdown(&mut self, source_id: impl Into<String>, text: String) {
        self.append_durable_presentation_note(
            source_id,
            text,
            bcode_command::CommandTextFormat::Markdown,
        );
    }

    /// Queue a background effect to start when the chat loop effect runner is available.
    pub fn start_effect(&mut self, mut effect: super::effects::TuiEffect) {
        if self.app.stamp_child_effect(&mut effect) {
            self.pending_effects.replace(effect);
        } else {
            self.pending_effects.start(effect);
        }
    }

    /// Queue a background effect that should replace stale in-flight work with the same key.
    pub fn replace_effect(&mut self, mut effect: super::effects::TuiEffect) {
        self.app.stamp_child_effect(&mut effect);
        self.pending_effects.replace(effect);
    }

    /// Abort in-flight work with the same key as `effect`, which itself does not run.
    pub fn cancel_effect(&mut self, effect: super::effects::TuiEffect) {
        self.pending_effects.cancel(effect);
    }

    /// Queue the latest background effect to run after in-flight work with the same key.
    pub fn queue_latest_effect(&mut self, effect: super::effects::TuiEffect) {
        self.pending_effects.queue_latest(effect);
    }
}

/// The conversation that something was sent from, when the answer comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentFrom {
    /// It is the one that is shown, or just being opened again.
    Shown,
    /// Another one is being opened; this one comes back if that fails.
    Parked,
    /// The user went elsewhere.
    Left,
}

/// What an answer changes in the conversation that it belongs to.
pub struct SentOutcome {
    /// The session that got it.
    pub session_id: SessionId,
    /// The session, if this created it.
    pub created_session: Option<bcode_session_models::SessionSummary>,
    /// The stream of events of a session that this created.
    pub event_task: Option<JoinHandle<()>>,
    /// The agent that went along.
    pub committed_agent: Option<crate::app::AgentSelection>,
    /// The reasoning effort that went along.
    pub committed_reasoning_effort_generation: Option<u64>,
    /// Lets the events of a created session flow.
    pub event_stream_release: Option<tokio::sync::oneshot::Sender<()>>,
}

impl SentOutcome {
    /// Tell `app`, the conversation that sent it, what went along.
    fn settle_in(&mut self, app: &mut BmuxApp) {
        if let Some(session) = self.created_session.take() {
            app.apply_session_summary(&session);
        }
        if let Some(agent) = self.committed_agent.take() {
            app.commit_submitted_agent(agent);
        }
        if let Some(generation) = self.committed_reasoning_effort_generation.take() {
            app.clear_pending_reasoning_effort(generation);
        }
    }
}

/// TUI-side catalog of agent profile metadata.
#[derive(Debug, Clone, Default)]
pub struct AgentCatalog {
    agents: Vec<AgentInfo>,
    by_id: BTreeMap<String, AgentInfo>,
}

impl AgentCatalog {
    /// Load agent metadata from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error when the client cannot fetch agent profiles.
    pub async fn load(client: &BcodeClient) -> Result<Self, TuiError> {
        Ok(Self::from_agents(client.list_agents().await?))
    }

    /// Build a catalog from ordered agent metadata.
    #[must_use]
    pub fn from_agents(agents: Vec<AgentInfo>) -> Self {
        let by_id = agents
            .iter()
            .map(|agent| (agent.id.clone(), agent.clone()))
            .collect();
        Self { agents, by_id }
    }

    /// Apply an agent id plus any known metadata to app state.
    pub fn apply_agent_to_app(&self, app: &mut BmuxApp, agent_id: impl Into<String>) {
        let agent_id = agent_id.into();
        let accent = self
            .by_id
            .get(&agent_id)
            .and_then(|agent| agent.accent.clone());
        app.set_current_agent(agent_id, accent);
    }

    /// Apply metadata for the app's current agent id without changing the id.
    pub fn refresh_app_agent_metadata(&self, app: &mut BmuxApp) {
        let agent_id = app.current_agent_id().to_owned();
        self.observe_agent(app, agent_id);
    }

    /// Refresh the shared session selection without replacing a staged local choice.
    pub fn observe_agent(&self, app: &mut BmuxApp, agent_id: String) {
        let accent = self.get(&agent_id).and_then(|agent| agent.accent.clone());
        app.observe_session_agent(agent_id, accent);
    }

    /// Restore runtime selection with the restored agent's configured presentation metadata.
    pub fn apply_runtime_selection(
        &self,
        app: &mut BmuxApp,
        selection: bcode_ipc::SessionRuntimeSelection,
    ) {
        let accent = selection
            .agent_id
            .as_ref()
            .and_then(|id| self.by_id.get(id))
            .and_then(|agent| agent.accent.clone());
        app.apply_runtime_selection(selection, accent);
    }

    /// Display name of an agent, falling back to its id.
    #[must_use]
    pub fn name_of<'a>(&'a self, agent_id: &'a str) -> &'a str {
        self.by_id
            .get(agent_id)
            .map_or(agent_id, |agent| agent.name.as_str())
    }

    /// Metadata for one agent profile.
    #[must_use]
    pub fn get(&self, agent_id: &str) -> Option<&AgentInfo> {
        self.by_id.get(agent_id)
    }

    /// Return true when the catalog has no agent profiles.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    /// Return the next agent after the current one in catalog order.
    #[must_use]
    pub fn next_agent(&self, current_agent_id: &str) -> Option<&AgentInfo> {
        next_agent(&self.agents, current_agent_id)
    }
}

#[must_use]
pub fn next_agent<'a>(agents: &'a [AgentInfo], current_agent_id: &str) -> Option<&'a AgentInfo> {
    if agents.is_empty() {
        return None;
    }
    if let Some(index) = agents.iter().position(|agent| agent.id == current_agent_id) {
        return agents.get((index + 1) % agents.len());
    }
    agents
        .iter()
        .find(|agent| agent.is_default)
        .or_else(|| agents.first())
}

/// Compute the semantic initial transcript-window request from the visible transcript area.
#[must_use]
pub fn initial_transcript_window_request(
    transcript_area: Rect,
) -> bcode_session_models::ProjectionWindowRequest {
    history_flow::initial_transcript_window_request(transcript_area)
}

/// Start asynchronously opening a session without blocking the chat input loop.
pub fn start_switch_session(
    chat: &mut ActiveChat,
    next_session_id: SessionId,
    initial_window_request: bcode_session_models::ProjectionWindowRequest,
) {
    start_switch_session_at_sequence(chat, next_session_id, initial_window_request, None);
}

/// Start asynchronously opening the canonical transcript window around a hydrated search hit.
#[cfg_attr(not(test), allow(dead_code))]
pub fn start_switch_session_from_search_hit(
    chat: &mut ActiveChat,
    hydrated: &bcode_session_search::HydratedSessionSearchHit,
    mut initial_window_request: bcode_session_models::ProjectionWindowRequest,
) -> Result<(), super::session_search_effect::SessionSearchNavigationUnavailable> {
    let target = super::session_search_effect::canonical_navigation_target(hydrated)?;
    initial_window_request.anchor =
        bcode_session_models::ProjectionWindowAnchor::AroundSequence(target.sequence);
    start_switch_session_at_sequence(
        chat,
        target.session_id,
        initial_window_request,
        Some(target.sequence),
    );
    Ok(())
}

fn start_switch_session_at_sequence(
    chat: &mut ActiveChat,
    next_session_id: SessionId,
    initial_window_request: bcode_session_models::ProjectionWindowRequest,
    anchor_sequence: Option<u64>,
) {
    if managed_navigation_intercepted(chat, Some(next_session_id)) {
        return;
    }
    prepare_switch_session(chat, next_session_id, anchor_sequence);
    chat.replace_effect(super::effects::TuiEffect::OpenSession {
        session_id: next_session_id,
        initial_window_request,
        event_sender: chat.event_sender.clone(),
        allow_daemon_start: true,
    });
}

/// Prepare the existing session view after the caller has reserved its actual `OpenSession` effect.
/// This does not dispatch, enqueue, or create a second completion owner. Callers check
/// managed navigation interception before reserving that effect.
pub fn prepare_switch_session(
    chat: &mut ActiveChat,
    next_session_id: SessionId,
    anchor_sequence: Option<u64>,
) {
    // Do not retire the live origin until a matching replacement succeeds.
    let attachment = chat.app.rollback_open().unwrap_or(chat.attachment);
    chat.attachment = ChatSessionAttachment::Opening {
        session_id: next_session_id,
        anchor_sequence,
    };
    chat.opening_session_progress = None;
    {
        let previous_app = std::mem::replace(
            &mut chat.app,
            BmuxApp::new_with_history(Some(next_session_id), &[], &[]),
        );
        chat.app.take_cross_session_state_from(&previous_app);
        // Reopening the session that is already attached is an in-process reconstruction, so its
        // process-local notices must survive this intermediate app as well as the final one.
        chat.app
            .take_same_session_transcript_state_from(&previous_app);
        chat.app
            .take_same_session_reasoning_state_from(&previous_app);
        chat.agents.refresh_app_agent_metadata(&mut chat.app);
        chat.app.stage_open(previous_app, attachment);
    }
    chat.app.set_status("Opening session…".to_owned());
}

/// Apply a completed asynchronous session-open result.
pub fn complete_switch_session(
    chat: &mut ActiveChat,
    session_id: SessionId,
    result: Result<(AttachedSessionHistory, JoinHandle<()>), TuiError>,
) {
    let matching = chat.opening_session_id() == Some(session_id)
        && result
            .as_ref()
            .is_ok_and(|(attached, _)| attached.session.id == session_id);
    complete_switch_session_state(chat, session_id, result);
    if matching && chat.attached_session_id() == Some(session_id) {
        chat.replace_effect(super::effects::TuiEffect::LoadSessionStatus { session_id });
        chat.start_effect(super::effects::TuiEffect::ListPermissions);
    }
}

/// Apply the actual open result without scheduling tokenless descendant effects.
pub fn complete_switch_session_state(
    chat: &mut ActiveChat,
    session_id: SessionId,
    result: Result<(AttachedSessionHistory, JoinHandle<()>), TuiError>,
) {
    if chat.opening_session_id() != Some(session_id) {
        if let Ok((_, event_task)) = result {
            event_task.abort();
        }
        return;
    }
    chat.opening_session_progress = None;
    let anchor_sequence = chat.attachment.opening_anchor_sequence();
    let result = result.and_then(|(attached, task)| {
        if attached.session.id != session_id {
            task.abort();
            return Err(TuiError::SessionUnavailable {
                session_id,
                reason: "attachment identity mismatch".to_owned(),
            });
        }
        Ok((attached, task))
    });
    match result {
        Ok((attached, next_task)) => {
            if let Some(previous) = chat.event_task.replace(next_task) {
                previous.abort();
            }
            chat.mark_attached(session_id);
            let mut previous_app = std::mem::replace(
                &mut chat.app,
                BmuxApp::new_with_recent_prompts(
                    Some(session_id),
                    &attached.history,
                    &attached.input_history,
                    attached.input_history_older_before,
                ),
            );
            chat.app.apply_submission_records(&attached.submissions);
            chat.app.take_cross_session_state_from(&previous_app);
            chat.app
                .take_same_session_transcript_state_from(&previous_app);
            chat.app
                .take_same_session_reasoning_state_from(&previous_app);
            chat.agents.refresh_app_agent_metadata(&mut chat.app);
            chat.app.apply_session_summary(&attached.session);
            chat.app.apply_usage_summary(&attached.usage_summary);
            chat.agents
                .apply_runtime_selection(&mut chat.app, attached.runtime_selection.clone());
            chat.app
                .finish_open(&mut previous_app, attached.draft.as_deref());
            chat.app
                .set_status("session writable and attached".to_owned());
            if let Some(sequence) = anchor_sequence {
                if chat.app.has_transcript_sequence(sequence) {
                    chat.app.set_status("jumped to search result".to_owned());
                } else {
                    chat.app.set_status(format!(
                        "search result seq {sequence} was not in the loaded canonical window"
                    ));
                }
            }
        }
        Err(error) => {
            chat.attachment = chat
                .app
                .rollback_open()
                .unwrap_or(ChatSessionAttachment::Draft);
            // Startup may have preselected an ID without ever attaching it.
            if chat.attachment == ChatSessionAttachment::Draft && chat.app.session_id().is_some() {
                let failed =
                    std::mem::replace(&mut chat.app, BmuxApp::new_with_history(None, &[], &[]));
                chat.app.take_cross_session_state_from(&failed);
            }
            chat.app.set_status(format!("session open failed: {error}"));
            chat.app
                .push_ephemeral_system_plain(format!("session open failed: {error}"));
        }
    }
}

pub fn auth_security_status(config: &bcode_config::BcodeConfig) -> Option<String> {
    let selection = config.resolved_model_selection();
    let auth_profile_name = std::env::var(bcode_config::BCODE_AUTH_PROFILE_ENV)
        .ok()
        .filter(|profile| !profile.trim().is_empty())
        .or(selection.auth_profile)?;
    let auth_profile = config.auth.profiles.get(&auth_profile_name)?;
    if auth_profile.backend != "sshenv" {
        return None;
    }
    let vault = auth_profile.settings.get("vault").map_or_else(
        bcode_config::default_auth_vault_path,
        std::path::PathBuf::from,
    );
    let profile = auth_profile
        .settings
        .get("profile")
        .map_or(auth_profile_name.as_str(), String::as_str);
    let options = bcode_provider_auth::security::device_seal_options_for_auth_profile(auth_profile);
    let report = bcode_provider_auth::security::reconcile_auth_vault_security_report_with_options(
        &vault,
        profile,
        options,
        auth_profile
            .settings
            .get("recipient_key")
            .map(String::as_str),
    );
    report
        .diagnostics
        .iter()
        .find(|diagnostic| {
            diagnostic.severity
                == bcode_provider_auth::security::AuthSecurityDiagnosticSeverity::Error
        })
        .or_else(|| {
            report.diagnostics.iter().find(|diagnostic| {
                diagnostic.severity
                    == bcode_provider_auth::security::AuthSecurityDiagnosticSeverity::Warning
            })
        })
        .map(|diagnostic| format!("⚠ {} Run `bcode auth status`.", diagnostic.message))
}
/// A managed root owns exactly one canonical session and has no model application access.
/// Navigation elsewhere ends the managed root and lets the outer journey open the target
/// through its own route (managed reattach or ordinary chat). Returns whether it intercepted.
pub fn managed_navigation_intercepted(chat: &mut ActiveChat, target: Option<SessionId>) -> bool {
    if chat.app.managed_execution_session().is_none() && chat.app.has_waiting_messages() {
        chat.app.set_status(
            "A message still waits for the agent. Take it back first, or wait until it is sent."
                .to_owned(),
        );
        return true;
    }
    chat.app.leave_agent_start();
    let Some(owner) = chat.app.managed_execution_session() else {
        return false;
    };
    if target == Some(owner) {
        chat.app
            .set_status("Already viewing this managed conversation".to_owned());
    } else {
        chat.app
            .request_managed_exit(super::app::ManagedExitRequest::Navigate(target));
        chat.app.set_status(if target.is_some() {
            "Leaving the managed conversation to open the selected session…".to_owned()
        } else {
            "Leaving the managed conversation to start a new session…".to_owned()
        });
    }
    true
}

pub fn switch_to_draft_session(chat: &mut ActiveChat) {
    if managed_navigation_intercepted(chat, None) {
        return;
    }
    if let Some(event_task) = chat.event_task.take() {
        event_task.abort();
    }
    while chat.event_receiver.try_recv().is_ok() {}
    let attachment = chat.app.rollback_open().unwrap_or(chat.attachment);
    chat.attachment = ChatSessionAttachment::Draft;
    chat.opening_session_progress = None;
    let current_agent_id = chat.app.current_agent_id().to_owned();
    {
        let previous_app =
            std::mem::replace(&mut chat.app, BmuxApp::new_with_history(None, &[], &[]));
        chat.app.take_cross_session_state_from(&previous_app);
        chat.app.commit_navigation(previous_app, attachment);
    }
    chat.app.clear_pending_reasoning_effort_for_session_change();
    chat.agents
        .apply_agent_to_app(&mut chat.app, current_agent_id);
    chat.app.set_status("New draft".to_owned());
}

/// Copy the conversation of a session, whichever agent worked in it, into a new session.
///
/// # Errors
/// Returns why the copy was not made.
pub async fn copy_session(
    client: &BcodeClient,
    session_id: SessionId,
) -> Result<bcode_session_models::SessionSummary, bcode_client::ClientError> {
    use bcode_session_models::{
        SESSION_DERIVATION_CONTRACT_VERSION, SessionDerivationLineage,
        SessionDerivationOperationId, SessionDerivationRequest, SessionDerivationSourcePolicy,
        SessionDerivationTerminalOutcome as Outcome,
    };
    const PRODUCER: &str = "bcode.session-list";
    let source = client.session_derivation_snapshot(session_id).await?;
    let operation_id = SessionDerivationOperationId::new();
    let outcome = client
        .derive_session(SessionDerivationRequest {
            version: SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id,
            idempotency_key: operation_id.to_string(),
            // What an agent that still works adds meanwhile is not copied.
            source_policy: SessionDerivationSourcePolicy::StablePrefix,
            cutoff_sequence: source.latest_sequence,
            destination_working_directory: None,
            destination_name: (source.title.as_ref()).map(|title| format!("[copy] {title}")),
            initial_draft: None,
            lineage: SessionDerivationLineage {
                producer: PRODUCER.to_owned(),
                operation_kind: format!("{PRODUCER}/copy"),
                selected_source_sequence: None,
            },
            source,
        })
        .await?;
    match outcome {
        Outcome::Succeeded { session } => Ok(*session),
        Outcome::Cancelled => Err(bcode_client::ClientError::Protocol(
            "the copy was cancelled".to_owned(),
        )),
        Outcome::Failed { message, .. } => Err(bcode_client::ClientError::Protocol(message)),
    }
}
