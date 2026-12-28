//! The model switcher inside a conversation, drawn over the transcript.
//!
//! Opening it is instant; discovery then reports each source as it is checked. A choice that
//! only changes the model of this conversation's Bcode agent applies in place, like `/model
//! <id>`, with its reasoning effort applied once the model change lands. Another model of the
//! native tool that runs this conversation also applies in place. A choice that needs a new
//! conversation, and native tool setup, hand the terminal to the shell, which carries them out
//! and returns to the conversation.

use crate::chat_loop::ChatLoopState;
use crate::effects::TuiEffect;
use crate::execution_flow::{ExecutionPickerRequest, PendingSwitch};
use crate::model_switcher::inventory::{Access, CurrentChoice, SourceUpdate};
use crate::model_switcher::{Choice, ModelSwitcher, Notice, Outcome};
use crate::root_program::BcodeRuntimeMessage;
use crate::session_flow::ActiveChat;
use bcode_model::execution::ExecutionRoute;
use bcode_session_models::SessionId;
use bmux_tui::event::Event;

/// The open switcher and the discovery run that feeds it.
pub struct ChatModelSwitcher {
    /// Fences messages from discovery runs of a switcher that has since closed.
    pub generation: u64,
    /// Switcher state.
    pub switcher: ModelSwitcher,
    session_id: Option<SessionId>,
    revision: Option<u64>,
}

/// Background work the root runtime runs for the switcher.
#[derive(Debug)]
pub enum Work {
    /// Pin the session revision independently of catalog discovery.
    Revision(SessionId),
    /// Discover every source.
    Discover,
    /// Approve credentials, then rediscover.
    Approve(Box<bcode_provider_auth_models::external::ExternalAuthCandidate>),
    /// Persist recent and favorite choices.
    Persist(
        bcode_config::model_choices::ModelChoices,
        Option<bcode_model_catalog::inventory::InventoryCache>,
    ),
    /// Open new conversations with this model from now on, or no longer.
    Remember(Box<crate::model_switcher::inventory::Entry>),
    /// Read what is known without asking anybody, for this picker or the next one.
    Known,
    /// Advance the loading animation.
    Tick,
}

/// Results of switcher work, fenced by generation.
#[derive(Debug)]
pub enum Message {
    /// A failed read never permits a blind write.
    Revision(SessionId, Option<u64>),
    /// One source reported.
    Source(Box<SourceUpdate>),
    /// Every source has reported.
    Discovered,
    /// Approving credentials finished.
    Approved(Result<(), String>),
    /// Whether the start model was saved, or why not.
    Remembered(Notice),
    /// What is known without asking anybody.
    Known(crate::model_switcher::KnownModels),
    /// Time to redraw the loading animation.
    Tick,
}

/// Open the switcher over the conversation.
pub fn open(chat: &ActiveChat, state: &mut ChatLoopState) {
    let current = if chat.app.starting_agent().is_some() {
        // The agent did not start, so nothing is in use.
        CurrentChoice::default()
    } else if let Some((instance_id, plugin_id)) = chat.app.managed_instance() {
        CurrentChoice {
            route: Some(ExecutionRoute::ManagedHarness {
                instance_id: instance_id.to_owned(),
                plugin_id: plugin_id.to_owned(),
            }),
            model_id: chat.app.managed_model_id().map(ToOwned::to_owned),
            account_reference: None,
        }
    } else {
        CurrentChoice {
            route: chat
                .app
                .managed_execution_session()
                .is_none()
                .then(|| chat.app.selected_provider_plugin_id())
                .flatten()
                .map(|provider| ExecutionRoute::ModelProvider {
                    provider_plugin_id: provider.to_owned(),
                }),
            model_id: chat.app.selected_model_id().map(ToOwned::to_owned),
            account_reference: chat.app.selected_account_reference().map(ToOwned::to_owned),
        }
    };
    let choices =
        bcode_config::model_choices::load_from(&bcode_config::model_choices::default_path())
            .unwrap_or_default();
    let keymap = crate::keymap::BmuxKeyMap::from_registry(chat.app.shared_effective_keymap());
    let mut switcher = ModelSwitcher::new(current, choices, keymap);
    switcher.set_in_conversation(chat.attached_session_id().is_some());
    // Read when the conversation opened, and again now for the next time: discovery reads the
    // newest lists itself. Only a picker opened before the first reading ended has to wait for it.
    state.model_switcher_work.push(Work::Known);
    let known = state.known_models.clone();
    let seeded = known.is_some();
    if let Some(known) = known {
        switcher.seed(&known);
    }
    switcher.set_current_effort(chat.app.reasoning_effort().map(ToOwned::to_owned));
    state.model_switcher_generation = state.model_switcher_generation.wrapping_add(1);
    let session_id = chat.attached_session_id();
    if let Some(id) = session_id
        && chat.app.managed_execution_session().is_none()
    {
        state.model_switcher_work.push(Work::Revision(id));
    }
    state.model_switcher = Some(ChatModelSwitcher {
        session_id,
        revision: None,
        generation: state.model_switcher_generation,
        switcher,
    });
    if seeded {
        state.model_switcher_work.push(Work::Discover);
        state.model_switcher_work.push(Work::Tick);
    }
}

/// Route terminal input to the open switcher.
pub fn event(chat: &mut ActiveChat, state: &mut ChatLoopState, event: &Event) {
    let theme = crate::model_switcher::SwitcherTheme::from_presented(&chat.app.presented_theme());
    let Some(open) = state.model_switcher.as_mut() else {
        return;
    };
    let outcome = match event {
        Event::Key(stroke) => open.switcher.key(*stroke),
        Event::Paste(text) => open.switcher.paste(text),
        Event::Mouse(_) => open.switcher.mouse(event, &theme),
        Event::Resize(_) | Event::Focus(_) | Event::Tick | Event::User(_) => Outcome::Ignored,
    };
    act(chat, state, outcome);
}

fn act(chat: &mut ActiveChat, state: &mut ChatLoopState, outcome: Outcome) {
    match outcome {
        Outcome::Ignored | Outcome::Redraw => {}
        Outcome::Close => state.model_switcher = None,
        Outcome::SaveChoices(choices) => {
            state.model_switcher_work.push(Work::Persist(choices, None));
        }
        Outcome::Connect(candidate) => {
            if let Some(open) = state.model_switcher.as_mut() {
                open.switcher.notify(Notice {
                    text: format!("Connecting {}…", candidate.application),
                    error: false,
                });
            }
            state.model_switcher_work.push(Work::Approve(candidate));
        }
        Outcome::Setup => hand_off(chat, state, PendingSwitch::Setup),
        Outcome::Remember(entry) => state.model_switcher_work.push(Work::Remember(entry)),
        Outcome::Choose(choice) => choose(chat, state, choice),
    }
}

fn choose(chat: &mut ActiveChat, state: &mut ChatLoopState, choice: Box<Choice>) {
    let model = &choice.entry.model;
    let in_place = chat.app.managed_execution_session().is_none();
    let same_native = matches!(&model.route, ExecutionRoute::ManagedHarness { instance_id, .. }
        if !in_place && chat.attached_session_id().is_some()
            && !matches!(choice.entry.access, Access::Setup { .. })
            && state.managed_generation().is_some()
            && chat.app.managed_instance().is_some_and(|(current, _)| current == instance_id));
    let same_agent = in_place && matches!(&model.route, ExecutionRoute::ModelProvider { .. });
    let Some(open) = state.model_switcher.as_mut() else {
        return;
    };
    if open.session_id != chat.attached_session_id() {
        state.model_switcher = None;
        return;
    }
    let (account_reference, external_auth_binding) = match &choice.entry.access {
        Access::Account { account_reference } => (Some(account_reference.clone()), None),
        Access::Connection { binding_id, .. } => (None, Some(binding_id.clone())),
        Access::Connect(_) | Access::Setup { .. } if same_agent => return,
        Access::Direct | Access::Connect(_) | Access::Setup { .. } => (None, None),
    };
    if same_agent && open.session_id.is_none() && external_auth_binding.is_some() {
        open.switcher.notify(Notice {
            text: "Start a conversation before selecting a credential connection.".into(),
            error: true,
        });
        return;
    }
    if same_agent && open.session_id.is_some() && open.revision.is_none() {
        open.switcher.notify(Notice {
            text: "Session revision unavailable. Wait or reopen /model.".into(),
            error: true,
        });
        return;
    }
    let choices = open.switcher.record_choice(&choice.entry.key);
    let listing = open.switcher.inventory().chosen_listing(&choice.entry.key);
    state
        .model_switcher_work
        .push(Work::Persist(choices, listing));
    match (&model.route, in_place, chat.attached_session_id()) {
        (ExecutionRoute::ManagedHarness { .. }, false, Some(_)) if same_native => {
            crate::managed_flow::start_configure(
                chat,
                state,
                bcode_harness_models::HarnessSessionSetting::Model {
                    model_id: model.model.model_id.clone(),
                },
            );
            state.model_switcher = None;
        }
        (ExecutionRoute::ModelProvider { provider_plugin_id }, true, Some(session_id)) => {
            let Some(expected_revision) = open.revision else {
                return;
            };
            chat.start_effect(TuiEffect::SetSessionModel {
                expected_revision,
                effort: choice
                    .effort
                    .clone()
                    .filter(|effort| Some(effort.as_str()) != chat.app.reasoning_effort()),
                session_id,
                provider_plugin_id: Some(provider_plugin_id.clone()),
                model_id: model.model.model_id.clone(),
                external_auth_binding,
                account_reference,
            });
            chat.app
                .set_status(format!("Switching to {}…", choice.entry.title()));
            state.model_switcher = None;
        }
        (ExecutionRoute::ModelProvider { provider_plugin_id }, true, None) => {
            chat.app.apply_local_model_selection(
                Some(provider_plugin_id.clone()),
                &model.model.model_id,
                account_reference,
            );
            // Chosen instead of an agent that did not start.
            chat.app.clear_agent_start();
            state.model_switcher = None;
        }
        _ => hand_off(chat, state, PendingSwitch::Apply(choice)),
    }
}

/// Apply the effort chosen with a model once that model change has landed.
pub fn model_set(chat: &mut ActiveChat, session_id: SessionId, effort: Option<String>) {
    let Some(effort) = effort else { return };
    if chat.attached_session_id() != Some(session_id) {
        return;
    }
    chat.start_effect(TuiEffect::SetSessionReasoning {
        session_id,
        effort: Some(effort.clone()),
        summary: None,
        effort_generation: None,
        status: format!("Reasoning effort set to {effort}"),
    });
}

/// Give the terminal to the shell to carry out `pending`, then return to this conversation.
pub fn hand_off(chat: &ActiveChat, state: &mut ChatLoopState, pending: PendingSwitch) {
    let Ok(working_directory) = chat
        .app
        .working_directory()
        .map(std::path::Path::to_path_buf)
        .map_or_else(std::env::current_dir, Ok)
    else {
        if let Some(open) = state.model_switcher.as_mut() {
            open.switcher.notify(Notice {
                text: "The workspace is unavailable, so a new conversation cannot start here."
                    .into(),
                error: true,
            });
        }
        return;
    };
    let (current, current_effort) = state.model_switcher.take().map_or_else(
        || (CurrentChoice::default(), None),
        |open| {
            (
                open.switcher.current().clone(),
                chat.app.reasoning_effort().map(ToOwned::to_owned),
            )
        },
    );
    state.execution_picker = Some(ExecutionPickerRequest {
        session_id: chat.attached_session_id(),
        unstarted: chat
            .app
            .starting_agent()
            .map(|agent| Box::new(agent.chosen.clone())),
        draft: chat.app.unsent_text().into_owned(),
        working_directory,
        current,
        current_effort,
        pending: Some(pending),
    });
}

/// Apply a message from switcher work.
pub fn message(state: &mut ChatLoopState, generation: u64, message: Message) {
    let message = match message {
        Message::Known(known) => {
            let known = std::sync::Arc::new(known);
            let first = state
                .known_models
                .replace(std::sync::Arc::clone(&known))
                .is_none();
            if let Some(open) = state.model_switcher.as_mut().filter(|_| first) {
                open.switcher.seed(&known);
                state.model_switcher_work.push(Work::Discover);
                state.model_switcher_work.push(Work::Tick);
            }
            return;
        }
        message => message,
    };
    let Some(open) = state
        .model_switcher
        .as_mut()
        .filter(|open| open.generation == generation)
    else {
        return;
    };
    match message {
        Message::Revision(id, revision) => {
            if open.session_id == Some(id) {
                open.revision = revision;
                if revision.is_none() {
                    open.switcher.notify(Notice {
                        text: "Could not read the session revision. Reopen /model to retry.".into(),
                        error: true,
                    });
                }
            }
        }
        Message::Source(update) => open.switcher.apply(*update),
        Message::Discovered => {
            open.switcher.discovered();
            // The agents' answers are what the next picker begins with.
            state.model_switcher_work.push(Work::Known);
        }
        Message::Known(_) => {}
        Message::Approved(result) => {
            open.switcher.notify(match result {
                Ok(()) => Notice {
                    text: "Connected. Its models are listed below.".into(),
                    error: false,
                },
                Err(_) => Notice {
                    text: "Could not connect those credentials. Nothing was changed.".into(),
                    error: true,
                },
            });
            state.model_switcher_work.push(Work::Discover);
            state.model_switcher_work.push(Work::Tick);
        }
        Message::Remembered(notice) => open.switcher.notify(notice),
        Message::Tick => {
            if open.switcher.loading() {
                state.model_switcher_work.push(Work::Tick);
            }
        }
    }
}

/// Runtime commands for pending switcher work.
pub fn commands(
    state: &mut ChatLoopState,
    handle: &bmux_tui_runtime::RuntimeHandle<BcodeRuntimeMessage>,
) -> Vec<bmux_tui_runtime::Command<BcodeRuntimeMessage>> {
    let generation = state.model_switcher_generation;
    let wrap = move |message| {
        Some(BcodeRuntimeMessage::ModelSwitcher {
            generation,
            message,
        })
    };
    std::mem::take(&mut state.model_switcher_work)
        .into_iter()
        .map(|work| match work {
            Work::Revision(id) => {
                let client = state.foreground_client();
                bmux_tui_runtime::Command::replace(
                    bmux_tui_runtime::CommandKey::new("bcode.model_switcher.revision"),
                    async move {
                        let revision = match client {
                            Some(client) => client.session_model_revision(id).await.ok(),
                            None => None,
                        };
                        wrap(Message::Revision(id, revision))
                    },
                )
            }
            Work::Discover => {
                let handle = handle.clone();
                bmux_tui_runtime::Command::replace(
                    bmux_tui_runtime::CommandKey::new("bcode.model_switcher.discovery"),
                    async move {
                        let (updates, mut received) = tokio::sync::mpsc::channel(16);
                        let discover =
                            tokio::spawn(crate::model_switcher::discovery::discover(updates));
                        while let Some(update) = received.recv().await {
                            let message = BcodeRuntimeMessage::ModelSwitcher {
                                generation,
                                message: Message::Source(Box::new(update)),
                            };
                            if handle.send(message).await.is_err() {
                                discover.abort();
                                return None;
                            }
                        }
                        wrap(Message::Discovered)
                    },
                )
            }
            Work::Approve(candidate) => bmux_tui_runtime::Command::replace(
                bmux_tui_runtime::CommandKey::new("bcode.model_switcher.approve"),
                async move {
                    use bcode_provider_auth_models::external::ExternalAuthApplication as _;
                    let result = bcode_client::BcodeClient::default_endpoint()
                        .approve_external_auth(*candidate)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    wrap(Message::Approved(result))
                },
            ),
            Work::Persist(choices, listing) => bmux_tui_runtime::Command::queue_latest(
                bmux_tui_runtime::CommandKey::new("bcode.model_switcher.persist"),
                async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Some(listing) = listing {
                            let _ = listing.save_merged(&bcode_config::default_state_dir());
                        }
                        bcode_config::model_choices::update_at(
                            &bcode_config::model_choices::default_path(),
                            |stored| *stored = choices,
                        )
                    })
                    .await;
                    None
                },
            ),
            Work::Remember(entry) => bmux_tui_runtime::Command::queue_latest(
                bmux_tui_runtime::CommandKey::new("bcode.model_switcher.remember"),
                async move {
                    wrap(Message::Remembered(
                        crate::model_switcher::remember::toggle(*entry).await,
                    ))
                },
            ),
            Work::Known => bmux_tui_runtime::Command::replace(
                bmux_tui_runtime::CommandKey::new("bcode.model_switcher.known"),
                async move {
                    wrap(Message::Known(
                        crate::model_switcher::KnownModels::read().await,
                    ))
                },
            ),
            Work::Tick => bmux_tui_runtime::Command::replace(
                bmux_tui_runtime::CommandKey::new("bcode.model_switcher.tick"),
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    wrap(Message::Tick)
                },
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_switcher::inventory::{Entry, Readiness, Source, SourceKey, SourceState};
    use bcode_model::execution::{
        ExecutionBillingRoute, ExecutionModel, ExecutionModelProvenance, ExecutionModelReadiness,
    };

    fn chat(session_id: SessionId) -> ActiveChat {
        let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
        let mut app = crate::app::BmuxApp::new_with_history(Some(session_id), &[], &[]);
        let keymap =
            crate::keymap::BmuxKeyMap::from_config(&bcode_config::BcodeConfig::default().tui);
        app.set_effective_keymap(std::sync::Arc::new(keymap.registry().clone()));
        ActiveChat {
            app,
            agents: crate::session_flow::AgentCatalog::default(),
            attachment: crate::session_flow::ChatSessionAttachment::Attached { session_id },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: crate::effects::TuiEffectQueue::default(),
        }
    }

    fn model(route: ExecutionRoute) -> ExecutionModel {
        ExecutionModel {
            model: bcode_model::ModelInfo {
                model_id: "model".into(),
                display_name: "Model".into(),
                is_default: false,
                context_window: None,
                max_output_tokens: None,
                max_image_input_base64_bytes: None,
                capabilities: Vec::new(),
                feature_support: bcode_model::ModelFeatureSupport::default(),
                reasoning: Some(bcode_model::ModelReasoningInfo {
                    effort_values: vec!["low".into(), "high".into()],
                    default_effort: Some("low".into()),
                    ..bcode_model::ModelReasoningInfo::default()
                }),
                cache: bcode_model::ModelCacheInfo::default(),
                metadata_source: None,
                pricing: None,
                api_surface: None,
                visibility: bcode_model::ModelVisibility::Visible,
            },
            native_model_id: "model".into(),
            route,
            account_reference: None,
            billing_route: ExecutionBillingRoute::ProviderApi,
            confirmed_model_id: None,
            provenance: ExecutionModelProvenance::ProviderCatalog,
            readiness: ExecutionModelReadiness::Ready,
        }
    }

    fn open_with(
        chat: &mut ActiveChat,
        key: SourceKey,
        model: ExecutionModel,
        access: Access,
    ) -> ChatLoopState {
        let mut state = ChatLoopState::new_access(None, None, None, false);
        state.known_models = Some(std::sync::Arc::default());
        crate::chat_loop::request_execution_picker(chat, &mut state);
        assert!(state.has_model_picker());
        assert!(matches!(
            state.model_switcher_work.as_slice(),
            [Work::Known, Work::Revision(_), Work::Discover, Work::Tick]
                | [Work::Known, Work::Discover, Work::Tick]
        ));
        state.model_switcher_work.clear();
        let generation = state.model_switcher_generation;
        if let Some(id) = chat.attached_session_id() {
            message(&mut state, generation, Message::Revision(id, Some(17)));
        }
        message(
            &mut state,
            generation,
            Message::Source(Box::new(SourceUpdate {
                source: Source {
                    key: key.clone(),
                    title: "Source".into(),
                    detail: String::new(),
                    state: SourceState::Ready,
                },
                entries: vec![Entry::new(key, model, access, Readiness::Confirmed)],
            })),
        );
        // The user looks for that row: a conversation selects none but its own model.
        event(chat, &mut state, &Event::Paste("Source".into()));
        state
    }

    #[test]
    fn a_picker_that_opens_before_the_files_were_read_waits_for_them_and_not_for_an_agent() {
        let mut chat = chat(SessionId::new());
        let mut state = ChatLoopState::new_access(None, None, None, false);
        crate::chat_loop::request_execution_picker(&mut chat, &mut state);
        // The first frame is there; no file was read for it and no agent asked.
        assert!(state.has_model_picker());
        let asks = |state: &ChatLoopState| {
            state
                .model_switcher_work
                .iter()
                .any(|work| matches!(work, Work::Discover))
        };
        assert!(!asks(&state));
        let generation = state.model_switcher_generation;
        message(
            &mut state,
            generation,
            Message::Known(crate::model_switcher::KnownModels::default()),
        );
        assert!(asks(&state));
        // A later reading is for the next picker and replaces nothing that is shown.
        state.model_switcher_work.clear();
        message(
            &mut state,
            generation,
            Message::Known(crate::model_switcher::KnownModels::default()),
        );
        assert!(!asks(&state));
        drop(chat);
    }

    fn press(chat: &mut ActiveChat, state: &mut ChatLoopState, code: bmux_keyboard::KeyCode) {
        event(
            chat,
            state,
            &Event::Key(bmux_keyboard::KeyStroke::simple(code)),
        );
    }

    #[test]
    fn stale_or_missing_revision_never_authorizes_a_switch() {
        let id = SessionId::new();
        let mut chat = chat(id);
        let mut state = open_with(
            &mut chat,
            SourceKey::Account {
                plugin_id: "bcode.openai-compatible".into(),
                account_reference: "go".into(),
            },
            model(ExecutionRoute::ModelProvider {
                provider_plugin_id: "bcode.openai-compatible".into(),
            }),
            Access::Account {
                account_reference: "go".into(),
            },
        );
        let generation = state.model_switcher_generation;
        message(&mut state, generation, Message::Revision(id, None));
        message(
            &mut state,
            generation.wrapping_sub(1),
            Message::Revision(id, Some(23)),
        );
        message(
            &mut state,
            generation,
            Message::Revision(SessionId::new(), Some(42)),
        );
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        assert!(chat.pending_effects.drain_runtime().0.is_empty());
        drop(chat);
        assert!(state.has_model_picker());
        assert!(state.model_switcher_work.is_empty());
    }

    #[test]
    fn enrolled_account_choice_applies_in_place_without_external_binding() {
        let session_id = SessionId::new();
        let mut chat = chat(session_id);
        let mut state = open_with(
            &mut chat,
            SourceKey::Account {
                plugin_id: "bcode.openai-compatible".into(),
                account_reference: "go".into(),
            },
            model(ExecutionRoute::ModelProvider {
                provider_plugin_id: "bcode.openai-compatible".into(),
            }),
            Access::Account {
                account_reference: "go".into(),
            },
        );
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        let effects: Vec<_> = chat
            .pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .map(|crate::effects::ScheduledEffect { effect, .. }| effect)
            .collect();
        drop(chat);
        assert!(state.execution_picker.is_none());
        drop(state);
        assert!(matches!(effects.as_slice(), [TuiEffect::SetSessionModel {
            expected_revision: 17, account_reference: Some(account), external_auth_binding: None, ..
        }] if account == "go"));
    }

    #[test]
    fn provider_choices_apply_in_place_with_their_connection_then_effort() {
        let session_id = SessionId::new();
        let mut chat = chat(session_id);
        let route = ExecutionRoute::ModelProvider {
            provider_plugin_id: "openai".into(),
        };
        let mut state = open_with(
            &mut chat,
            SourceKey::Connection {
                binding_id: "binding".into(),
            },
            model(route),
            Access::Connection {
                binding_id: "binding".into(),
                application: "Codex".into(),
                target: bcode_provider_auth_models::external::ExternalAuthTarget {
                    plugin_id: "openai".into(),
                    provider_id: "openai".into(),
                    method_id: "chatgpt".into(),
                    source_id: "codex".into(),
                },
            },
        );
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Right);
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        assert!(!state.has_model_picker());
        assert!(state.execution_picker.is_none());
        let effects: Vec<_> = chat
            .pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .map(|crate::effects::ScheduledEffect { effect, .. }| effect)
            .collect();
        assert!(matches!(
            effects.as_slice(),
            [TuiEffect::SetSessionModel { expected_revision: 17, account_reference: None, external_auth_binding: Some(binding), .. }]
                if binding == "binding"
        ));
        assert!(matches!(
            state.model_switcher_work.as_slice(),
            [Work::Persist(_, None)]
        ));

        // The effort follows once the model change lands, and only then.
        let [TuiEffect::SetSessionModel { effort, .. }] = effects.as_slice() else {
            unreachable!()
        };
        model_set(&mut chat, session_id, effort.clone());
        let effects: Vec<_> = chat
            .pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .map(|crate::effects::ScheduledEffect { effect, .. }| effect)
            .collect();
        assert!(matches!(
            effects.as_slice(),
            [TuiEffect::SetSessionReasoning { effort: Some(effort), .. }] if effort == "high"
        ));
        drop(chat);
    }

    #[test]
    fn native_choices_and_setup_hand_off_to_the_shell() {
        let session_id = SessionId::new();
        let mut chat = chat(session_id);
        let mut state = open_with(
            &mut chat,
            SourceKey::Native {
                instance_id: "claude".into(),
            },
            model(ExecutionRoute::ManagedHarness {
                instance_id: "claude".into(),
                plugin_id: "bcode.claude-code".into(),
            }),
            Access::Direct,
        );
        // One Enter is the whole decision; the conversation that is left stays as it is.
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        assert!(!state.has_model_picker());
        let request = state.execution_picker.take().expect("handed off");
        assert_eq!(request.session_id, Some(session_id));
        assert!(matches!(
            request.pending,
            Some(PendingSwitch::Apply(choice)) if choice.entry.model.model.model_id == "model"
        ));
        drop(state);

        let mut state = open_with(
            &mut chat,
            SourceKey::Native {
                instance_id: "claude".into(),
            },
            model(ExecutionRoute::ManagedHarness {
                instance_id: "claude".into(),
                plugin_id: "bcode.claude-code".into(),
            }),
            Access::Direct,
        );
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::F(2));
        assert!(matches!(
            state
                .execution_picker
                .take()
                .and_then(|request| request.pending),
            Some(PendingSwitch::Setup)
        ));
        drop(chat);
    }

    #[test]
    fn stale_discovery_reports_are_ignored() {
        let mut chat = chat(SessionId::new());
        let mut state = open_with(
            &mut chat,
            SourceKey::Provider {
                plugin_id: "openai".into(),
            },
            model(ExecutionRoute::ModelProvider {
                provider_plugin_id: "openai".into(),
            }),
            Access::Direct,
        );
        let previous_generation = state.model_switcher_generation.wrapping_sub(1);
        message(&mut state, previous_generation, Message::Approved(Ok(())));
        assert!(state.model_switcher_work.is_empty());
        drop(chat);
    }

    #[test]
    fn same_instance_managed_model_switch_applies_in_place_without_handoff() {
        let session_id = SessionId::new();
        let mut chat = chat(session_id);
        chat.app.set_managed_execution(session_id);
        chat.app
            .set_managed_instance("antigravity".into(), "bcode.antigravity-harness".into());
        // Attaching the session replaces the app; the agent stays the same.
        chat.app = {
            let mut attached = crate::app::BmuxApp::new_with_history(Some(session_id), &[], &[]);
            attached.take_cross_session_state_from(&chat.app);
            attached
        };
        let mut state = open_with(
            &mut chat,
            SourceKey::Native {
                instance_id: "antigravity".into(),
            },
            model(ExecutionRoute::ManagedHarness {
                instance_id: "antigravity".into(),
                plugin_id: "bcode.antigravity-harness".into(),
            }),
            Access::Direct,
        );
        state.set_managed_generation_for_test(3);
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        assert!(!state.has_model_picker());
        assert!(
            state.execution_picker.is_none(),
            "same-instance switch must not tear down the managed conversation"
        );
        let effects: Vec<_> = chat
            .pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .map(|crate::effects::ScheduledEffect { effect, .. }| effect)
            .collect();
        assert!(matches!(
            effects.as_slice(),
            [TuiEffect::ConfigureManagedSession {
                generation: 3,
                setting: bcode_harness_models::HarnessSessionSetting::Model { model_id },
                ..
            }] if model_id == "model"
        ));

        // Choosing a different native instance still hands off to the shell.
        let mut state = open_with(
            &mut chat,
            SourceKey::Native {
                instance_id: "claude".into(),
            },
            model(ExecutionRoute::ManagedHarness {
                instance_id: "claude".into(),
                plugin_id: "bcode.claude-code".into(),
            }),
            Access::Direct,
        );
        state.set_managed_generation_for_test(3);
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        assert!(state.execution_picker.is_some());
        drop(chat);
    }

    #[test]
    fn a_choice_after_a_failed_start_takes_the_text_along() {
        let mut chat = chat(SessionId::new());
        let keymap = chat.app.shared_effective_keymap();
        chat.app = crate::app::BmuxApp::new_with_history(None, &[], &[]);
        chat.app.set_effective_keymap(keymap);
        chat.attachment = crate::session_flow::ChatSessionAttachment::Draft;
        chat.app.begin_agent_start(crate::agent_start::ChosenAgent {
            label: "Example".into(),
            model: "Model".into(),
        });
        chat.app.hold_message("first".into());
        chat.app.replace_composer_with("second");
        let mut state = ChatLoopState::new_access(None, None, None, false);
        crate::chat_loop::request_execution_picker(&mut chat, &mut state);
        assert!(!state.has_model_picker(), "one start at a time");

        chat.app.fail_agent_start("no such program");
        let native = || ExecutionRoute::ManagedHarness {
            instance_id: "claude".into(),
            plugin_id: "bcode.claude-code".into(),
        };
        let key = SourceKey::Native {
            instance_id: "claude".into(),
        };
        let mut state = open_with(&mut chat, key, model(native()), Access::Direct);
        press(&mut chat, &mut state, bmux_keyboard::KeyCode::Enter);
        let request = state.execution_picker.take().expect("handed off");
        assert_eq!(request.session_id, None);
        assert_eq!(request.draft, "first\n\nsecond");
        // Going back without a choice still asks for one.
        assert!(matches!(
            request.origin(),
            crate::terminal_shell::Opening::Unstarted(chosen) if chosen.label == "Example"
        ));
        drop(chat);
    }
}
