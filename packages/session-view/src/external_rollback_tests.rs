//! A refused external event leaves the whole view as it was, whatever kind of event it is.

use bcode_harness_models::{
    HarnessConfigureRequest, HarnessControlRequest, HarnessOpenRequest, HarnessPermissionMode,
    HarnessSessionSetting, HarnessTerminalDisposition,
};
use bcode_session_models::SessionTokenUsage;
use bcode_session_models::external_harness::{
    ExternalHarnessLifetime, ExternalHarnessRecovery, ExternalHarnessTransportRelease,
    HostApprovalAuthority, HostApprovalDecision,
};
use bcode_session_view_models::retention::ObservationRetentionUsage;

use super::*;
use crate::external_reducer::ExternalJournal;

/// Everything the view holds, private reducer state included.
fn whole(view: &SessionView) -> String {
    format!("{view:#?}")
}

impl Fixture {
    fn release(&self) -> ExternalHarnessTransportRelease {
        ExternalHarnessTransportRelease {
            follow_up_questions: Vec::new(),
            close_request_id: "shutdown-1".into(),
            instance: instance(),
            binding: self.binding(GENERATION),
            lifetime: ExternalHarnessLifetime {
                daemon_instance_id: "daemon".into(),
                artifact_id: "artifact".into(),
                state_location_id: "location".into(),
            },
            reap_id: "open-1".into(),
        }
    }

    fn released(&mut self) -> SessionEvent {
        let release = self.release();
        self.operation(
            GENERATION,
            ExternalHarnessOperationRecord::TransportReleased { release },
        )
    }

    fn recovery(&mut self) -> SessionEvent {
        let next = GENERATION + 1;
        let recovery = ExternalHarnessRecovery {
            previous_owner: ExternalHarnessOwner {
                session_id: self.session_id,
                generation: GENERATION,
                artifact_id: "artifact".into(),
                daemon_id: "daemon".into(),
            },
            release_event_sequence: self.sequence,
            release: self.release(),
            capabilities: capabilities(),
            resume_request: Self::request(
                ExternalHarnessRequestKind::Open(HarnessOpenRequest {
                    context: None,
                    open_id: "recover-1".into(),
                    session_id: self.session_id.to_string(),
                    generation: next,
                    working_directory: "/workspace".into(),
                    resume: Some(self.binding(next)),
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                }),
                "recover-1",
            ),
            abandoned: false,
        };
        self.operation(
            next,
            ExternalHarnessOperationRecord::RecoveryPrepared {
                recovery: Box::new(recovery),
            },
        )
    }

    fn question(&self, request_id: &str) -> HarnessInteraction {
        HarnessInteraction {
            kind: HarnessInteractionKind::Question,
            prompt: "Which color?".into(),
            tool_name: None,
            input_preview: None,
            ..self.interaction(GENERATION, request_id)
        }
    }

    fn denied_by_host(&mut self, request_id: &str) -> SessionEvent {
        let interaction = self.interaction(GENERATION, request_id);
        with_host_decisions(
            self.page(vec![(
                "host-denied",
                HarnessObservationKind::Interaction { interaction },
            )]),
            vec![HostApprovalDecision {
                request_id: request_id.into(),
                approved: false,
                decided_by: HostApprovalAuthority::AgentPolicy,
                reason: Some("not allowed".into()),
            }],
        )
    }
}

fn compacted() -> HarnessObservationKind {
    HarnessObservationKind::Vendor {
        namespace: bcode_harness_models::NATIVE_CONTEXT_NAMESPACE.into(),
        detail: serde_json::json!({"code": "compacted"}),
    }
}

fn tool(input_json: &str) -> HarnessObservationKind {
    HarnessObservationKind::Tool {
        native_tool_id: "toolu_1".into(),
        name: "Bash".into(),
        status: "running".into(),
        input_json: Some(input_json.into()),
    }
}

/// A view where every part an external event can change already holds something.
fn busy_view(fixture: &mut Fixture) -> (SessionView, ObservationRetentionUsage) {
    let mut view = SessionView::new();
    let mut ledger = view.observation_retention_usage(limits()).unwrap();
    let approval = fixture.interaction(GENERATION, "approval-1");
    let question = fixture.question("question-1");
    let events = [
        fixture.configured(),
        fixture.page(vec![
            ("tool", tool("{}")),
            (
                "approval",
                HarnessObservationKind::Interaction {
                    interaction: approval,
                },
            ),
            (
                "question",
                HarnessObservationKind::Interaction {
                    interaction: question,
                },
            ),
            ("compacted", compacted()),
        ]),
        turn_usage(fixture, "usage", "opus"),
        fixture.denied_by_host("denied-1"),
    ];
    for event in &events {
        view.apply_event_bounded(event, &mut ledger, limits())
            .unwrap();
    }
    for event in [
        fixture.live_text("msg-1:0", 1, 0, "Hel"),
        fixture.live_reasoning("msg-0:0", "Think"),
    ] {
        view.apply_live_event_bounded(&event, &mut ledger, limits())
            .unwrap();
    }
    (view, ledger)
}

/// Observations of what the native agent said, did and asked.
fn content_kinds(fixture: &Fixture) -> Vec<(&'static str, HarnessObservationKind)> {
    vec![
        (
            "text",
            HarnessObservationKind::Text {
                text: "Hello".into(),
                segment_id: Some("msg-1:0".into()),
            },
        ),
        (
            "reasoning",
            HarnessObservationKind::Reasoning {
                segment_id: Some("msg-0:0".into()),
                text: "Thinking done".into(),
                opaque: false,
            },
        ),
        ("tool", tool("{\"command\":\"ls\"}")),
        (
            "tool-result",
            HarnessObservationKind::ToolResult {
                native_tool_id: "toolu_1".into(),
                output: "ok".into(),
                is_error: false,
                truncated: false,
            },
        ),
        (
            "result",
            HarnessObservationKind::Result {
                text: "All done".into(),
            },
        ),
        (
            "new-usage",
            HarnessObservationKind::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_input_tokens: 3,
                cache_creation_input_tokens: 4,
                total_cost_micros: Some(5),
                duration_ms: None,
                model: Some("sonnet".into()),
            },
        ),
        (
            "new-approval",
            HarnessObservationKind::Interaction {
                interaction: fixture.interaction(GENERATION, "approval-2"),
            },
        ),
        (
            "new-question",
            HarnessObservationKind::Interaction {
                interaction: fixture.question("question-2"),
            },
        ),
        (
            "withdrawn",
            HarnessObservationKind::InteractionWithdrawn {
                request_id: "question-1".into(),
            },
        ),
        (
            "diagnostic",
            HarnessObservationKind::Diagnostic {
                code: "rate_limited".into(),
                message: "Usage limit reached".into(),
            },
        ),
        (
            "subagent",
            HarnessObservationKind::Subagent {
                native_agent_id: "agent-1".into(),
                status: "started a search".into(),
            },
        ),
    ]
}

/// Observations of the native process and its turns.
fn lifecycle_kinds(fixture: &Fixture) -> Vec<(&'static str, HarnessObservationKind)> {
    let mut disconnected = idle();
    disconnected.connectivity = HarnessConnectivity::Disconnected;
    vec![
        ("compacted-again", compacted()),
        (
            "vendor",
            HarnessObservationKind::Vendor {
                namespace: "extension".into(),
                detail: serde_json::json!({"private": true}),
            },
        ),
        (
            "accepted",
            HarnessObservationKind::SubmissionAccepted {
                submission_id: "submission-1".into(),
                attempt_id: "attempt-1".into(),
                native_turn_id: "turn".into(),
            },
        ),
        (
            "consumed",
            HarnessObservationKind::SubmissionConsumed {
                submission_id: "submission-1".into(),
                attempt_id: "attempt-1".into(),
                native_frame_id: "frame".into(),
            },
        ),
        (
            "result-observed",
            HarnessObservationKind::SubmissionResultObserved {
                submission_id: "submission-1".into(),
                attempt_id: "attempt-1".into(),
                native_frame_id: "frame".into(),
                is_error: false,
                queued_user_sends: Some(0),
            },
        ),
        (
            "execution",
            native_kind(serde_json::json!({"kind": "execution", "event": {
                "event": "submission_terminal",
                "attempt": {"submission_id": "submission-1", "attempt_id": "attempt-1"},
                "native_turn_id": null, "native_frame_id": "frame",
                "disposition": "completed", "output": "done"}})),
        ),
        (
            "bound",
            HarnessObservationKind::BindingConfirmed {
                open_id: "open-1".into(),
                binding: fixture.binding(GENERATION),
            },
        ),
        (
            "status",
            HarnessObservationKind::Status {
                status: disconnected,
            },
        ),
        (
            "terminal",
            HarnessObservationKind::NativeTurnTerminal {
                native_turn_id: "turn".into(),
                disposition: HarnessTerminalDisposition::Completed,
            },
        ),
        (
            "settled",
            HarnessObservationKind::Settlement {
                native_turn_id: "turn".into(),
            },
        ),
    ]
}

/// A denied approval and an answered question.
fn responses(fixture: &Fixture) -> (ExternalHarnessRequest, ExternalHarnessRequest) {
    let respond = |request_id: &str, value| {
        let mut request = fixture.respond_request(request_id);
        if let ExternalHarnessRequestKind::Respond { response, .. } = &mut request.kind {
            response.value = value;
        }
        request
    };
    (
        respond(
            "approval-1",
            HarnessResponseValue::Approval {
                approved: false,
                reason: None,
            },
        ),
        respond(
            "question-1",
            HarnessResponseValue::Answer {
                text: "Blue".into(),
                choice_id: None,
            },
        ),
    )
}

/// Requests with their outcomes, as claimed and as completed.
fn delivery_events(fixture: &mut Fixture) -> Vec<(String, SessionEvent)> {
    let target = HarnessSessionTarget::Confirmed {
        session: fixture.binding(GENERATION),
    };
    let acknowledged = |id: &str| ExternalHarnessResponseKind::Acknowledged {
        mutation_id: id.into(),
    };
    let submit = fixture.submit_request("hello");
    let receipt = ExternalHarnessResponseKind::Receipt(HarnessReceipt {
        submission_id: "submission-1".into(),
        attempt_id: "attempt-1".into(),
        session_id: fixture.session_id.to_string(),
        generation: GENERATION,
        state: HarnessDeliveryState::Accepted,
        native_request_id: None,
    });
    let (refusal, answer) = responses(fixture);
    let configure = |id: &str, setting| {
        Fixture::request(
            ExternalHarnessRequestKind::Configure(HarnessConfigureRequest {
                target: target.clone(),
                mutation_id: id.into(),
                setting,
            }),
            id,
        )
    };
    let model = configure(
        "model",
        HarnessSessionSetting::Model {
            model_id: "sonnet".into(),
        },
    );
    let mode = configure(
        "mode",
        HarnessSessionSetting::PermissionMode {
            mode: HarnessPermissionMode::Plan,
        },
    );
    let control = |id: &str| HarnessControlRequest {
        target: target.clone(),
        mutation_id: id.into(),
        expected_submission_id: None,
    };
    let interrupt = Fixture::request(
        ExternalHarnessRequestKind::Interrupt(control("interrupt")),
        "interrupt",
    );
    let close = Fixture::request(ExternalHarnessRequestKind::Close(control("close")), "close");
    let failure = ExternalHarnessResponseKind::Failure(HarnessFailure::Unavailable);
    let requests = [
        ("submit", submit.clone(), HarnessOperation::Submit, receipt),
        ("failed submit", submit, HarnessOperation::Submit, failure),
        (
            "refusal",
            refusal,
            HarnessOperation::Respond,
            acknowledged("response-1"),
        ),
        (
            "answer",
            answer,
            HarnessOperation::Respond,
            acknowledged("response-1"),
        ),
        (
            "model",
            model,
            HarnessOperation::Configure,
            acknowledged("model"),
        ),
        (
            "mode",
            mode,
            HarnessOperation::Configure,
            acknowledged("mode"),
        ),
        (
            "interrupt",
            interrupt,
            HarnessOperation::Interrupt,
            acknowledged("interrupt"),
        ),
        (
            "close",
            close,
            HarnessOperation::Close,
            acknowledged("close"),
        ),
    ];
    let mut events = Vec::new();
    for (name, request, operation, kind) in requests {
        let [claimed, completed] =
            delivered(fixture, GENERATION, "daemon", &request, operation, kind);
        events.push((format!("claimed {name}"), claimed));
        events.push((format!("completed {name}"), completed));
    }
    let [claimed, completed] = selected_open(fixture, Some("sonnet"));
    events.push(("claimed open".to_owned(), claimed));
    events.push(("completed open".to_owned(), completed));
    events
}

/// The events of the earlier envelope form, one for each record.
fn envelope_events(fixture: &mut Fixture) -> Vec<(String, SessionEvent)> {
    let ExternalHarnessRequestKind::Submit { submission, .. } = fixture.submit_request("hi").kind
    else {
        panic!("submit request");
    };
    let ExternalHarnessRequestKind::Respond { response, .. } =
        fixture.respond_request("approval-1").kind
    else {
        panic!("respond request");
    };
    let records = [
        (
            "binding",
            ExternalBackendRecord::Binding {
                instance: instance(),
                binding: fixture.binding(GENERATION + 1),
            },
        ),
        (
            "submission",
            ExternalBackendRecord::Submission { submission },
        ),
        (
            "receipt",
            ExternalBackendRecord::Receipt {
                receipt: HarnessReceipt {
                    submission_id: "submission-1".into(),
                    attempt_id: "attempt-1".into(),
                    session_id: fixture.session_id.to_string(),
                    generation: GENERATION,
                    state: HarnessDeliveryState::Accepted,
                    native_request_id: None,
                },
            },
        ),
        (
            "observation",
            ExternalBackendRecord::Observation {
                observation: fixture.observation(GENERATION, "compacted-again", compacted()),
            },
        ),
        (
            "response",
            ExternalBackendRecord::Response {
                interaction: fixture.interaction(GENERATION, "approval-1"),
                response,
            },
        ),
    ];
    records
        .into_iter()
        .map(|(name, record)| (format!("envelope {name}"), fixture.envelope(record)))
        .collect()
}

/// Each kind of external event, each able to follow [`busy_view`].
fn every_event(fixture: &mut Fixture) -> Vec<(String, SessionEvent)> {
    let mut events = vec![
        ("released".to_owned(), fixture.released()),
        ("recovery".to_owned(), fixture.recovery()),
        ("configured".to_owned(), fixture.configured()),
        ("host denial".to_owned(), fixture.denied_by_host("denied-2")),
    ];
    let mut disconnected = fixture.page(Vec::new());
    if let SessionEventKind::ExternalHarnessOperation { operation } = &mut disconnected.kind
        && let ExternalHarnessOperationRecord::ObservationPage { page, .. } = &mut operation.record
    {
        page.status.connectivity = HarnessConnectivity::Disconnected;
    }
    events.push(("disconnected page".to_owned(), disconnected));
    let mut kinds = content_kinds(fixture);
    kinds.extend(lifecycle_kinds(fixture));
    // A later generation also ends what the earlier one still asked.
    let later = kinds
        .iter()
        .filter(|(name, _)| matches!(*name, "text" | "tool" | "new-usage" | "compacted-again"))
        .cloned()
        .collect();
    let later = fixture.page_at(GENERATION + 1, later);
    events.push(("later generation".to_owned(), later));
    for (name, kind) in kinds {
        events.push((format!("observed {name}"), fixture.page(vec![(name, kind)])));
    }
    events.extend(delivery_events(fixture));
    events.extend(envelope_events(fixture));
    events
}

/// Require `view` to hold what `before` shows, and name the first difference otherwise.
fn assert_unchanged(name: &str, before: &str, view: &SessionView) {
    let after = whole(view);
    let changed = before
        .lines()
        .zip(after.lines())
        .find(|(before, after)| before != after);
    assert!(before == after, "{name} left a change: {changed:?}");
}

/// Refuse `event` and require the view and the ledger to stay as they were.
fn refuse(
    name: &str,
    view: &mut SessionView,
    event: &SessionEvent,
    mut ledger: ObservationRetentionUsage,
    limits_at_refusal: ObservationRetentionLimits,
) {
    let before = whole(view);
    let usage = view.observation_retention_usage(limits()).unwrap();
    let charged = ledger;
    assert!(
        view.apply_event_bounded(event, &mut ledger, limits_at_refusal)
            .is_err(),
        "{name} must be refused"
    );
    assert_unchanged(name, &before, view);
    assert_eq!(ledger, charged, "{name}");
    // The text does not show capacities, which the ledger counts.
    assert_eq!(
        view.observation_retention_usage(limits()).unwrap(),
        usage,
        "{name}"
    );
}

#[test]
fn every_refused_external_event_leaves_the_whole_view_unchanged() {
    for connection_ended in [false, true] {
        let mut fixture = Fixture::new();
        let (mut view, mut ledger) = busy_view(&mut fixture);
        if connection_ended {
            let released = fixture.released();
            view.apply_event_bounded(&released, &mut ledger, limits())
                .unwrap();
        }
        for (name, event) in every_event(&mut fixture) {
            // The event itself is fine: with room left, an equal view accepts it.
            let mut accepting = view.clone();
            let mut room = accepting.observation_retention_usage(limits()).unwrap();
            accepting
                .apply_event_bounded(&event, &mut room, limits())
                .unwrap_or_else(|_| panic!("{name} must be valid"));

            // No room is left at all, so the event is refused before it is reduced.
            let full = ObservationRetentionLimits {
                scalar_capacity_bytes: ledger.scalar_capacity_bytes,
                collection_entries: ledger.collection_entries,
                value_nodes: ledger.value_nodes,
                ..limits()
            };
            refuse(&name, &mut view, &event, ledger, full);

            // Here the final charge is refused, after the event is reduced. Admission reserves
            // room generously, so a limit alone seldom gets that far; a ledger that does not
            // cover the view fails the same charge for every event.
            let uncovered = ObservationRetentionUsage::default();
            refuse(&name, &mut view, &event, uncovered, limits());
        }
    }
}

#[test]
fn rollback_restores_the_split_of_usage_without_a_request() {
    let mut view = SessionView::new();
    let before = whole(&view);
    let mut journal = ExternalJournal::begin(&view);
    let usage = SessionTokenUsage {
        input_tokens: Some(3),
        output_tokens: Some(4),
        ..SessionTokenUsage::default()
    };
    view.apply_external_usage(&mut journal, &usage);
    assert_ne!(whole(&view), before);
    view.rollback_external(journal);
    assert_unchanged("usage without a request", &before, &view);
}
