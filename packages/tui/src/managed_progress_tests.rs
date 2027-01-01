//! A managed native turn as the attached TUI shows it: the composer's pending row and the
//! foreground activity indicator.

use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessActivity, HarnessAttention, HarnessAuthBinding,
    HarnessAuthCustody, HarnessCapabilities, HarnessCapability, HarnessCompleteness,
    HarnessConnectivity, HarnessContinuation, HarnessExecutionStatus, HarnessInstance,
    HarnessObservation, HarnessObservationKind, HarnessObservationPage, HarnessPlacement,
    HarnessSessionBinding, HarnessSessionTarget, HarnessSubmission, HarnessSupportLevel,
};
use bcode_session_models::external_harness::{
    ExternalHarnessOperation, ExternalHarnessOperationRecord, ExternalHarnessOwner,
    ExternalHarnessRequest, ExternalHarnessRequestKind,
};
use bcode_session_models::{
    CURRENT_SESSION_EVENT_SCHEMA_VERSION, SessionEvent, SessionEventKind, SessionId,
};
use bcode_session_view_models::TranscriptViewItemKind;

use crate::activity::ActivityState;
use crate::app::BmuxApp;

pub const GENERATION: u64 = 3;

fn instance() -> HarnessInstance {
    HarnessInstance {
        instance_id: "work".into(),
        plugin_id: "bcode.claude-code".into(),
        executable: "/native/agent".into(),
        config_namespace: "/config/isolated".into(),
        auth: HarnessAuthBinding {
            provider_id: "native-auth".into(),
            profile: "work".into(),
            credential_namespace: "isolated".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn capabilities() -> HarnessCapabilities {
    let supported = HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: vec![],
    };
    HarnessCapabilities {
        resume: supported.clone(),
        steering: supported.clone(),
        approval: supported.clone(),
        questions: supported.clone(),
        assistance: supported.clone(),
        interrupt: supported.clone(),
        authoritative_settlement: supported.clone(),
        background_continuation: supported.clone(),
        authentication: supported,
        model_switch: HarnessCapability::unsupported(),
        permission_mode: HarnessCapability::unsupported(),
    }
}

struct Session {
    id: SessionId,
    sequence: u64,
}

impl Session {
    fn event(&mut self, record: ExternalHarnessOperationRecord) -> SessionEvent {
        self.sequence += 1;
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id: self.id,
            sequence: self.sequence,
            timestamp_ms: 1_000 * self.sequence,
            provenance: None,
            kind: SessionEventKind::ExternalHarnessOperation {
                operation: Box::new(ExternalHarnessOperation {
                    inventory_commitments: Vec::new(),
                    version: 1,
                    owner: ExternalHarnessOwner {
                        session_id: self.id,
                        generation: GENERATION,
                        artifact_id: "artifact".into(),
                        daemon_id: "daemon".into(),
                    },
                    record,
                }),
            },
        }
    }

    fn claimed(&mut self, submission_id: &str, text: &str) -> SessionEvent {
        let binding = HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: self.id.to_string(),
            instance_id: "work".into(),
            native_session_id: "native".into(),
            native_version: "1.0".into(),
            generation: GENERATION,
        };
        let submission = HarnessSubmission {
            submission_id: submission_id.into(),
            attempt_id: "attempt-1".into(),
            session_id: self.id.to_string(),
            generation: GENERATION,
            text: text.into(),
            placement: HarnessPlacement::NextTurn,
        };
        self.event(ExternalHarnessOperationRecord::DeliveryClaimed {
            request: ExternalHarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: submission_id.into(),
                instance: instance(),
                kind: ExternalHarnessRequestKind::Submit {
                    target: HarnessSessionTarget::Confirmed { session: binding },
                    submission,
                },
            },
        })
    }

    fn page(&mut self, kinds: Vec<HarnessObservationKind>) -> SessionEvent {
        let observations = kinds
            .into_iter()
            .map(|kind| {
                self.sequence += 1;
                HarnessObservation {
                    observation_id: format!("observation-{}", self.sequence),
                    session_id: self.id.to_string(),
                    generation: GENERATION,
                    native_correlations: vec![],
                    completeness: HarnessCompleteness::Complete,
                    kind,
                }
            })
            .collect();
        self.event(ExternalHarnessOperationRecord::ObservationPage {
            instance: instance(),
            after: None,
            page: HarnessObservationPage {
                retention: None,
                hydration_requests: Vec::new(),
                inventory_page: None,
                observations,
                next_after: None,
                completeness: HarnessCompleteness::Complete,
                status: HarnessExecutionStatus {
                    connectivity: HarnessConnectivity::Connected,
                    activity: HarnessActivity::Running,
                    attention: HarnessAttention::None,
                    continuation: HarnessContinuation::Available,
                    completeness: HarnessCompleteness::Complete,
                },
                live: Vec::new(),
                approval_inputs: Vec::new(),
                native_calls: Vec::new(),
            },
            host_decisions: Vec::new(),
        })
    }
}

/// The record that the daemon claimed a submission for its agent, ahead of the agent's answer.
pub fn delivery_claimed(session_id: SessionId, submission_id: &str, text: &str) -> SessionEvent {
    Session {
        id: session_id,
        sequence: 0,
    }
    .claimed(submission_id, text)
}

/// A conversation in which the agent asks something that nobody answered yet.
pub fn asked(
    session_id: SessionId,
    kind: bcode_harness_models::HarnessInteractionKind,
) -> Vec<SessionEvent> {
    let mut session = Session {
        id: session_id,
        sequence: 0,
    };
    let configured = session.event(ExternalHarnessOperationRecord::Configured {
        instance: instance(),
        capabilities: Box::new(capabilities()),
        open_request: None,
    });
    let asks = session.page(vec![HarnessObservationKind::Interaction {
        interaction: bcode_harness_models::HarnessInteraction {
            request_id: "asked".into(),
            session_id: session_id.to_string(),
            generation: GENERATION,
            kind,
            prompt: "Which one?".into(),
            scope: String::new(),
            choices: vec![bcode_harness_models::HarnessChoice {
                choice_id: "a".into(),
                label: "A".into(),
                description: None,
            }],
            tool_name: None,
            input_preview: None,
        },
    }]);
    vec![configured, asks]
}

#[test]
fn a_managed_turn_replaces_its_sending_row_and_shows_native_progress() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut app = BmuxApp::new_with_history(Some(session.id), &[], &[]);
    app.set_managed_execution(session.id);
    app.set_managed_label("Claude Code".into());
    let configured = session.event(ExternalHarnessOperationRecord::Configured {
        instance: instance(),
        capabilities: Box::new(capabilities()),
        open_request: None,
    });
    app.absorb_session_event(&configured);
    assert_eq!(app.activity(), &ActivityState::Idle);

    app.replace_composer_with("run the tests");
    app.stage_submission();
    let staged = app.pending_submissions()[0].id().0.clone();

    // The canonical user message arrives before the submit call returns its receipt: the
    // pending row leaves in the same update, so the two are never shown together.
    let claimed = session.claimed(&staged, "run the tests");
    app.absorb_session_event(&claimed);
    assert_eq!(
        app.pending_submissions().len(),
        0,
        "the pending row left with the canonical message"
    );
    let users = app
        .session_view_snapshot()
        .transcript
        .items
        .iter()
        .filter(|item| matches!(item.kind, TranscriptViewItemKind::UserMessage { .. }))
        .count();
    assert_eq!(users, 1);
    assert_eq!(
        app.activity(),
        &ActivityState::WaitingForProvider {
            provider: "Claude Code".into(),
            round: None,
        }
    );

    let tool = session.page(vec![HarnessObservationKind::Tool {
        native_tool_id: "tool-1".into(),
        name: "Bash".into(),
        status: "observed".into(),
        input_json: None,
    }]);
    app.absorb_session_event(&tool);
    assert_eq!(
        app.activity(),
        &ActivityState::RunningTool {
            name: "Bash".into()
        }
    );

    let reply = session.page(vec![HarnessObservationKind::Text {
        text: "All green.".into(),
        segment_id: None,
    }]);
    app.absorb_session_event(&reply);
    assert!(matches!(
        app.activity(),
        ActivityState::ProviderStream { .. }
    ));

    let result = session.page(vec![HarnessObservationKind::Result {
        text: "All green.".into(),
    }]);
    app.absorb_session_event(&result);
    assert_eq!(app.activity(), &ActivityState::Idle);
}

#[test]
fn native_worker_name_survives_polls_but_not_foreground_completion() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut app = BmuxApp::new_with_history(Some(session.id), &[], &[]);
    app.set_managed_execution(session.id);
    app.absorb_session_event(&session.event(ExternalHarnessOperationRecord::Configured {
        instance: instance(),
        capabilities: Box::new(capabilities()),
        open_request: None,
    }));
    app.absorb_session_event(&session.page(vec![HarnessObservationKind::Subagent {
        native_agent_id: "worker-1".into(),
        status: "Phase 1 界 👩‍💻 e\u{301} · launching".into(),
    }]));
    app.absorb_session_event(&session.page(vec![]));
    for width in [120, 1, 0, 120] {
        let mut buffer =
            bmux_tui::buffer::Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, width, 30));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        crate::render::render(&mut app, &mut bmux_tui::paint::PaintCx::new(&mut frame));
        if width == 120 {
            assert!(
                (0..30)
                    .filter_map(|row| buffer.row_symbols(row))
                    .any(|row| row.contains("Phase 1") && row.contains("updated"))
            );
        }
    }
    app.absorb_session_event(&session.page(vec![HarnessObservationKind::Result {
        text: "Done".into(),
    }]));
    assert_eq!(app.activity(), &ActivityState::Idle);
    drop(app);
}

fn header_row(app: &mut BmuxApp) -> String {
    let mut buffer = bmux_tui::buffer::Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, 120, 30));
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    crate::render::render(app, &mut bmux_tui::paint::PaintCx::new(&mut frame));
    (0..buffer.area().height)
        .filter_map(|row| buffer.row_symbols(row))
        .find(|row| row.contains("bcode"))
        .expect("header row")
}

impl Session {
    fn selected_open(&mut self, effective_model_id: &str) -> [SessionEvent; 2] {
        let request = ExternalHarnessRequest::from_models_request(
            &bcode_harness_models::HarnessModelsRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "open-1".into(),
                instance: instance(),
                kind: bcode_harness_models::HarnessModelsRequestKind::OpenSelected {
                    open: Box::new(bcode_harness_models::HarnessOpenRequest {
                        context: None,
                        open_id: "open-1".into(),
                        session_id: self.id.to_string(),
                        generation: GENERATION,
                        working_directory: "/work".into(),
                        resume: None,
                        parent_assistance: None,
                        bridged_tools: Vec::new(),
                    }),
                    selection: bcode_harness_models::HarnessModelSelection {
                        model_id: "opus".into(),
                    },
                },
            },
        )
        .unwrap();
        let claimed = self.event(ExternalHarnessOperationRecord::DeliveryClaimed {
            request: request.clone(),
        });
        let completed = self.event(ExternalHarnessOperationRecord::DeliveryCompleted {
            request,
            response: bcode_session_models::external_harness::ExternalHarnessResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "open-1".into(),
                operation: bcode_harness_models::HarnessOperation::Open,
                kind:
                    bcode_session_models::external_harness::ExternalHarnessResponseKind::Selected {
                        target: HarnessSessionTarget::Prepared {
                            session: bcode_harness_models::HarnessPreparedSession {
                                open_id: "open-1".into(),
                                session_id: self.id.to_string(),
                                instance_id: "work".into(),
                                generation: GENERATION,
                                native_version: "1.0".into(),
                                requested_native_session_id: None,
                            },
                        },
                        evidence: bcode_harness_models::HarnessModelEvidence {
                            requested_model_id: "opus".into(),
                            effective_model_id: Some(effective_model_id.into()),
                        },
                    },
            },
        });
        [claimed, completed]
    }
}

#[test]
fn managed_header_names_the_native_model_and_never_the_bcode_selection() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut app = BmuxApp::new_with_history(Some(session.id), &[], &[]);
    app.set_managed_execution(session.id);
    app.set_managed_label("Claude Code".into());
    // The Bcode selection a client may still hold (carried over from a previous session, or
    // reported by an older daemon) is not what a managed conversation runs on.
    app.apply_runtime_selection(
        bcode_ipc::SessionRuntimeSelection {
            provider_plugin_id: Some("bcode.openai-compatible".into()),
            requested_model_id: Some("gpt-6.1-sol".into()),
            effective_model_id: Some("gpt-6.1-sol".into()),
            ..bcode_ipc::SessionRuntimeSelection::default()
        },
        None,
    );
    let configured = session.event(ExternalHarnessOperationRecord::Configured {
        instance: instance(),
        capabilities: Box::new(capabilities()),
        open_request: None,
    });
    app.absorb_session_event(&configured);
    let header = header_row(&mut app);
    assert!(header.contains("Claude Code"), "{header}");
    assert!(!header.contains("gpt-6.1-sol"), "{header}");

    for event in session.selected_open("claude-opus-5-5") {
        app.absorb_session_event(&event);
    }
    let header = header_row(&mut app);
    assert!(header.contains("Claude Code · claude-opus-5-5"), "{header}");
    assert!(!header.contains("gpt-6.1-sol"), "{header}");

    let usage = session.page(vec![HarnessObservationKind::Usage {
        input_tokens: 12,
        output_tokens: 1776,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        total_cost_micros: None,
        duration_ms: None,
        model: Some("claude-sonnet-5-5".into()),
    }]);
    app.absorb_session_event(&usage);
    let header = header_row(&mut app);
    drop(app);
    assert!(
        header.contains("Claude Code · claude-sonnet-5-5"),
        "{header}"
    );
}

impl Session {
    /// An acknowledged change of a setting.
    fn configured(&mut self, setting: bcode_harness_models::HarnessSessionSetting) -> SessionEvent {
        use bcode_session_models::external_harness::{
            ExternalHarnessResponse, ExternalHarnessResponseKind,
        };
        let binding = HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: self.id.to_string(),
            instance_id: "work".into(),
            native_session_id: "native".into(),
            native_version: "1.0".into(),
            generation: GENERATION,
        };
        self.event(ExternalHarnessOperationRecord::DeliveryCompleted {
            request: ExternalHarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "change-1".into(),
                instance: instance(),
                kind: ExternalHarnessRequestKind::Configure(
                    bcode_harness_models::HarnessConfigureRequest {
                        target: HarnessSessionTarget::Confirmed { session: binding },
                        mutation_id: "change-1".into(),
                        setting,
                    },
                ),
            },
            response: ExternalHarnessResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "change-1".into(),
                operation: bcode_harness_models::HarnessOperation::Configure,
                kind: ExternalHarnessResponseKind::Acknowledged {
                    mutation_id: "change-1".into(),
                },
            },
        })
    }

    fn released(&mut self) -> SessionEvent {
        let binding = HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: self.id.to_string(),
            instance_id: "work".into(),
            native_session_id: "native".into(),
            native_version: "1.0".into(),
            generation: GENERATION,
        };
        self.event(ExternalHarnessOperationRecord::TransportReleased {
            release: bcode_session_models::external_harness::ExternalHarnessTransportRelease {
                follow_up_questions: Vec::new(),
                close_request_id: "release-1".into(),
                instance: instance(),
                binding,
                lifetime: bcode_session_models::external_harness::ExternalHarnessLifetime {
                    daemon_instance_id: "daemon".into(),
                    artifact_id: "artifact".into(),
                    state_location_id: "location".into(),
                },
                reap_id: "reap-1".into(),
            },
        })
    }
}

fn managed_chat(session: &mut Session) -> crate::session_flow::ActiveChat {
    let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
    let mut app = BmuxApp::new_with_history(Some(session.id), &[], &[]);
    app.set_managed_execution(session.id);
    app.set_managed_label("Claude Code".into());
    let configured = session.event(ExternalHarnessOperationRecord::Configured {
        instance: instance(),
        capabilities: Box::new(capabilities()),
        open_request: None,
    });
    app.absorb_session_event(&configured);
    crate::session_flow::ActiveChat {
        app,
        agents: crate::session_flow::AgentCatalog::default(),
        attachment: crate::session_flow::ChatSessionAttachment::Attached {
            session_id: session.id,
        },
        event_sender,
        event_receiver,
        event_task: None,
        opening_session_progress: None,
        pending_effects: crate::effects::TuiEffectQueue::default(),
    }
}

#[test]
fn managed_steering_requires_evidence_and_never_overrides_follow_up() {
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let send = |chat: &mut crate::session_flow::ActiveChat, placement| {
        chat.app.replace_composer_with("adjust this");
        chat.app.stage_submission();
        crate::composer_flow::stage_session_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            chat,
            placement,
        );
        chat.pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .find_map(|entry| match entry.effect {
                crate::effects::TuiEffect::SubmitMessage { request } => {
                    Some((request.placement, request.expected_native_turn_id))
                }
                _ => None,
            })
    };
    assert_eq!(send(&mut chat, Steering), Some((FollowUp, None)));
    chat.app
        .absorb_session_event(&session.claimed("first", "first input"));
    // Without an observed turn the steer is still requested as a steer; the client queues it
    // for the next native turn, saying why, when the harness cannot take it.
    assert_eq!(send(&mut chat, Steering), Some((Steering, None)));
    chat.app.absorb_session_event(&session.page(vec![
        HarnessObservationKind::SubmissionAccepted {
            submission_id: "first".into(),
            attempt_id: "attempt".into(),
            native_turn_id: "native-7".into(),
        },
    ]));
    assert_eq!(
        send(&mut chat, Steering),
        Some((Steering, Some("native-7".into())))
    );
    chat.app.managed_composer.placement = Some(HarnessPlacement::Steer {
        expected_native_turn_id: "pin".into(),
    });
    assert_eq!(send(&mut chat, FollowUp), Some((FollowUp, None)));
    chat.app.managed_composer.placement = None;
    chat.app
        .absorb_session_event(&session.page(vec![HarnessObservationKind::Settlement {
            native_turn_id: "native-7".into(),
        }]));
    assert_eq!(send(&mut chat, Steering), Some((FollowUp, None)));
}

#[test]
fn ordinary_steering_falls_back_to_a_follow_up_and_explicit_steering_offers_alternatives() {
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let keymap = crate::keymap::BmuxKeyMap::from_config(&bcode_config::BcodeConfig::default().tui);
    chat.app
        .set_effective_keymap(std::sync::Arc::new(keymap.registry().clone()));
    chat.app
        .absorb_session_event(&session.claimed("first", "first input"));
    let staged = |chat: &mut crate::session_flow::ActiveChat, placement| {
        chat.app.replace_composer_with("adjust this");
        chat.app.stage_submission();
        crate::composer_flow::stage_session_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            chat,
            placement,
        );
        chat.pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .find_map(|entry| match entry.effect {
                crate::effects::TuiEffect::SubmitMessage { request } => {
                    Some((request.steering_fallback, request.steering_refusal_hint))
                }
                _ => None,
            })
            .expect("staged request")
    };
    // Ordinary input is queued for the next native turn when it cannot steer; nothing to refuse.
    assert_eq!(staged(&mut chat, Steering), (true, None));
    assert_eq!(staged(&mut chat, FollowUp), (true, None));

    // Explicit steering of a named native turn stays exact and offers the alternatives.
    chat.app.managed_composer.placement = Some(HarnessPlacement::Steer {
        expected_native_turn_id: "native-7".into(),
    });
    let (fallback, hint) = staged(&mut chat, Steering);
    assert!(!fallback);
    let steer = hint.expect("explicit steer carries refusal alternatives");
    assert!(
        steer.contains("Queue as follow-up (ctrl+shift+enter)"),
        "{steer}"
    );
    assert!(steer.contains("interrupt the turn (escape"), "{steer}");
    assert!(!steer.contains("/native composer steer"), "{steer}");
    drop(chat);
}

#[test]
fn a_released_native_process_is_resumed_when_the_conversation_is_reopened() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let mut loop_state = crate::chat_loop::ChatLoopState::new_access(None, None, None, false);
    loop_state.set_managed_generation_for_test(GENERATION);
    let released = session.released();
    chat.app.absorb_session_event(&released);
    assert!(crate::managed_flow::reconcile_interactions(
        &mut chat,
        &mut loop_state
    ));
    assert_eq!(
        chat.app.managed_exit_request(),
        Some(crate::app::ManagedExitRequest::Recover)
    );
    // The resume is under way, and what it says stays: it is not asked for again.
    assert!(chat.app.take_resume_request());
    chat.app.begin_agent_resume();
    chat.app.set_status("it is ready".into());
    let _ = crate::managed_flow::reconcile_interactions(&mut chat, &mut loop_state);
    assert_eq!(chat.app.managed_exit_request(), None);
    assert_eq!(chat.app.status(), "it is ready");
    drop(chat);
}

#[test]
fn another_model_is_asked_for_once_when_the_released_agent_runs_again() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let change = crate::runtime::ModelChange::new(session.id, "other".into());
    let requested = |chat: &mut crate::session_flow::ActiveChat| {
        let effects = chat.pending_effects.drain_runtime().0;
        effects
            .into_iter()
            .filter(|scheduled| {
                matches!(
                    &scheduled.effect,
                    crate::effects::TuiEffect::ConfigureManagedSession {
                        setting: bcode_harness_models::HarnessSessionSetting::Model { model_id },
                        ..
                    } if model_id == "other"
                )
            })
            .count()
    };
    // Leaving released the agent: this entry only resumes it, and a request would be refused.
    let mut chat = managed_chat(&mut session);
    let mut loop_state = crate::chat_loop::ChatLoopState::new_access(None, None, None, false);
    loop_state.set_managed_generation_for_test(GENERATION);
    let released = session.released();
    chat.app.absorb_session_event(&released);
    change.request(&mut chat, &mut loop_state);
    assert_eq!(requested(&mut chat), 0);
    // It runs again under the next generation. A later entry does not ask again.
    loop_state.set_managed_generation_for_test(GENERATION + 1);
    change.clone().request(&mut chat, &mut loop_state);
    assert_eq!(requested(&mut chat), 1);
    let mut loop_state = crate::chat_loop::ChatLoopState::new_access(None, None, None, false);
    loop_state.set_managed_generation_for_test(GENERATION + 1);
    change.request(&mut chat, &mut loop_state);
    assert_eq!(requested(&mut chat), 0);
    drop(chat);
}

#[test]
fn a_resumed_agent_is_told_again_of_a_model_that_it_never_answered_with() {
    use bcode_harness_models::HarnessSessionSetting;
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    assert!(crate::runtime::ModelChange::unanswered(&chat).is_none());
    let switched = session.configured(HarnessSessionSetting::Model {
        model_id: "other".into(),
    });
    chat.app.absorb_session_event(&switched);
    assert!(crate::runtime::ModelChange::unanswered(&chat).is_some());
    // The agent answered with it, so it keeps it by itself.
    let answered = session.page(vec![HarnessObservationKind::Usage {
        input_tokens: 12,
        output_tokens: 1776,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        total_cost_micros: None,
        duration_ms: None,
        model: Some("other-1".into()),
    }]);
    chat.app.absorb_session_event(&answered);
    assert!(crate::runtime::ModelChange::unanswered(&chat).is_none());
    drop(chat);
}

#[test]
fn a_conversation_that_cannot_be_resumed_stays_readable_with_the_reason() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let mut loop_state = crate::chat_loop::ChatLoopState::new_access(None, None, None, false);
    loop_state.set_managed_generation_for_test(GENERATION);
    let claimed = session.claimed("submission-1", "what model are you?");
    chat.app.absorb_session_event(&claimed);
    let reply = session.page(vec![HarnessObservationKind::Result {
        text: "I'm Claude Opus 5.5.".into(),
    }]);
    chat.app.absorb_session_event(&reply);
    chat.app.mark_managed_resume_unavailable(
        "Claude Code could not be resumed: still open in another Bcode build.".into(),
    );
    let released = session.released();
    chat.app.absorb_session_event(&released);
    // No resume loop: the failed resume is not attempted again in this attachment.
    let _ = crate::managed_flow::reconcile_interactions(&mut chat, &mut loop_state);
    assert_eq!(chat.app.managed_exit_request(), None);
    chat.app
        .request_managed_exit(crate::app::ManagedExitRequest::Recover);
    assert_eq!(chat.app.managed_exit_request(), None);
    assert!(!chat.app.managed_input_ready());
    // The history stays readable, and the reason stays in the transcript, whatever the status
    // line shows later.
    chat.app.set_status("ready".into());
    let texts = chat
        .app
        .session_view_snapshot()
        .transcript
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            TranscriptViewItemKind::UserMessage { message } => {
                Some(format!("user: {}", message.text))
            }
            TranscriptViewItemKind::AssistantMessage { message } => {
                Some(format!("assistant: {}", message.text))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        [
            "user: what model are you?",
            "assistant: I'm Claude Opus 5.5."
        ]
    );
    assert!(
        chat.app
            .ephemeral_notices()
            .any(|notice| notice.text().contains("could not be resumed"))
    );
    // Leaving for another session still works.
    chat.app
        .request_managed_exit(crate::app::ManagedExitRequest::Navigate(None));
    assert_eq!(
        chat.app.managed_exit_request(),
        Some(crate::app::ManagedExitRequest::Navigate(None))
    );
    drop(chat);
}

#[test]
fn the_next_message_carries_denials_the_native_agent_was_not_told() {
    use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let mut page = session.page(vec![HarnessObservationKind::Interaction {
        interaction: bcode_harness_models::HarnessInteraction {
            request_id: "denied-1".into(),
            session_id: session.id.to_string(),
            generation: GENERATION,
            kind: bcode_harness_models::HarnessInteractionKind::Approval,
            prompt: "Allow?".into(),
            scope: String::new(),
            choices: Vec::new(),
            tool_name: Some("Bash".into()),
            input_preview: None,
        },
    }]);
    if let SessionEventKind::ExternalHarnessOperation { operation } = &mut page.kind
        && let ExternalHarnessOperationRecord::ObservationPage { host_decisions, .. } =
            &mut operation.record
    {
        host_decisions.push(HostApprovalDecision {
            request_id: "denied-1".into(),
            approved: false,
            decided_by: HostApprovalAuthority::AgentPolicy,
            reason: Some("network access is not allowed".into()),
        });
    }
    chat.app.absorb_session_event(&page);
    // Decided by the host: no dialog was ever offered.
    assert_eq!(chat.app.pending_external_interactions(), []);
    chat.app.replace_composer_with("try another way");
    chat.app.stage_submission();
    assert!(crate::composer_flow::stage_session_message(
        std::path::Path::new("."),
        crate::TuiLaunchOptions::default(),
        &mut chat,
        bcode_ipc::PromptPlacement::FollowUp
    ));
    let request = chat
        .pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .find_map(|scheduled| match scheduled.effect {
            crate::effects::TuiEffect::SubmitMessage { request } => Some(request),
            _ => None,
        })
        .expect("message sent");
    assert_eq!(
        request.native_denials,
        ["Bash: network access is not allowed"]
    );
    assert_eq!(request.message, "try another way");
    drop(chat);
}

#[test]
fn a_stop_that_only_ended_a_wait_is_not_told_as_a_stop() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let client = bcode_client::BcodeClient::default_endpoint();
    let passive = client
        .clone()
        .with_daemon_availability(bcode_client::DaemonAvailability::RequireRunning);
    let mut loop_state = crate::chat_loop::ChatLoopState::new(&client, &passive, false);
    let here = std::path::PathBuf::from(".");
    let mut settings = crate::chat_loop::TuiRuntimeSettings::bootstrap(here.clone(), &[]);
    let mut draft = crate::chat_loop::DraftAutosave::new(here, String::new());
    for (asked, words) in [(false, "Waits no longer"), (true, "Stop requested")] {
        crate::chat_loop::apply_effect_result_with_frontend(
            &mut settings,
            &mut chat,
            &mut draft,
            &mut loop_state,
            crate::effects::TuiEffectResult::CancelTurn {
                session_id: session.id,
                result: Ok(asked),
            },
            None,
        );
        assert!(
            chat.app.status().starts_with(words),
            "{}",
            chat.app.status()
        );
    }
}

/// Esc Esc on a stuck native turn: the second press arrives after the queued follow-up has
/// started, and must still name the stuck turn, so the native backend ignores it instead of
/// stopping the follow-up. A later, separate press targets whatever runs then.
#[test]
fn a_repeated_interrupt_names_the_turn_the_first_press_stopped() {
    let mut session = Session {
        id: SessionId::new(),
        sequence: 0,
    };
    let mut chat = managed_chat(&mut session);
    let client = bcode_client::BcodeClient::default_endpoint();
    let passive = client
        .clone()
        .with_daemon_availability(bcode_client::DaemonAvailability::RequireRunning);
    let mut loop_state = crate::chat_loop::ChatLoopState::new(&client, &passive, false);
    let cancel_target = |chat: &mut crate::session_flow::ActiveChat,
                         loop_state: &mut crate::chat_loop::ChatLoopState| {
        crate::chat_loop::start_cancel_turn(chat, loop_state);
        chat.pending_effects
            .drain_runtime()
            .0
            .into_iter()
            .find_map(|entry| match entry.effect {
                crate::effects::TuiEffect::CancelTurn {
                    expected_submission_id,
                    ..
                } => Some(expected_submission_id),
                _ => None,
            })
            .expect("cancel requested")
    };

    chat.app
        .absorb_session_event(&session.claimed("stuck", "fix everything"));
    assert_eq!(
        cancel_target(&mut chat, &mut loop_state),
        Some("stuck".into())
    );

    // The stuck turn ends and the queued follow-up starts at once.
    chat.app
        .absorb_session_event(&session.page(vec![HarnessObservationKind::Execution {
            event: bcode_harness_models::HarnessExecutionEvent::SubmissionTerminal {
                attempt: bcode_harness_models::HarnessAttemptIdentity {
                    submission_id: "stuck".into(),
                    attempt_id: "attempt-1".into(),
                },
                native_turn_id: None,
                native_frame_id: None,
                disposition: bcode_harness_models::HarnessTerminalDisposition::Interrupted,
                output: None,
            },
        }]));
    chat.app
        .absorb_session_event(&session.claimed("follow-up", "queued follow-up"));
    assert_eq!(
        cancel_target(&mut chat, &mut loop_state),
        Some("stuck".into()),
        "the quick second press still names the stopped turn"
    );

    // A separate press later stops the follow-up.
    let later = std::time::Instant::now() + crate::composer_flow::INTERRUPT_REPEAT_WINDOW * 2;
    assert_eq!(
        chat.app.managed_composer.interrupt_target.target(later),
        Some("follow-up".into())
    );
    drop(chat);
}
