//! Composer submission flow for the TUI.

use super::effects::{SubmitMessageRequest, TuiEffect};
use super::session_flow::ActiveChat;
use super::slash_registry;

fn defer_submission_while_session_opens(chat: &mut ActiveChat) -> bool {
    if chat.opening_session_id().is_none() {
        return false;
    }
    chat.app
        .set_status("Session is still opening; message kept in composer".to_owned());
    true
}

fn retain_rejected_managed_input(chat: &mut ActiveChat) {
    if chat.app.composer().text().is_empty() {
        let text = chat.app.take_pending_submission();
        if !text.is_empty() {
            chat.app.clear_pending_submission(&text);
            chat.app.replace_composer_with(&text);
        }
    }
}

pub enum RootSubmission {
    MessageStaged(bool),
    /// The agent did not start; the text waits in the composer for another choice.
    ChooseModel,
    SlashCommand(String),
}

pub fn stage_root_submission(
    launch_working_directory: &std::path::Path,
    launch_options: super::TuiLaunchOptions,
    chat: &mut ActiveChat,
    placement: bcode_ipc::PromptPlacement,
    setting_pending: bool,
) -> RootSubmission {
    if chat.opening_session_id().is_some() {
        chat.app
            .set_status("Session is still opening; message kept in composer".to_owned());
        return RootSubmission::MessageStaged(false);
    }
    let message = chat.app.take_pending_submission();
    // Allow-listed native slash commands (for example /compact) are ordinary managed input.
    let native_passthrough = chat.app.managed_execution_session().is_some()
        && super::managed_controls::is_native_passthrough(&message);
    let is_command = !native_passthrough && slash_registry::slash_command_name(&message).is_some();
    // Without its agent the conversation takes no messages, but commands such as `/sessions` are
    // what helps then.
    let is_help = is_command && chat.app.managed_resume_unavailable();
    if !is_help
        && !chat.app.agent_is_starting()
        && chat.app.managed_execution_session().is_some_and(|owner| {
            !chat.app.managed_input_ready() || chat.attached_session_id() != Some(owner)
        })
    {
        chat.app.restore_pending_submission(&message);
        chat.app
            .set_status(if chat.app.managed_resume_unavailable() {
                "Nothing was sent, because the agent does not run. The conversation says why".into()
            } else {
                "Managed view unavailable; reattach explicitly before sending".into()
            });
        return RootSubmission::MessageStaged(false);
    }
    if is_command {
        chat.app.clear_pending_submission(&message);
        let refusal = if chat.app.agent_is_gone() {
            (!works_without_model(&message)).then_some("Choose a model with /model first")
        } else {
            (chat.app.starting_agent().is_some() && !works_without_agent(&message))
                .then_some("This command works once the agent has started")
        };
        if let Some(refusal) = refusal {
            chat.app.replace_composer_with(&message);
            chat.app.set_status(refusal.to_owned());
            return RootSubmission::MessageStaged(false);
        }
        return RootSubmission::SlashCommand(message);
    }
    if message.trim().is_empty() {
        chat.app.clear_pending_submission(&message);
        return RootSubmission::MessageStaged(false);
    }
    if chat.app.agent_is_starting()
        || chat.app.has_waiting_messages()
        || chat.app.awaits_receipt()
        || setting_pending
    {
        chat.app.clear_pending_submission(&message);
        chat.app.hold_message_as(message, placement);
        return RootSubmission::MessageStaged(true);
    }
    chat.app.restore_pending_submission(&message);
    if chat.app.starting_agent().is_some() {
        // Never send it to Bcode's own agent instead.
        return RootSubmission::ChooseModel;
    }
    chat.app.stage_submission();
    RootSubmission::MessageStaged(stage_session_message(
        launch_working_directory,
        launch_options,
        chat,
        placement,
    ))
}

/// Commands that need no agent, so that they work while one starts or after it could not start.
fn works_without_agent(message: &str) -> bool {
    use slash_registry::BuiltinCommandId as Id;
    slash_registry::slash_command_name(message)
        .and_then(slash_registry::builtin_command)
        .is_some_and(|command| {
            matches!(
                command.id(),
                Id::Version
                    | Id::Sessions
                    | Id::Search
                    | Id::New
                    | Id::Theme
                    | Id::Profile
                    | Id::Appearance
                    | Id::Streaming
                    | Id::Model
                    | Id::Exit
            )
        })
}

/// Commands that have no model work, so that they work in a session whose agent is gone.
fn works_without_model(message: &str) -> bool {
    use slash_registry::BuiltinCommandId as Id;
    slash_registry::slash_command_name(message)
        .and_then(slash_registry::builtin_command)
        .is_some_and(|command| !matches!(command.id(), Id::Compact | Id::Skill))
}

/// Send the oldest message that waits, once the agent can take it.
///
/// One goes out after the other: the next only when the agent answered that it, or its queue, has
/// the last, and none while a changed setting, such as the model, is `setting_pending`. If the agent
/// turns out not to run, all go back to the composer.
pub fn release_waiting_message(
    launch_working_directory: &std::path::Path,
    launch_options: super::TuiLaunchOptions,
    chat: &mut ActiveChat,
    setting_pending: bool,
) -> bool {
    if !chat.app.has_waiting_messages() || chat.app.starting_agent().is_some() {
        return false;
    }
    if chat.app.managed_resume_unavailable() {
        chat.app.return_waiting_to_composer(None);
        return true;
    }
    let ready = match chat.app.managed_execution_session() {
        Some(owner) => chat.app.managed_input_ready() && chat.attached_session_id() == Some(owner),
        None => chat.opening_session_id().is_none(),
    };
    if setting_pending || !ready {
        return false;
    }
    let Some(placement) = chat.app.stage_waiting_message() else {
        return false;
    };
    stage_session_message(launch_working_directory, launch_options, chat, placement)
}

fn managed_input_available(
    chat: &mut ActiveChat,
    session_id: Option<bcode_session_models::SessionId>,
) -> bool {
    if let Some(owner) = chat.app.managed_execution_session() {
        if !chat.app.managed_input_ready() {
            retain_rejected_managed_input(chat);
            chat.app.set_status(
                "Managed event continuity lost; reattach explicitly before sending".into(),
            );
            return false;
        }
        if session_id != Some(owner) {
            retain_rejected_managed_input(chat);
            chat.app
                .set_status("Managed session changed; reattach explicitly before sending".into());
            return false;
        }
    }
    true
}

/// How long a repeated interrupt keeps targeting the turn the first one named. A quick
/// second press (Esc Esc) means "stop that turn", not "also stop the follow-up that started
/// the moment it ended".
pub const INTERRUPT_REPEAT_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Which native submission an interrupt should name, so a late or repeated interrupt never
/// stops a later turn. A display-side hint only: the plugin compares it with its own active
/// submission and acknowledges without effect on mismatch.
#[derive(Debug, Clone, Default)]
pub struct NativeInterruptTarget {
    /// Submission whose native turn canonical events show running.
    running: Option<String>,
    /// Submission the last interrupt named, and when that interrupt was last requested.
    last: Option<(Option<String>, std::time::Instant)>,
}

impl NativeInterruptTarget {
    pub(crate) fn observe(&mut self, event: &bcode_session_models::SessionEvent) {
        use bcode_harness_models::{HarnessExecutionEvent, HarnessObservationKind as Kind};
        use bcode_session_models::external_harness::{
            ExternalHarnessOperationRecord as Record, ExternalHarnessRequestKind as Request,
        };
        let bcode_session_models::SessionEventKind::ExternalHarnessOperation { operation } =
            &event.kind
        else {
            return;
        };
        match &operation.record {
            Record::Configured { .. }
            | Record::RecoveryPrepared { .. }
            | Record::TransportReleased { .. } => self.running = None,
            Record::DeliveryClaimed { request } => {
                if let Request::Submit { submission, .. } = &request.kind {
                    self.running = Some(submission.submission_id.clone());
                }
            }
            Record::ObservationPage { page, .. } => {
                for observation in &page.observations {
                    if let Kind::Execution {
                        event: HarnessExecutionEvent::SubmissionTerminal { attempt, .. },
                    } = &observation.kind
                        && self.running.as_deref() == Some(attempt.submission_id.as_str())
                    {
                        self.running = None;
                    }
                }
            }
            Record::DeliveryCompleted { .. } => {}
        }
    }

    /// The submission an interrupt requested at `now` should name: the running one, or, for a
    /// repeat within [`INTERRUPT_REPEAT_WINDOW`], the one the previous interrupt named.
    pub(crate) fn target(&mut self, now: std::time::Instant) -> Option<String> {
        let target = match &self.last {
            Some((named, at)) if now.saturating_duration_since(*at) < INTERRUPT_REPEAT_WINDOW => {
                named.clone()
            }
            _ => self.running.clone(),
        };
        self.last = Some((target.clone(), now));
        target
    }
}

/// A hint for the next Enter, never authority to dispatch. Only the native acceptance
/// observation supplies an exact turn; a submission ID or a spinner cannot stand in for it.
#[derive(Debug, Clone, Default)]
pub enum NativeComposerTurn {
    #[default]
    Idle,
    Untargeted,
    Exact(String),
}

impl NativeComposerTurn {
    pub(crate) fn observe(&mut self, event: &bcode_session_models::SessionEvent) {
        use bcode_harness_models::{
            HarnessActivity, HarnessExecutionEvent, HarnessObservationKind as Kind,
        };
        use bcode_session_models::external_harness::{
            ExternalHarnessOperationRecord as Record, ExternalHarnessRequestKind as Request,
            ExternalHarnessResponseKind as Response,
        };
        let bcode_session_models::SessionEventKind::ExternalHarnessOperation { operation } =
            &event.kind
        else {
            return;
        };
        match &operation.record {
            Record::Configured { .. }
            | Record::RecoveryPrepared { .. }
            | Record::TransportReleased { .. } => *self = Self::Idle,
            Record::DeliveryClaimed { request }
                if matches!(request.kind, Request::Submit { .. }) && matches!(self, Self::Idle) =>
            {
                *self = Self::Untargeted;
            }
            Record::DeliveryCompleted { request, response }
                if matches!(request.kind, Request::Submit { .. })
                    && matches!(response.kind, Response::Failure(_))
                    && matches!(self, Self::Untargeted) =>
            {
                *self = Self::Idle;
            }
            Record::ObservationPage { page, .. } => {
                if page.status.activity == HarnessActivity::Running && matches!(self, Self::Idle) {
                    *self = Self::Untargeted;
                }
                for observation in &page.observations {
                    match &observation.kind {
                        Kind::SubmissionAccepted { native_turn_id, .. } => {
                            *self = Self::Exact(native_turn_id.clone());
                        }
                        Kind::NativeTurnTerminal { .. }
                        | Kind::Settlement { .. }
                        | Kind::SubmissionResultObserved { .. }
                        | Kind::Result { .. }
                        | Kind::Execution {
                            event: HarnessExecutionEvent::SubmissionTerminal { .. },
                        } => *self = Self::Idle,
                        Kind::Status { status } if status.activity == HarnessActivity::Settled => {
                            *self = Self::Idle;
                        }
                        // A turn that the agent began by itself can end without a result.
                        Kind::Status { status }
                            if status.activity == HarnessActivity::Idle
                                && matches!(self, Self::Untargeted) =>
                        {
                            *self = Self::Idle;
                        }
                        Kind::Status { status }
                            if status.activity == HarnessActivity::Running
                                && matches!(self, Self::Idle) =>
                        {
                            *self = Self::Untargeted;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Steering while a native turn runs is not converted into a follow-up here. Without an
/// observed turn ID the steer still goes to the client, which queues ordinary input for the
/// next native turn and refuses explicit steering before delivery with the harness's own
/// reason (it may be unable to steer at all).
fn managed_placement(
    chat: &ActiveChat,
    requested: bcode_ipc::PromptPlacement,
) -> (bcode_ipc::PromptPlacement, Option<String>) {
    use bcode_harness_models::HarnessPlacement;
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    let composer = &chat.app.managed_composer;
    if requested == FollowUp {
        return (FollowUp, None);
    }
    let turn = match &composer.placement {
        Some(HarnessPlacement::NextTurn) => return (FollowUp, None),
        Some(HarnessPlacement::Steer {
            expected_native_turn_id,
        }) => Some(expected_native_turn_id.clone()),
        None if chat.app.managed_execution_session().is_none() => return (requested, None),
        // Steering now would overtake a message that had to be queued.
        None if chat.app.queue_keeps_order() => return (FollowUp, None),
        None => match &composer.turn {
            NativeComposerTurn::Idle => return (FollowUp, None),
            NativeComposerTurn::Exact(turn) => Some(turn.clone()),
            NativeComposerTurn::Untargeted => None,
        },
    };
    (Steering, turn)
}

/// What the user can do instead when a native steer is refused, with effective key bindings.
fn steering_refusal_hint(chat: &ActiveChat) -> String {
    use super::keymap::BmuxAction;
    format!(
        "Draft kept: Queue as follow-up ({}) or interrupt the turn ({})",
        chat.app
            .shortcut_hint("chat", BmuxAction::InputSubmitFollowUp.id()),
        chat.app
            .shortcut_hint("chat", BmuxAction::AppInterrupt.id()),
    )
}

pub fn stage_session_message(
    launch_working_directory: &std::path::Path,
    launch_options: super::TuiLaunchOptions,
    chat: &mut ActiveChat,
    placement: bcode_ipc::PromptPlacement,
) -> bool {
    if defer_submission_while_session_opens(chat) {
        return false;
    }
    let session_id = chat.attached_session_id();
    if !managed_input_available(chat, session_id) {
        return false;
    }
    let message = chat.app.take_pending_submission();
    if message.trim().is_empty() {
        chat.app.clear_pending_submission(&message);
        return false;
    }
    let native_passthrough = chat.app.managed_execution_session().is_some()
        && super::managed_controls::is_native_passthrough(&message);
    if !native_passthrough && slash_registry::slash_command_name(&message).is_some() {
        chat.app.clear_pending_submission(&message);
        chat.app
            .set_status("slash command pending root navigation migration".to_owned());
        return false;
    }
    let staged = chat.app.staged_submission().expect("staged submission");
    let submission_id = staged.id().clone();
    let mut execution = launch_options.session_turn_execution_options(chat.app.permission_mode());
    let agent = staged
        .model_agent
        .clone()
        .unwrap_or_else(|| chat.app.displayed_agent());
    if chat.app.managed_execution_session().is_none() {
        tracing::info!(target: "bcode_tui::agent", ?session_id, submission = %submission_id.0,
            agent = ?agent.id, waited = staged.model_agent.is_some(), "submitting with displayed agent");
        execution.agent_profile = Some(agent.id);
    }
    let (draft_provider_plugin_id, draft_model_id, draft_account_reference) =
        draft_model_selection(chat, session_id);
    let requested = placement;
    let (placement, expected_native_turn_id) = managed_placement(chat, placement);
    // Ordinary input to a managed conversation steers when the harness can and is otherwise
    // queued for the next native turn; only explicit native steering is exact or refused.
    let steering_fallback = chat.app.managed_execution_session().is_some()
        && chat.app.managed_composer.placement.is_none();
    let steering_refusal_hint = (placement == bcode_ipc::PromptPlacement::Steering
        && !steering_fallback
        && (chat.app.managed_execution_session().is_some()
            || chat.app.managed_composer.placement.is_some()))
    .then(|| steering_refusal_hint(chat));
    // A native agent learns the conversation's Bcode agent with the next message after it
    // changes, and again after it summarized away the earlier announcement.
    let native_agent_change = if chat.app.managed_execution_session().is_some() {
        staged_native_agent_change(chat)
    } else {
        None
    };
    let native_agent = if chat.app.managed_execution_session().is_some() {
        chat.app.take_native_agent_announcement().map(|agent| {
            let name = chat.agents.name_of(&agent).to_owned();
            (agent, name)
        })
    } else {
        None
    };
    chat.app.release_submission(&submission_id, requested);
    let managed_only = chat.app.managed_execution_session().is_some()
        || chat.app.managed_composer.placement.is_some();
    if !managed_only && let Some(history) = &mut chat.app.interactive_history {
        history.submitted(submission_id.clone(), session_id);
    }
    chat.start_effect(TuiEffect::SubmitMessage {
        request: Box::new(SubmitMessageRequest {
            managed: None,
            managed_only,
            attempt_id: bcode_session_models::SessionId::new().to_string(),
            expected_native_turn_id,
            steering_refusal_hint,
            steering_fallback,
            steering_fallback_reason: None,
            submission_id,
            session_id,
            launch_working_directory: launch_working_directory.to_path_buf(),
            message,
            placement,
            provider_plugin_id: draft_provider_plugin_id,
            model_id: draft_model_id,
            account_reference: draft_account_reference,
            agent_generation: agent.generation,
            native_agent,
            native_agent_change,
            native_denials: pending_native_denials(chat),
            reasoning_effort: chat.app.reasoning_effort().map(ToOwned::to_owned),
            reasoning_summary: chat.app.reasoning_summary().map(ToOwned::to_owned),
            reasoning_effort_generation: chat.app.pending_reasoning_effort_generation(),
            execution,
            event_sender: chat.event_sender.clone(),
        }),
    });
    chat.app.set_status("sending message…".to_owned());
    true
}

/// The provider, model and account chosen for a conversation that gets its session with its first
/// message; a session has its own.
fn draft_model_selection(
    chat: &ActiveChat,
    session_id: Option<bcode_session_models::SessionId>,
) -> (Option<String>, Option<String>, Option<String>) {
    if session_id.is_some() {
        return (None, None, None);
    }
    let own = |value: Option<&str>| value.map(ToOwned::to_owned);
    (
        own(chat.app.selected_provider_plugin_id()),
        own(chat.app.selected_model_id()),
        own(chat.app.selected_account_reference()),
    )
}

/// Native requests denied since a managed conversation's last message, told to its native
/// agent with the next one.
fn pending_native_denials(chat: &ActiveChat) -> Vec<String> {
    if chat.app.managed_execution_session().is_none() {
        return Vec::new();
    }
    chat.app
        .session_view_snapshot()
        .runtime
        .pending_native_denials
        .denials
        .iter()
        .map(|denial| denial.text.clone())
        .collect()
}

/// The agent staged for a native conversation, when it differs from the session's agent. A
/// selection that cycled back to the session's agent is simply dropped.
fn staged_native_agent_change(chat: &mut ActiveChat) -> Option<super::effects::NativeAgentChange> {
    let agent_id = chat.app.pending_agent_id()?.to_owned();
    if agent_id == chat.app.current_agent_id() {
        let _ = chat.app.take_pending_agent();
        return None;
    }
    let read_only = chat
        .agents
        .get(&agent_id)
        .is_some_and(|agent| agent.read_only);
    let mode = super::managed_controls::permission_mode_for_agent(read_only);
    let current_mode = chat
        .app
        .managed_settings()
        .permission_mode
        .unwrap_or(bcode_harness_models::HarnessPermissionMode::Default);
    Some(super::effects::NativeAgentChange {
        agent_id,
        mode: (mode != current_mode).then_some(mode),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_managed_composer_fences_discontinuity_and_foreign_session_without_fallback() {
        use crate::session_flow::{AgentCatalog, ChatSessionAttachment};
        let owner = bcode_session_models::SessionId::new();
        let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
        let mut chat = ActiveChat {
            app: crate::app::BmuxApp::new_with_history(Some(owner), &[], &[]),
            agents: AgentCatalog::default(),
            attachment: ChatSessionAttachment::Attached { session_id: owner },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: crate::effects::TuiEffectQueue::default(),
        };
        chat.app.set_managed_execution(owner);
        chat.app.replace_composer_with("native-only input");
        chat.app.stage_submission();
        assert!(stage_session_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            &mut chat,
            bcode_ipc::PromptPlacement::Steering
        ));
        let (effects, _) = chat.pending_effects.drain_runtime();
        let request = effects
            .into_iter()
            .find_map(|entry| match entry.effect {
                TuiEffect::SubmitMessage { request } => Some(request),
                _ => None,
            })
            .unwrap();
        assert!(request.managed_only);
        assert_eq!(request.session_id, Some(owner));
        assert_eq!(request.placement, bcode_ipc::PromptPlacement::FollowUp);
        assert!(request.provider_plugin_id.is_none() && request.model_id.is_none());
        chat.app.replace_composer_with("keep this input");
        chat.app.stage_submission();
        chat.app.suspend_managed_input();
        assert!(!stage_session_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            &mut chat,
            bcode_ipc::PromptPlacement::Steering
        ));
        assert!(chat.pending_effects.drain_runtime().0.is_empty());
        assert_eq!(chat.app.composer().text(), "keep this input");
        chat.app.set_managed_execution(owner);
        chat.attachment = ChatSessionAttachment::Attached {
            session_id: bcode_session_models::SessionId::new(),
        };
        assert!(!stage_session_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            &mut chat,
            bcode_ipc::PromptPlacement::FollowUp
        ));
        assert!(chat.pending_effects.drain_runtime().0.is_empty());
        assert_eq!(chat.app.managed_execution_session(), Some(owner));
        drop(chat);
    }

    #[test]
    fn native_message_carries_the_staged_agent_and_only_a_changed_mode() {
        use super::super::effects::NativeAgentChange;
        use super::super::session_flow::{ActiveChat, AgentCatalog, ChatSessionAttachment};
        use bcode_harness_models::{HarnessPermissionMode, HarnessSessionSetting};
        let agent = |id: &str, read_only: bool| bcode_agent_profile::AgentInfo {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            badge: None,
            accent: None,
            aliases: Vec::new(),
            is_default: !read_only,
            read_only,
        };
        let session_id = bcode_session_models::SessionId::new();
        let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
        let mut chat = ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(Some(session_id), &[], &[]),
            agents: AgentCatalog::from_agents(vec![agent("build", false), agent("plan", true)]),
            attachment: ChatSessionAttachment::Attached { session_id },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        };
        chat.app.set_managed_execution(session_id);
        chat.agents.apply_agent_to_app(&mut chat.app, "build");
        let send = |chat: &mut ActiveChat| {
            chat.app.replace_composer_with("native input");
            chat.app.stage_submission();
            assert!(stage_session_message(
                std::path::Path::new("."),
                crate::TuiLaunchOptions::default(),
                chat,
                bcode_ipc::PromptPlacement::FollowUp
            ));
            let (effects, _) = chat.pending_effects.drain_runtime();
            effects
                .into_iter()
                .find_map(
                    |crate::effects::ScheduledEffect { effect, .. }| match effect {
                        TuiEffect::SubmitMessage { request } => Some(request),
                        _ => None,
                    },
                )
                .unwrap()
        };

        // The first message announces the session's agent; nothing changes.
        let request = send(&mut chat);
        assert_eq!(request.native_agent_change, None);
        assert_eq!(
            request.native_agent.map(|(id, _)| id).as_deref(),
            Some("build")
        );

        // A staged read-only agent switches the native agent to plan mode with the message,
        // and is the agent announced with it.
        chat.app.set_pending_agent("plan", None);
        let request = send(&mut chat);
        assert_eq!(
            request.native_agent_change,
            Some(NativeAgentChange {
                agent_id: "plan".into(),
                mode: Some(HarnessPermissionMode::Plan),
            })
        );
        assert_eq!(
            request.native_agent.map(|(id, _)| id).as_deref(),
            Some("plan")
        );
        assert_eq!(
            chat.app.current_agent_id(),
            "build",
            "committed only once sent"
        );

        // When the native agent is already in that mode, only the agent changes.
        chat.app
            .apply_managed_setting(&HarnessSessionSetting::PermissionMode {
                mode: HarnessPermissionMode::Plan,
            });
        let request = send(&mut chat);
        assert_eq!(
            request.native_agent_change,
            Some(NativeAgentChange {
                agent_id: "plan".into(),
                mode: None,
            })
        );

        // A selection that cycled back to the session's agent changes nothing.
        chat.app.commit_submitted_agent(chat.app.displayed_agent());
        chat.app.set_pending_agent("plan", None);
        let request = send(&mut chat);
        assert_eq!(request.native_agent_change, None);
        assert_eq!(chat.app.pending_agent_id(), None);
        drop(chat);
    }

    #[test]
    fn native_composer_stages_explicit_placement_and_attempt_without_model_dispatch() {
        use super::super::session_flow::{ActiveChat, AgentCatalog, ChatSessionAttachment};
        let session_id = bcode_session_models::SessionId::new();
        let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
        let mut chat = ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(Some(session_id), &[], &[]),
            agents: AgentCatalog::default(),
            attachment: ChatSessionAttachment::Attached { session_id },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        };
        for expected in [None, Some("turn-7".to_owned())] {
            chat.app.managed_composer.placement = Some(expected.clone().map_or(
                bcode_harness_models::HarnessPlacement::NextTurn,
                |expected_native_turn_id| bcode_harness_models::HarnessPlacement::Steer {
                    expected_native_turn_id,
                },
            ));
            chat.app.replace_composer_with("native input");
            chat.app.stage_submission();
            assert!(stage_session_message(
                std::path::Path::new("."),
                crate::TuiLaunchOptions::default(),
                &mut chat,
                bcode_ipc::PromptPlacement::Steering
            ));
            let (effects, _) = chat.pending_effects.drain_runtime();
            let request = effects
                .into_iter()
                .find_map(|entry| match entry.effect {
                    TuiEffect::SubmitMessage { request } => Some(request),
                    _ => None,
                })
                .unwrap();
            assert!(request.managed_only);
            assert!(
                request.managed.is_none(),
                "staging must not invent a target"
            );
            assert_ne!(request.attempt_id, request.submission_id.0);
            assert_eq!(request.expected_native_turn_id, expected);
            assert_eq!(
                request.placement,
                if expected.is_some() {
                    bcode_ipc::PromptPlacement::Steering
                } else {
                    bcode_ipc::PromptPlacement::FollowUp
                }
            );
        }
        drop(chat);
    }

    #[test]
    fn submission_preserves_observed_connection_for_new_and_existing_sessions() {
        use super::super::app::{BmuxApp, DaemonConnectionState};
        use super::super::session_flow::{ActiveChat, AgentCatalog, ChatSessionAttachment};
        for attached in [false, true] {
            for connection in [
                DaemonConnectionState::Connected,
                DaemonConnectionState::Connecting,
                DaemonConnectionState::IdleOffline,
                DaemonConnectionState::Unavailable,
            ] {
                let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
                let session_id = attached.then(bcode_session_models::SessionId::new);
                let mut chat = ActiveChat {
                    app: BmuxApp::new_with_history(session_id, &[], &[]),
                    agents: AgentCatalog::default(),
                    attachment: session_id.map_or(ChatSessionAttachment::Draft, |session_id| {
                        ChatSessionAttachment::Attached { session_id }
                    }),
                    event_sender,
                    event_receiver,
                    event_task: None,
                    opening_session_progress: None,
                    pending_effects: super::super::effects::TuiEffectQueue::default(),
                };
                chat.app.set_daemon_connection(connection);
                chat.app.replace_composer_with("fresh message");
                chat.app.stage_submission();
                assert!(stage_session_message(
                    std::path::Path::new("."),
                    crate::TuiLaunchOptions::default(),
                    &mut chat,
                    bcode_ipc::PromptPlacement::FollowUp
                ));
                assert_eq!(chat.app.daemon_connection(), connection);
                assert_eq!(chat.app.status(), "sending message…");
                assert_eq!(chat.pending_effects.queued_agent_id(), Some("build"));
                assert!(chat.pending_effects.queued_execution_options().is_some());
                drop(chat);
            }
        }
    }

    #[test]
    fn opening_session_defers_message_without_consuming_composer_text() {
        let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
        let session_id = bcode_session_models::SessionId::new();
        let mut chat = super::super::session_flow::ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(Some(session_id), &[], &[]),
            agents: super::super::session_flow::AgentCatalog::default(),
            attachment: super::super::session_flow::ChatSessionAttachment::Opening {
                session_id,
                anchor_sequence: None,
            },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        };
        chat.app.replace_composer_with("message after migration");
        chat.app.stage_submission();

        assert!(defer_submission_while_session_opens(&mut chat));
        assert_eq!(
            chat.app.take_pending_submission(),
            "message after migration"
        );
        assert!(chat.app.status().contains("still opening"));
    }

    #[test]
    fn active_plugin_status_does_not_block_ordinary_composer_staging() {
        let mut app = super::super::app::BmuxApp::new_with_history(None, &[], &[]);
        app.set_plugin_status(vec![bcode_session_view_models::PluginStatusView {
            plugin_id: "bcode.loop".to_owned(),
            note_id: "loop-active".to_owned(),
            text: "Loop active".to_owned(),
            priority: 1,
            metadata: std::collections::BTreeMap::new(),
        }]);
        app.paste_composer_text("manual steering");
        app.stage_submission();

        assert_eq!(app.take_pending_submission(), "manual steering");
        let status = app.plugin_status().next().map(|status| status.text.clone());
        drop(app);
        assert_eq!(status.as_deref(), Some("Loop active"));
    }
}
