//! Managed-conversation state transitions for native dialogs, settings and models.
//!
//! This module adapts `SessionView` pending external interactions into the existing native
//! permission dialog and question surface, and turns user decisions into managed effects.
//! Policy (allow-lists, adapters, response identities) lives in `managed_controls`.

use bcode_harness_models::{
    HarnessServiceResponse, HarnessServiceResponseKind, HarnessSessionSetting,
};
use bcode_session_view_models::external::ExternalInteractionKind;

use super::app::ManagedExitRequest;
use super::chat_loop::ChatLoopState;
use super::effects::TuiEffect;
use super::managed_controls::{
    self, ManagedAnswer, ManagedInteractionKey, ManagedResponseOutcome, interaction_key,
};
use super::permission_dialog::{
    PermissionDialogResolution, PermissionDialogState, PermissionOrigin,
};
use super::session_flow::ActiveChat;
use super::slash_commands::SlashCommandOutcome;

fn current_pending(
    chat: &ActiveChat,
    loop_state: &ChatLoopState,
) -> Vec<bcode_session_view_models::external::ExternalInteractionView> {
    let generation = loop_state.managed_generation();
    chat.app
        .pending_external_interactions()
        .iter()
        .filter(|view| Some(view.provenance.generation) == generation)
        .cloned()
        .collect()
}

fn managed_dialog_key(dialog: &PermissionDialogState) -> Option<ManagedInteractionKey> {
    match dialog.origin() {
        PermissionOrigin::Managed {
            generation,
            request_id,
        } => Some((*generation, request_id.clone())),
        PermissionOrigin::Native => None,
    }
}

const APPROVAL_STATUS: &str = "Native approval requested; approve or deny";
const QUESTION_STATUS: &str = "Native question awaiting your answer";
const ASSISTANCE_STATUS: &str = "Native assistance requested; reply below";
/// Statuses that describe a presented native prompt waiting on the user.
const PROMPT_STATUSES: [&str; 3] = [APPROVAL_STATUS, QUESTION_STATUS, ASSISTANCE_STATUS];

/// Present the next pending managed interaction through the native dialog or question
/// surface, and withdraw presentations whose interaction is no longer pending.
///
/// Returns whether presentation state changed.
pub fn reconcile_interactions(chat: &mut ActiveChat, loop_state: &mut ChatLoopState) -> bool {
    let Some(owner) = chat.app.managed_execution_session() else {
        return false;
    };
    if resume_ended_native(chat, loop_state) {
        return true;
    }
    let pending = current_pending(chat, loop_state);
    let live = pending
        .iter()
        .map(interaction_key)
        .collect::<std::collections::BTreeSet<_>>();
    let presented_withdrawn = loop_state.managed_interactions.retain_pending(&pending);
    let dialog_withdrawn = loop_state
        .permission_dialog
        .as_ref()
        .and_then(managed_dialog_key)
        .is_some_and(|key| !live.contains(&key));
    if dialog_withdrawn {
        loop_state.permission_dialog = None;
    }
    let surface_withdrawn = loop_state
        .interactive_surface
        .as_ref()
        .and_then(|surface| {
            managed_controls::parse_surface_interaction_id(surface.interaction_id())
        })
        .is_some_and(|key| !live.contains(&key));
    if surface_withdrawn {
        loop_state.interactive_surface = None;
    }
    let mut changed = presented_withdrawn || dialog_withdrawn || surface_withdrawn;
    // A prompt answered elsewhere (by the agent's policy, permission bypass or another client)
    // takes its "awaiting you" status with it; a next prompt below sets its own.
    if changed && PROMPT_STATUSES.contains(&chat.app.status()) {
        chat.app.set_status(String::new());
    }
    for key in loop_state.managed_interactions.stale_surface_keys(&live) {
        changed |= loop_state
            .interactive_surface_queue
            .remove(&managed_controls::surface_interaction_id(&key));
    }
    // A presentation the host closed for another reason (session change, cancellation) no
    // longer blocks the next interaction; it stays pending and may be presented again.
    if let Some(presented) = loop_state.managed_interactions.presented().cloned() {
        let surface_id = managed_controls::surface_interaction_id(&presented);
        let shown = loop_state
            .permission_dialog
            .as_ref()
            .and_then(managed_dialog_key)
            .is_some_and(|key| key == presented)
            || loop_state
                .interactive_surface
                .as_ref()
                .is_some_and(|surface| surface.interaction_id() == surface_id)
            || loop_state.interactive_surface_queue.contains(&surface_id);
        if !shown {
            loop_state.managed_interactions.clear_presented();
        }
    }
    if loop_state.permission_dialog.is_some() || loop_state.interactive_surface.is_some() {
        return changed;
    }
    let Some(view) = loop_state
        .managed_interactions
        .next_to_present(&pending)
        .cloned()
    else {
        return changed;
    };
    let key = interaction_key(&view);
    match view.interaction_kind {
        ExternalInteractionKind::Approval => {
            loop_state.permission_dialog = Some(PermissionDialogState::managed(
                managed_controls::approval_permission_view(owner, &view),
                key.0,
                key.1.clone(),
            ));
            chat.app.set_status(APPROVAL_STATUS.to_owned());
        }
        ExternalInteractionKind::Question | ExternalInteractionKind::Assistance => {
            let Some(request) = managed_controls::question_surface_request(&view) else {
                return changed;
            };
            let _queued = loop_state.interactive_surface_queue.enqueue(request, None);
            loop_state.managed_interactions.note_surface(key.clone());
            chat.app.set_status(
                if view.interaction_kind == ExternalInteractionKind::Question {
                    QUESTION_STATUS
                } else {
                    ASSISTANCE_STATUS
                }
                .to_owned(),
            );
        }
    }
    loop_state.managed_interactions.present(key);
    true
}

/// When the attached native process has ended, resume it: the conversation is recovered
/// under a new generation without replaying any input. A resume that is under way is not asked for
/// again. Returns whether recovery started.
fn resume_ended_native(chat: &mut ActiveChat, loop_state: &ChatLoopState) -> bool {
    let ended = chat.app.session_view_snapshot().native_connection_ended;
    if ended.is_none()
        || ended != loop_state.managed_generation()
        || chat.app.managed_resume_unavailable()
        || chat.app.agent_is_starting()
    {
        return false;
    }
    let label = chat
        .app
        .managed_label()
        .unwrap_or("The native agent")
        .to_owned();
    chat.app.request_managed_exit(ManagedExitRequest::Recover);
    chat.app
        .set_status(format!("{label} stopped; resuming the conversation…"));
    true
}

/// Resume the agent that ended with ownership `generation`. Another window may do so at the same
/// time, which is just as good: whatever ends first is waited for, and the binding says how it went.
pub async fn resume_agent(
    commands: bcode_client::ManagedSessionCommandHandle,
    generation: u64,
) -> Result<crate::StartedAgent, String> {
    let resumed = commands
        .recover(generation, uuid::Uuid::new_v4().to_string())
        .await;
    match commands.settled_binding().await {
        Ok(binding) if binding.target.generation() > generation => Ok(crate::StartedAgent {
            session_id: commands.session_id(),
            target: Some(binding.target),
        }),
        settled => {
            // Whoever else resumed it had no success either, so that nobody has it now.
            let is_gone = settled.is_err();
            let reason = (resumed.err()).filter(|error| is_own_reason(error, is_gone));
            Err(super::runtime::resume_failure(reason.as_ref()))
        }
    }
}

/// Whether `error`, with which the daemon refused a resume, says why the agent does not run. That
/// another window was resuming it at that moment says nothing about how that ended.
fn is_own_reason(error: &bcode_client::ClientError, is_gone: bool) -> bool {
    let is_of_another = super::runtime::says_another_window_resumes(error)
        || is_gone && super::runtime::is_managed_conflict(error);
    !is_of_another
}

#[test]
fn a_resume_of_another_window_is_no_reason_for_a_failure() {
    let refused = |code: &str| bcode_client::ClientError::Server {
        code: code.into(),
        message: "the agent of this session is starting".into(),
    };
    let starting = refused(bcode_plugin_sdk::managed_session::SESSION_STARTING);
    assert!(!is_own_reason(&starting, true));
    assert!(!is_own_reason(&starting, false));
    assert!(!is_own_reason(&refused("managed_session_conflict"), true));
    assert!(is_own_reason(&refused("managed_session_conflict"), false));
    assert!(is_own_reason(&refused("managed_session_signed_out"), true));
}

fn dispatch_response(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    key: &ManagedInteractionKey,
    value: bcode_harness_models::HarnessResponseValue,
) {
    if loop_state.managed_interactions.is_in_flight(key) {
        chat.app
            .set_status("A native response for this request is still pending".to_owned());
        return;
    }
    let response_id = loop_state.managed_interactions.response_id(key);
    loop_state.managed_interactions.begin(key, value.clone());
    chat.start_effect(TuiEffect::RespondManagedInteraction {
        generation: key.0,
        request_id: key.1.clone(),
        response_id,
        value,
    });
    chat.app.set_status("Sending native response…".to_owned());
}

/// Send `answer` on, which the end of the view before broke off. Under the same identity the daemon
/// takes it once, or tells what it recorded. It is dropped if nothing waits for it any more.
pub fn resume_answer(chat: &mut ActiveChat, loop_state: &mut ChatLoopState, answer: ManagedAnswer) {
    if !current_pending(chat, loop_state)
        .iter()
        .any(|view| interaction_key(view) == answer.key)
    {
        return;
    }
    loop_state
        .managed_interactions
        .keep_response_id(&answer.key, answer.response_id);
    dispatch_response(chat, loop_state, &answer.key, answer.value);
}

/// Route a permission-dialog decision to its recipient and close the dialog.
pub fn dispatch_permission_resolution(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    resolution: &PermissionDialogResolution,
) {
    let Some(dialog) = loop_state.permission_dialog.take() else {
        return;
    };
    match dialog.origin() {
        PermissionOrigin::Managed {
            generation,
            request_id,
        } => {
            let key = (*generation, request_id.clone());
            dispatch_response(
                chat,
                loop_state,
                &key,
                bcode_harness_models::HarnessResponseValue::Approval {
                    approved: resolution.approved,
                    // The native agent learns that the user, not a rule, refused it.
                    reason: (!resolution.approved).then(|| {
                        bcode_session_view::external_projection::USER_DENIAL_REASON.to_owned()
                    }),
                },
            );
        }
        PermissionOrigin::Native => {
            let permission_id = dialog.permission().permission_id.clone();
            let batch_id = dialog
                .permission()
                .batch
                .as_ref()
                .map(|batch| batch.batch_id.clone());
            let remember_scope = resolution
                .remember_option
                .and_then(|index| dialog.permission().remember_options.get(index))
                .map(|option| option.scope);
            chat.start_effect(TuiEffect::ResolvePermission {
                permission_id,
                approved: resolution.approved,
                remember: resolution.remember,
                apply_to_batch: resolution.apply_to_batch,
                batch_id,
                remember_scope,
            });
            chat.app
                .set_status(format!("resolving permission: {}", resolution.label));
        }
    }
}

/// Handle a question-surface resolution for a managed interaction.
/// Returns `false` when the interaction id is not a managed one.
pub fn resolve_surface(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    interaction_id: &str,
    resolution: &bcode_session_models::ToolExchangeResolution,
) -> bool {
    let Some(key) = managed_controls::parse_surface_interaction_id(interaction_id) else {
        return false;
    };
    let view = current_pending(chat, loop_state)
        .into_iter()
        .find(|view| interaction_key(view) == key);
    let value = view
        .as_ref()
        .and_then(|view| managed_controls::question_response_value(view, resolution));
    if let Some(value) = value {
        dispatch_response(chat, loop_state, &key, value);
    } else {
        loop_state.managed_interactions.dismiss(&key);
        chat.app.set_status(if view.is_some() {
            "Native request left unanswered; /permissions shows it again".to_owned()
        } else {
            "Native request is no longer pending".to_owned()
        });
    }
    true
}

/// A message sent while the native agent's question is open answers that question, as in the
/// native tool. Until the question was read, the message is an ordinary one. Returns whether `text` was used as an answer; the open question's inline box
/// closes because the question is now answered.
pub fn answer_open_question(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    text: &str,
) -> bool {
    if chat.app.managed_execution_session().is_none() || text.trim().is_empty() {
        return false;
    }
    let Some(view) = current_pending(chat, loop_state).into_iter().find(|view| {
        view.interaction_kind == ExternalInteractionKind::Question
            && loop_state.managed_interactions.presented() == Some(&interaction_key(view))
    }) else {
        return false;
    };
    let key = interaction_key(&view);
    if loop_state.managed_interactions.is_in_flight(&key) {
        return false;
    }
    let surface_id = managed_controls::surface_interaction_id(&key);
    if !loop_state
        .interactive_surface
        .as_ref()
        .is_some_and(|surface| surface.interaction_id() == surface_id && surface.was_read())
    {
        return false;
    }
    loop_state.interactive_surface = None;
    dispatch_response(
        chat,
        loop_state,
        &key,
        bcode_harness_models::HarnessResponseValue::Answer {
            choice_id: None,
            text: text.to_owned(),
        },
    );
    true
}

/// Show the daemon's held input and the outcome of a withdrawal.
pub fn apply_queue_result(
    chat: &mut ActiveChat,
    withdrawal: Option<(String, bool)>,
    result: Result<
        bcode_plugin_sdk::managed_session::ManagedQueuedInput,
        bcode_client::ClientError,
    >,
) {
    let label = chat
        .app
        .managed_label()
        .unwrap_or("The native agent")
        .to_owned();
    let Ok(queue) = result else {
        settle_doubtful(chat, None);
        if withdrawal.is_some() {
            chat.app
                .set_status("Could not withdraw that message; it stays queued".into());
        }
        return;
    };
    if let Some((submission_id, edit)) = withdrawal {
        let text = chat
            .app
            .managed_queue()
            .iter()
            .find(|input| input.submission_id == submission_id)
            .map(|input| {
                bcode_session_view::external_projection::split_agent_block(&input.text)
                    .1
                    .to_owned()
            });
        let status = match (queue.withdrawn, edit, text) {
            (true, true, Some(text)) => {
                let draft = chat.app.composer().text().to_owned();
                let combined = if draft.trim().is_empty() {
                    text
                } else {
                    format!("{text}\n\n{draft}")
                };
                chat.app.replace_composer_with(&combined);
                "Withdrawn from the queue; edit it and send again".to_owned()
            }
            (true, _, _) => "Withdrawn from the queue; it will not be sent".to_owned(),
            (false, _, _) => format!("Already sent to {label}; it can no longer be withdrawn"),
        };
        chat.app.set_status(status);
    }
    let held: Vec<bcode_session_models::external_harness::QueuedNativeInput> =
        queue.queued.into_iter().map(Into::into).collect();
    chat.app.sync_managed_queue(&held);
    settle_doubtful(chat, Some(&held));
}

/// Find out what became of the message that an earlier view of the conversation sent, now that the
/// daemon told what it holds, or that it does not tell.
fn settle_doubtful(
    chat: &mut ActiveChat,
    held: Option<&[bcode_session_models::external_harness::QueuedNativeInput]>,
) {
    use bcode_session_view::external_projection::original_submission_id;
    let Some(doubtful) = chat.app.take_doubtful() else {
        return;
    };
    let id = doubtful.id().clone();
    if held.is_some_and(|held| {
        held.iter()
            .any(|input| original_submission_id(&input.submission_id) == id.0)
    }) {
        chat.app.mark_managed_queued(&id);
        chat.app.settle_released(&id);
        chat.app
            .set_status("Reconnected. Your last message is queued.".to_owned());
        return;
    }
    if doubtful.was_taken() {
        chat.app.settle_released(&id);
        chat.app
            .set_status("Reconnected. Your last message arrived.".to_owned());
        return;
    }
    if doubtful.repeatable {
        // The daemon compares the identities: it answers what became of it, or takes it now.
        chat.app
            .managed_composer
            .requests
            .insert(id.0.clone(), doubtful.request.clone());
        let directory = chat
            .app
            .working_directory()
            .map_or_default(std::path::Path::to_path_buf);
        if super::chat_loop::resend_retained_native(chat, &id.0, &directory) {
            return;
        }
    }
    super::chat_loop::give_back_uncertain(chat, &id, doubtful.text());
}

/// Withdraw the newest queued message, returning its text to the composer when `edit`.
pub fn withdraw_newest_queued(chat: &mut ActiveChat, edit: bool) -> bool {
    if chat.app.managed_execution_session().is_none() {
        return false;
    }
    let Some(newest) = chat.app.managed_queue().last() else {
        return false;
    };
    let submission_id = newest.submission_id.clone();
    chat.start_effect(TuiEffect::WithdrawManagedQueued {
        submission_id,
        edit,
    });
    true
}

/// Apply one managed response outcome without retrying it.
pub fn apply_response_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    key: &ManagedInteractionKey,
    response_id: &str,
    result: &Result<HarnessServiceResponse, bcode_client::ClientError>,
) {
    let outcome = managed_controls::classify_response(result);
    loop_state.managed_interactions.finish(key, outcome);
    chat.app.set_status(match (outcome, result) {
        (ManagedResponseOutcome::Acknowledged, _) => "Native response recorded".to_owned(),
        (ManagedResponseOutcome::Refused, Ok(response)) => format!(
            "Native response refused ({}); /permissions to review it again",
            response_kind_label(response)
        ),
        (ManagedResponseOutcome::Refused, Err(error)) => {
            format!("Native response refused: {error}; /permissions to review it again")
        }
        (ManagedResponseOutcome::Uncertain, _) => format!(
            "Native response outcome is uncertain and was not retried; /permissions reuses response {response_id}"
        ),
    });
    let _changed = reconcile_interactions(chat, loop_state);
}

fn response_kind_label(response: &HarnessServiceResponse) -> String {
    match &response.kind {
        HarnessServiceResponseKind::Failure { response: failure } => {
            format!("{failure:?}").to_lowercase()
        }
        _ => "unexpected response".to_owned(),
    }
}

fn setting_label(setting: &HarnessSessionSetting) -> String {
    match setting {
        HarnessSessionSetting::Model { model_id } => model_id.clone(),
        HarnessSessionSetting::PermissionMode { mode } => {
            managed_controls::permission_mode_label(*mode).to_owned()
        }
    }
}

/// Start one managed setting change with a fresh retained mutation identity.
pub fn start_configure(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    setting: HarnessSessionSetting,
) {
    let Some(generation) = loop_state.managed_generation() else {
        chat.app
            .set_status("Native settings require an attached managed conversation".to_owned());
        return;
    };
    if loop_state.managed_configure_in_flight.is_some() {
        chat.app.set_status(
            "A native setting change is still pending; wait for its outcome".to_owned(),
        );
        return;
    }
    let mutation_id = uuid::Uuid::new_v4().to_string();
    loop_state.managed_configure_in_flight = Some(mutation_id.clone());
    chat.app
        .set_status(format!("Requesting {}…", setting_label(&setting)));
    chat.start_effect(TuiEffect::ConfigureManagedSession {
        generation,
        mutation_id,
        setting,
    });
}

/// Cycle Bcode's agents in a native conversation, as in any Bcode conversation: the choice is
/// staged for the next message, which applies it to the session and the native agent's mode.
pub fn cycle_native_agent(chat: &mut ActiveChat) {
    if chat.agents.is_empty() {
        chat.replace_effect(TuiEffect::LoadAgentCatalog);
        chat.app.set_status("Agents are still loading".to_owned());
        return;
    }
    super::chat_loop::cycle_session_agent(chat);
}

/// Note in the transcript that a staged agent now applies to the native agent.
pub fn note_native_agent_switch(chat: &mut ActiveChat, agent_id: &str) {
    let read_only = chat
        .agents
        .get(agent_id)
        .is_some_and(|agent| agent.read_only);
    let name = chat.agents.name_of(agent_id).to_owned();
    let label = chat
        .app
        .managed_label()
        .unwrap_or("The native agent")
        .to_owned();
    chat.app.push_ephemeral_system_plain(if read_only {
        format!("Switched to the {name} agent: {label} plans without changing files.")
    } else {
        format!("Switched to the {name} agent.")
    });
}

/// Apply one managed setting outcome. Ambiguous outcomes are reported, never replayed.
pub fn apply_configure_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    mutation_id: &str,
    setting: &HarnessSessionSetting,
    result: &Result<HarnessServiceResponse, bcode_client::ClientError>,
) {
    if loop_state.managed_configure_in_flight.as_deref() == Some(mutation_id) {
        loop_state.managed_configure_in_flight = None;
    }
    let label = setting_label(setting);
    let mut status = match result {
        Ok(response) => match &response.kind {
            HarnessServiceResponseKind::Acknowledged { .. } => {
                chat.app.apply_managed_setting(setting);
                format!("Switched to {label}")
            }
            HarnessServiceResponseKind::Failure {
                response: bcode_harness_models::HarnessFailure::Unsupported,
            } => {
                format!("This native harness cannot switch to {label} mid-session")
            }
            HarnessServiceResponseKind::Failure {
                response: bcode_harness_models::HarnessFailure::Uncertain,
            } => {
                format!("Switching to {label} has an uncertain outcome; it was not retried")
            }
            // The conversation says why.
            _ => {
                let stays = chat
                    .app
                    .managed_model_id()
                    .filter(|_| matches!(setting, HarnessSessionSetting::Model { .. }))
                    .map_or_else(String::new, |model| format!("; {model} stays in use"));
                format!(
                    "Not switched to {label} ({}){stays}",
                    response_kind_label(response)
                )
            }
        },
        Err(bcode_client::ClientError::Server { code, .. })
            if code == "managed_session_unsupported" =>
        {
            format!("This native harness cannot switch to {label} mid-session")
        }
        Err(error) => format!("Switching to {label} did not complete: {error}; it was not retried"),
    };
    let applied = matches!(result, Ok(response)
        if matches!(response.kind, HarnessServiceResponseKind::Acknowledged { .. }));
    if !applied && chat.app.has_waiting_messages() {
        // They were written for the new setting, so the user decides again.
        chat.app.return_waiting_to_composer(None);
        status.push_str(". Your message is back in the composer");
    }
    chat.app.set_status(status);
}

/// Apply managed-specific meanings of slash outcomes; returns the outcome when the ordinary
/// handler should apply it.
pub fn intercept_slash_outcome(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    outcome: SlashCommandOutcome,
) -> Option<SlashCommandOutcome> {
    if chat.app.managed_execution_session().is_none() {
        return Some(outcome);
    }
    match outcome {
        SlashCommandOutcome::ManagedConfigure(setting) => {
            start_configure(chat, loop_state, setting);
        }
        SlashCommandOutcome::PickModel => {
            super::chat_loop::request_execution_picker(chat, loop_state);
        }
        SlashCommandOutcome::ReviewPermissions => {
            loop_state.managed_interactions.review_again();
            if !reconcile_interactions(chat, loop_state) {
                chat.app
                    .set_status("No unanswered native requests".to_owned());
            }
        }
        SlashCommandOutcome::NewDraftSession => {
            chat.app
                .request_managed_exit(ManagedExitRequest::Navigate(None));
            chat.app
                .set_status("Leaving the managed conversation to start a new session…".to_owned());
        }
        other => return Some(other),
    }
    None
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use bcode_session_view_models::external::{
        ExternalActionKind, ExternalActionView, ExternalChoiceView, ExternalInteractionView,
        ExternalProvenanceView,
    };

    /// Stands for a question whose content does not matter.
    struct UnusedSurface;

    impl bcode_plugin_sdk::tui::PluginTuiSurface for UnusedSurface {
        fn id(&self) -> &'static str {
            "unused"
        }

        fn title(&self) -> &'static str {
            "Unused"
        }

        fn render(
            &mut self,
            _area: bmux_tui::geometry::Rect,
            _frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
        ) {
        }

        fn handle_event(
            &mut self,
            _event: &bmux_tui::event::Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            bcode_plugin_sdk::tui::PluginTuiAction::None
        }
    }

    fn chat(owner: bcode_session_models::SessionId) -> ActiveChat {
        let (event_sender, event_receiver) = super::super::history_flow::session_stream_channel();
        let mut app = super::super::app::BmuxApp::new_with_history(Some(owner), &[], &[]);
        app.set_managed_execution(owner);
        ActiveChat {
            app,
            agents: super::super::session_flow::AgentCatalog::default(),
            attachment: super::super::session_flow::ChatSessionAttachment::Attached {
                session_id: owner,
            },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        }
    }

    pub fn interaction(kind: ExternalInteractionKind, request_id: &str) -> ExternalInteractionView {
        ExternalInteractionView {
            request_id: request_id.into(),
            provenance: ExternalProvenanceView {
                session_id: "s".into(),
                instance_id: "claude".into(),
                plugin_id: "p".into(),
                native_session_id: "n".into(),
                generation: 1,
            },
            interaction_kind: kind,
            kind: "k".into(),
            prompt: "Allow?".into(),
            scope: String::new(),
            choices: vec![ExternalChoiceView {
                id: "yes".into(),
                label: "Yes".into(),
                description: None,
            }],
            tool_name: Some("Bash".into()),
            input_preview: Some(r#"{"command":"ls"}"#.into()),
            response: ExternalActionView {
                action: ExternalActionKind::Approve,
                enabled: true,
                reason: String::new(),
            },
        }
    }

    fn with_agents(chat: &mut ActiveChat) {
        chat.agents = crate::session_flow::AgentCatalog::from_agents(vec![
            agent("build", false),
            agent("plan", true),
        ]);
        chat.agents.apply_agent_to_app(&mut chat.app, "build");
    }

    fn agent(id: &str, read_only: bool) -> bcode_agent_profile::AgentInfo {
        bcode_agent_profile::AgentInfo {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            badge: None,
            accent: None,
            aliases: Vec::new(),
            is_default: !read_only,
            read_only,
        }
    }

    fn drained(chat: &mut ActiveChat) -> Vec<TuiEffect> {
        chat.pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .map(|crate::effects::ScheduledEffect { effect, .. }| effect)
            .collect()
    }

    #[test]
    fn a_prompt_answered_elsewhere_takes_its_waiting_status_with_it() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        loop_state.set_managed_generation_for_test(1);
        chat.app
            .set_pending_external_interactions_for_test(vec![interaction(
                ExternalInteractionKind::Approval,
                "req-1",
            )]);
        assert!(reconcile_interactions(&mut chat, &mut loop_state));
        assert_eq!(chat.app.status(), APPROVAL_STATUS);
        // Permission bypass (or the agent's policy) answered it: nothing waits on the user.
        chat.app
            .set_pending_external_interactions_for_test(Vec::new());
        assert!(reconcile_interactions(&mut chat, &mut loop_state));
        assert_eq!(chat.app.status(), "");
        // Other statuses are left alone.
        chat.app.set_status("Sent".into());
        let _ = reconcile_interactions(&mut chat, &mut loop_state);
        assert_eq!(chat.app.status(), "Sent");
    }

    #[test]
    fn an_answer_that_the_end_of_a_view_broke_off_goes_out_again_as_the_same_one() {
        let owner = bcode_session_models::SessionId::new();
        let view = |request_id: &str| {
            let mut chat = chat(owner);
            let mut loop_state = ChatLoopState::new_access(None, None, None, false);
            loop_state.set_managed_generation_for_test(1);
            chat.app
                .set_pending_external_interactions_for_test(vec![interaction(
                    ExternalInteractionKind::Approval,
                    request_id,
                )]);
            (chat, loop_state)
        };
        let (mut chat, mut loop_state) = view("req-1");
        let value = bcode_harness_models::HarnessResponseValue::Approval {
            approved: true,
            reason: None,
        };
        dispatch_response(&mut chat, &mut loop_state, &(1, "req-1".into()), value);
        let sent = |chat: &mut ActiveChat| {
            let effect = drained(chat).pop();
            match effect {
                Some(TuiEffect::RespondManagedInteraction {
                    request_id,
                    response_id,
                    value,
                    ..
                }) => (request_id, response_id, value),
                _ => panic!("expected a managed response"),
            }
        };
        let first = sent(&mut chat);
        let answers = loop_state.managed_interactions.take_unsettled();
        assert_eq!(answers.len(), 1);

        let (mut chat, mut loop_state) = view("req-1");
        resume_answer(&mut chat, &mut loop_state, answers[0].clone());
        assert_eq!(sent(&mut chat), first);
        assert!(!reconcile_interactions(&mut chat, &mut loop_state));
        assert!(loop_state.permission_dialog.is_none(), "it is answered");

        // Nothing waits for it any more, or the agent was started again.
        let (mut chat, mut loop_state) = view("req-2");
        resume_answer(&mut chat, &mut loop_state, answers[0].clone());
        assert!(drained(&mut chat).is_empty());
        let (mut chat, mut loop_state) = view("req-1");
        loop_state.set_managed_generation_for_test(2);
        resume_answer(&mut chat, &mut loop_state, answers[0].clone());
        assert!(drained(&mut chat).is_empty());
    }

    #[test]
    fn approval_decision_emits_one_managed_response_and_never_a_bcode_permission() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        loop_state.set_managed_generation_for_test(1);
        chat.app
            .set_pending_external_interactions_for_test(vec![interaction(
                ExternalInteractionKind::Approval,
                "req-1",
            )]);
        assert!(reconcile_interactions(&mut chat, &mut loop_state));
        let dialog = loop_state
            .permission_dialog
            .as_ref()
            .expect("managed dialog");
        assert_eq!(dialog.permission().tool_name, "Bash");
        assert!(!dialog.permission().can_remember);
        dispatch_permission_resolution(
            &mut chat,
            &mut loop_state,
            &PermissionDialogResolution {
                approved: true,
                remember: false,
                apply_to_batch: false,
                remember_option: None,
                label: "approve",
            },
        );
        let effects = drained(&mut chat);
        assert_eq!(effects.len(), 1);
        let TuiEffect::RespondManagedInteraction {
            generation,
            request_id,
            response_id,
            value,
        } = &effects[0]
        else {
            panic!("expected a managed response effect");
        };
        assert_eq!((*generation, request_id.as_str()), (1, "req-1"));
        assert_eq!(
            value,
            &bcode_harness_models::HarnessResponseValue::Approval {
                approved: true,
                reason: None,
            }
        );
        // An uncertain outcome is not retried and the same identity is reused on review.
        apply_response_result(
            &mut chat,
            &mut loop_state,
            &(1, "req-1".into()),
            response_id,
            &Err(bcode_client::ClientError::RequestTimeout {
                timeout: std::time::Duration::from_secs(1),
            }),
        );
        assert!(loop_state.permission_dialog.is_none());
        assert!(drained(&mut chat).is_empty());
        let _ = intercept_slash_outcome(
            &mut chat,
            &mut loop_state,
            SlashCommandOutcome::ReviewPermissions,
        );
        dispatch_permission_resolution(
            &mut chat,
            &mut loop_state,
            &PermissionDialogResolution {
                approved: false,
                remember: false,
                apply_to_batch: false,
                remember_option: None,
                label: "deny",
            },
        );
        let retried = drained(&mut chat);
        let TuiEffect::RespondManagedInteraction {
            response_id: reused,
            ..
        } = &retried[0]
        else {
            panic!("expected managed response");
        };
        assert_eq!(reused, response_id);
        drop(chat);
    }

    #[test]
    fn the_native_agent_hears_of_each_agent_change_once() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        chat.agents = crate::session_flow::AgentCatalog::from_agents(vec![
            agent("build", false),
            agent("plan", true),
        ]);
        chat.agents.apply_agent_to_app(&mut chat.app, "build");
        assert_eq!(
            chat.app.take_native_agent_announcement().as_deref(),
            Some("build")
        );
        assert_eq!(chat.app.take_native_agent_announcement(), None);
        chat.agents.apply_agent_to_app(&mut chat.app, "plan");
        assert_eq!(
            chat.app.take_native_agent_announcement().as_deref(),
            Some("plan")
        );
        assert_eq!(chat.app.take_native_agent_announcement(), None);
        // A message that was not delivered announces the agent again next time.
        chat.app.forget_native_agent_announcement();
        assert_eq!(
            chat.app.take_native_agent_announcement().as_deref(),
            Some("plan")
        );
        assert_eq!(chat.agents.name_of("plan"), "plan");
        drop(chat);
    }

    #[test]
    fn the_empty_composer_tells_until_when_a_usage_limit_is_waited_for() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let now = chrono::DateTime::from_timestamp_millis(1_790_000_000_000).unwrap();
        assert_eq!(chat.app.limit_wait_text(&now), None);
        let mut wait = bcode_plugin_sdk::managed_session::ManagedLimitWait {
            session_id: owner.into(),
            resets_at_ms: Some(1_790_003_600_000),
            continues_at_ms: Some(1_790_003_660_000),
            window: Some("five_hour".into()),
            gave_up: false,
            waits_for: None,
            could_use: None,
        };
        chat.app.set_limit_wait(Some(wait.clone()));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.contains("goes on by itself at 3:14 PM"), "{text}");
        // Another day is named.
        wait.continues_at_ms = Some(1_790_000_000_000 + 3 * 86_400_000);
        chat.app.set_limit_wait(Some(wait.clone()));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.contains("Sep 24, 2:13 PM"), "{text}");
        wait.continues_at_ms = None;
        chat.app.set_limit_wait(Some(wait.clone()));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.ends_with("resets at 3:13 PM"), "{text}");
        assert_eq!(chat.app.limit_continues_at_ms(), None);
        wait.waits_for = Some("Subscription".to_owned());
        chat.app.set_limit_wait(Some(wait.clone()));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.contains("waits for Subscription"), "{text}");
        wait.could_use = Some("API credit \"work\"".to_owned());
        chat.app.set_limit_wait(Some(wait.clone()));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.contains("API credit \"work\" is free"), "{text}");
        assert!(
            text.contains(&format!("--session {owner} --at-limit next")),
            "{text}"
        );
        wait.gave_up = true;
        chat.app.set_limit_wait(Some(wait));
        let text = chat.app.limit_wait_text(&now).unwrap();
        assert!(text.ends_with("write to go on"), "{text}");
        drop(chat);
    }

    #[test]
    fn a_wait_for_a_usage_limit_counts_down_until_it_is_cancelled() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        let now = std::time::Instant::now();
        let ticks = |chat: &ActiveChat| {
            (chat.app.invalidation_requests(now).iter())
                .any(|request| request.key.as_str() == "usage-limit-countdown")
        };
        chat.app
            .set_daemon_connection(crate::app::DaemonConnectionState::Connected);
        assert!(!ticks(&chat));
        let at = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap() + 90_500;
        chat.app
            .set_limit_wait(Some(bcode_plugin_sdk::managed_session::ManagedLimitWait {
                session_id: owner.into(),
                resets_at_ms: Some(at),
                continues_at_ms: Some(at),
                window: None,
                gave_up: false,
                waits_for: None,
                could_use: None,
            }));
        assert!(ticks(&chat));
        let label = crate::render::foreground_label(&chat.app);
        assert!(label.contains("goes on in 1m "), "{label}");
        assert!(label.contains("esc to cancel"), "{label}");

        crate::chat_loop::start_cancel_turn(&mut chat, &mut loop_state);
        assert!(matches!(
            drained(&mut chat)[..],
            [TuiEffect::CancelTurn { .. }]
        ));
        // The daemon ended the wait; nothing ran.
        crate::chat_loop::apply_cancel_turn_result(&mut chat, &mut loop_state, owner, Ok(false));
        assert!(!chat.app.waits_for_limit());
        assert!(!ticks(&chat));
        assert!(chat.app.status().contains("no longer"));
        assert!(
            drained(&mut chat)
                .iter()
                .any(|effect| matches!(effect, TuiEffect::LoadManagedQueue))
        );
        drop(chat);
    }

    #[test]
    fn queued_rows_follow_the_daemon_and_withdrawing_returns_text_to_edit() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let held = |id: &str, text: &str| bcode_plugin_sdk::managed_session::QueuedNativeInput {
            submission_id: id.into(),
            attempt_id: "attempt".into(),
            text: text.into(),
            queued_at_ms: 1,
        };
        // After a restart, held input reappears as queued rows; a re-queued identity keeps its row.
        apply_queue_result(
            &mut chat,
            None,
            Ok(bcode_plugin_sdk::managed_session::ManagedQueuedInput {
                queued: vec![held("first.retry", "first"), held("second", "second")],
                withdrawn: false,
            }),
        );
        let rows: Vec<_> = chat
            .app
            .pending_submissions()
            .iter()
            .map(|row| (row.id().0.clone(), row.text().to_owned()))
            .collect();
        assert_eq!(
            rows,
            [
                ("first".to_owned(), "first".to_owned()),
                ("second".to_owned(), "second".to_owned())
            ]
        );
        assert!(withdraw_newest_queued(&mut chat, true));
        assert!(matches!(
            &drained(&mut chat)[..],
            [TuiEffect::WithdrawManagedQueued { submission_id, edit: true }] if submission_id == "second"
        ));
        chat.app.replace_composer_with("draft");
        apply_queue_result(
            &mut chat,
            Some(("second".into(), true)),
            Ok(bcode_plugin_sdk::managed_session::ManagedQueuedInput {
                queued: vec![held("first.retry", "first")],
                withdrawn: true,
            }),
        );
        assert_eq!(chat.app.composer().text(), "second\n\ndraft");
        assert_eq!(chat.app.pending_submissions().len(), 1);
        // Too late: it was already being sent, so nothing returns to the composer.
        apply_queue_result(
            &mut chat,
            Some(("first.retry".into(), false)),
            Ok(bcode_plugin_sdk::managed_session::ManagedQueuedInput {
                queued: Vec::new(),
                withdrawn: false,
            }),
        );
        assert!(
            chat.app.status().contains("Already sent"),
            "{}",
            chat.app.status()
        );
        assert_eq!(chat.app.pending_submissions().len(), 0);
        drop(chat);
    }

    #[tokio::test]
    async fn a_message_sent_once_a_question_was_read_answers_it() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        loop_state.set_managed_generation_for_test(1);
        // Nothing is open: the message is ordinary input.
        assert!(!answer_open_question(&mut chat, &mut loop_state, "hello"));
        chat.app
            .set_pending_external_interactions_for_test(vec![interaction(
                ExternalInteractionKind::Question,
                "q",
            )]);
        assert!(reconcile_interactions(&mut chat, &mut loop_state));
        let id = loop_state
            .next_surface_open_request()
            .expect("queued surface")
            .interaction_id()
            .to_owned();
        let surface = |id: &str| {
            super::super::interactive_surface::InteractiveSurfaceState::from_surface_for_test(
                id,
                Box::new(UnusedSurface),
                &super::super::keymap::BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
            )
        };
        assert!(
            !answer_open_question(&mut chat, &mut loop_state, "hello"),
            "queued"
        );
        loop_state.open_interactive_surface_for_test(surface(&id));
        assert!(
            !answer_open_question(&mut chat, &mut loop_state, "hello"),
            "not read"
        );
        loop_state.install_interactive_surface_for_test(surface("another"));
        assert!(
            !answer_open_question(&mut chat, &mut loop_state, "hello"),
            "another question was read"
        );
        loop_state.interactive_surface_queue.remove(&id);
        loop_state.install_interactive_surface_for_test(surface(&id));
        assert!(!answer_open_question(&mut chat, &mut loop_state, "   "));
        assert!(answer_open_question(
            &mut chat,
            &mut loop_state,
            "what model are you?"
        ));
        assert!(loop_state.interactive_surface.is_none());
        let effects = drained(&mut chat);
        assert!(matches!(
            &effects[..],
            [TuiEffect::RespondManagedInteraction {
                value: bcode_harness_models::HarnessResponseValue::Answer { choice_id: None, text },
                ..
            }] if text == "what model are you?"
        ));
        drop(chat);
    }

    #[test]
    fn questions_open_the_question_surface_and_dismissal_sends_nothing() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        loop_state.set_managed_generation_for_test(1);
        chat.app
            .set_pending_external_interactions_for_test(vec![interaction(
                ExternalInteractionKind::Question,
                "q",
            )]);
        assert!(reconcile_interactions(&mut chat, &mut loop_state));
        let request = loop_state
            .next_surface_open_request()
            .expect("queued surface");
        assert_eq!(
            request.surface_kind_for_test(),
            managed_controls::QUESTION_INLINE_SURFACE
        );
        let id = request.interaction_id().to_owned();
        assert!(resolve_surface(
            &mut chat,
            &mut loop_state,
            &id,
            &super::super::interactive_surface::InteractiveSurfaceState::dismissed_resolution(),
        ));
        assert!(drained(&mut chat).is_empty());
        assert!(resolve_surface(
            &mut chat,
            &mut loop_state,
            &id,
            &bcode_session_models::ToolExchangeResolution::Responded {
                payload: serde_json::json!({"status":"answered","questions":[{"question_index":0,"selected":["yes"]}]}),
            },
        ));
        let effects = drained(&mut chat);
        assert!(matches!(
            &effects[..],
            [TuiEffect::RespondManagedInteraction {
                value: bcode_harness_models::HarnessResponseValue::Answer { choice_id: Some(choice), .. },
                ..
            }] if choice == "yes"
        ));
        assert!(!resolve_surface(
            &mut chat,
            &mut loop_state,
            "ordinary",
            &bcode_session_models::ToolExchangeResolution::Cancelled,
        ));
        // Interactions answered elsewhere withdraw queued presentation.
        chat.app
            .set_pending_external_interactions_for_test(Vec::new());
        let _ = reconcile_interactions(&mut chat, &mut loop_state);
        assert!(loop_state.next_surface_open_request().is_none());
        drop(chat);
    }

    #[test]
    fn managed_outcomes_route_to_native_settings_models_and_navigation() {
        let owner = bcode_session_models::SessionId::new();
        let mut chat = chat(owner);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        loop_state.set_managed_generation_for_test(7);
        assert!(
            intercept_slash_outcome(&mut chat, &mut loop_state, SlashCommandOutcome::PickModel)
                .is_none()
        );
        assert!(drained(&mut chat).is_empty());
        // The switcher opens over the managed conversation; nothing is handed off yet.
        assert!(loop_state.has_model_picker());
        assert!(loop_state.execution_picker.is_none());
        loop_state.model_switcher = None;
        // Tab stages Bcode's own agents for the next message, as in any Bcode conversation:
        // nothing is saved, configured or noted while cycling.
        with_agents(&mut chat);
        let notices = chat.app.ephemeral_notices().count();
        cycle_native_agent(&mut chat);
        assert_eq!(chat.app.current_agent_id(), "build");
        assert_eq!(chat.app.display_agent_id(), "plan");
        cycle_native_agent(&mut chat);
        assert_eq!(chat.app.display_agent_id(), "build");
        cycle_native_agent(&mut chat);
        assert_eq!(chat.app.display_agent_id(), "plan");
        assert!(drained(&mut chat).is_empty());
        assert_eq!(chat.app.ephemeral_notices().count(), notices);
        assert_eq!(chat.app.managed_settings().permission_mode, None);
        // Once a message applies it, the switch is noted once.
        chat.app.commit_submitted_agent(chat.app.displayed_agent());
        note_native_agent_switch(&mut chat, "plan");
        assert_eq!(chat.app.ephemeral_notices().count(), notices + 1);
        assert_eq!(chat.app.current_agent_id(), "plan");
        assert_eq!(chat.app.pending_agent_id(), None);

        // Native setting changes are serialized: a second waits for the first outcome.
        let setting = HarnessSessionSetting::PermissionMode {
            mode: bcode_harness_models::HarnessPermissionMode::AcceptEdits,
        };
        start_configure(&mut chat, &mut loop_state, setting.clone());
        let effects = drained(&mut chat);
        let [
            TuiEffect::ConfigureManagedSession {
                generation: 7,
                mutation_id,
                setting: sent,
            },
        ] = &effects[..]
        else {
            panic!("expected configure");
        };
        assert_eq!(sent, &setting);
        start_configure(
            &mut chat,
            &mut loop_state,
            HarnessSessionSetting::Model {
                model_id: "opus".into(),
            },
        );
        assert!(drained(&mut chat).is_empty());
        apply_configure_result(
            &mut chat,
            &mut loop_state,
            mutation_id,
            &setting,
            &Ok(HarnessServiceResponse {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: mutation_id.clone(),
                operation: bcode_harness_models::HarnessOperation::Configure,
                kind: HarnessServiceResponseKind::Acknowledged {
                    mutation_id: mutation_id.clone(),
                },
            }),
        );
        assert_eq!(
            chat.app.managed_settings().permission_mode,
            Some(bcode_harness_models::HarnessPermissionMode::AcceptEdits)
        );
        assert!(
            intercept_slash_outcome(
                &mut chat,
                &mut loop_state,
                SlashCommandOutcome::NewDraftSession
            )
            .is_none()
        );
        assert_eq!(
            chat.app.managed_exit_request(),
            Some(ManagedExitRequest::Navigate(None))
        );
        assert!(
            intercept_slash_outcome(
                &mut chat,
                &mut loop_state,
                SlashCommandOutcome::OpenAppearancePicker(
                    crate::appearance_picker::AppearanceAxis::Palette
                )
            )
            .is_some()
        );
        drop(chat);
    }
}
