#[path = "background_store_tests.rs"]
mod background_store_tests;
#[path = "native_parity_tests.rs"]
mod native_parity_tests;
#[path = "observation_cycle_tests.rs"]
mod observation_cycle_tests;
#[cfg(unix)]
#[path = "retry_memory_tests.rs"]
mod retry_memory_tests;

use super::*;
use bcode_claude_code::{Event, NativeMessage, Settlement};
use bcode_harness_models::{
    HarnessActivity, HarnessAssistanceGrant, HarnessAuthBinding, HarnessContractError,
    HarnessObservationKind, HarnessResponseValue, HarnessSessionBinding, HarnessUsageLimit,
};
use serde_json::json;

#[test]
fn native_auth_configuration_and_capability_matrix() {
    use bcode_claude_code::NativeAuthSupport;
    for (status, full, expected) in [
        (false, false, NativeAuthSupport::Unknown),
        (true, false, NativeAuthSupport::VerifiedStatus),
        (false, true, NativeAuthSupport::VerifiedStatusAndLogin),
        (true, true, NativeAuthSupport::VerifiedStatusAndLogin),
    ] {
        let config: InstanceConfig = serde_json::from_value(json!({
            "executable": "/isolated/claude",
            "config_directory": "/isolated/config",
            "exact_version": "test-only",
            "verified_native_auth_status": status,
            "verified_native_auth": full
        }))
        .unwrap();
        assert_eq!(config.native_auth_support(), expected);
        let capability = native_auth_capability(config.native_auth_support());
        assert_eq!(
            capability.support,
            if status || full {
                HarnessSupportLevel::Constrained
            } else {
                HarnessSupportLevel::Unsupported
            }
        );
    }
    let defaults: InstanceConfig = serde_json::from_value(json!({
        "executable": "/isolated/claude",
        "config_directory": "/isolated/config",
        "exact_version": "test-only"
    }))
    .unwrap();
    assert_eq!(defaults.native_auth_support(), NativeAuthSupport::Unknown);
}

#[test]
fn execution_terminal_is_only_exact_attribution_plus_native_result_not_idle() {
    use bcode_claude_code::{AttributionStage, SubmissionAttribution};
    use bcode_harness_models::{HarnessExecutionEvent, HarnessTerminalDisposition};
    let mut normalizer = normalizer();
    normalizer.configure_execution(true, true);
    let submission = HarnessSubmission {
        submission_id: "foreground".into(),
        attempt_id: "00000000-0000-4000-8000-000000000001".into(),
        session_id: "session".into(),
        generation: 7,
        text: "hello".into(),
        placement: HarnessPlacement::NextTurn,
    };
    let uuid = normalizer.retain_submission(&submission).unwrap();
    let idle = normalizer.event(Event::Message(NativeMessage::System(
        json!({"type":"system","subtype":"session_state_changed","state":"idle"}),
    )));
    assert!(!idle.iter().any(|observation| matches!(
        observation.kind,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal { .. }
        }
    )));
    let frame = "00000000-0000-4000-8000-000000000002";
    normalizer.event(Event::Attribution(SubmissionAttribution {
        native_frame_uuid: frame.into(),
        primary: uuid.clone(),
        consumed: vec![uuid],
        resumed: false,
        stage: AttributionStage::Result {
            is_error: false,
            queued_turn_count: Some(0),
        },
    }));
    let result = Event::Message(NativeMessage::Result(
        json!({"type":"result","uuid":frame,"subtype":"success","is_error":false,"result":"complete output"}),
    ));
    let observations = normalizer.event(result.clone());
    assert!(observations.iter().any(|observation| matches!(&observation.kind,
        HarnessObservationKind::Execution { event: HarnessExecutionEvent::SubmissionTerminal {
            attempt, native_turn_id: None, native_frame_id: Some(id), disposition: HarnessTerminalDisposition::Completed, output: Some(text)
        }} if attempt.submission_id == "foreground" && id == frame && text == "complete output")));
    assert!(!normalizer.event(result).iter().any(|observation| matches!(
        observation.kind,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal { .. }
        }
    )));
}

#[test]
fn acknowledged_normalized_execution_exceeds_1024_sequential_attempts() {
    use bcode_claude_code::{AttributionStage, SubmissionAttribution};
    let mut normalizer = normalizer();
    normalizer.configure_execution(true, true);
    normalizer.event(Event::Message(NativeMessage::System(
        json!({"type":"system","subtype":"init"}),
    )));
    for serial in 0..1100 {
        let submission = HarnessSubmission {
            submission_id: format!("submission-{serial}"),
            attempt_id: format!("00000000-0000-4000-8000-{serial:012x}"),
            session_id: "session".into(),
            generation: 7,
            text: "hello".into(),
            placement: HarnessPlacement::NextTurn,
        };
        let uuid = normalizer.retain_submission(&submission).unwrap();
        let frame = format!("11111111-1111-4111-8111-{serial:012x}");
        let mut observations = normalizer.event(Event::Attribution(SubmissionAttribution {
            native_frame_uuid: frame.clone(),
            primary: uuid.clone(),
            consumed: vec![uuid],
            resumed: false,
            stage: AttributionStage::Result {
                is_error: false,
                queued_turn_count: Some(0),
            },
        }));
        observations.extend(normalizer.event(Event::Message(NativeMessage::Result(
            json!({"type":"result","uuid":frame,
            "subtype":"success","is_error":false,"result":"answer"}),
        ))));
        observations.extend(normalizer.event(Event::Message(NativeMessage::System(
            json!({"type":"system","subtype":"session_state_changed","state":"idle"}),
        ))));
        assert_eq!(normalizer.retire_acknowledged(), Vec::new());
        for observation in observations {
            normalizer.acknowledge_execution(&observation.observation_id);
        }
        assert_eq!(normalizer.retire_acknowledged().len(), 1);
        assert_eq!(normalizer.retained_attribution(), []);
    }
}

fn retained_page_ack(
    metadata: bcode_harness_models::HarnessRetentionPage,
    canonical_revision: u64,
) -> bcode_harness_models::HarnessRetentionContext {
    bcode_harness_models::HarnessRetentionContext {
        connection_id: metadata.connection_id,
        acknowledgment: Some(bcode_harness_models::HarnessCanonicalAck {
            page_id: metadata.page_id,
            observations_digest: metadata.observations_digest,
            canonical_revision,
        }),
        hydration: Vec::new(),
    }
}

#[test]
fn observation_ack_boundary_retires_1100_attempts_without_losing_pending_work() {
    use bcode_claude_code::{AttributionStage, SubmissionAttribution};
    let mut normalized = normalizer();
    normalized.configure_execution(true, true);
    normalized.event(Event::Message(NativeMessage::System(
        json!({"type":"system","subtype":"init"}),
    )));
    let prepared = HarnessPreparedSession {
        open_id: "open".into(),
        session_id: "session".into(),
        instance_id: "instance".into(),
        generation: 7,
        native_version: "tested-version".into(),
        requested_native_session_id: Some("native".into()),
    };
    let mut stream = StreamState {
        wake: std::sync::Arc::default(),
        normalizer: normalized,
        retention: retention::PageRetention::new("test-connection".into()),
        observations: VecDeque::new(),
        gap: false,
        gap_page: None,
        acknowledged: None,
        retired_attempts: Vec::new(),
        native_calls: native_calls::NativeCalls::default(),
    };
    let mut after = None;
    for serial in 0..1100 {
        let submission = HarnessSubmission {
            submission_id: format!("submission-{serial}"),
            attempt_id: format!("00000000-0000-4000-8000-{serial:012x}"),
            session_id: "session".into(),
            generation: 7,
            text: "hello".into(),
            placement: HarnessPlacement::NextTurn,
        };
        let uuid = stream.normalizer.retain_submission(&submission).unwrap();
        let frame = format!("11111111-1111-4111-8111-{serial:012x}");
        let events = [
            Event::Attribution(SubmissionAttribution {
                native_frame_uuid: frame.clone(),
                primary: uuid.clone(),
                consumed: vec![uuid],
                resumed: false,
                stage: AttributionStage::Result {
                    is_error: false,
                    queued_turn_count: Some(0),
                },
            }),
            Event::Message(NativeMessage::Result(
                json!({"type":"result","uuid":frame,"subtype":"success","is_error":false,"result":"answer"}),
            )),
            Event::Message(NativeMessage::System(
                json!({"type":"system","subtype":"session_state_changed","state":"idle"}),
            )),
        ];
        for event in events {
            let observations = stream.normalizer.event(event);
            assert!(stream.push(observations));
        }
        let request = HarnessObserveRequest {
            // The previous cycle ended on an unretained idle page: no acknowledgment.
            retention: None,
            target: HarnessSessionTarget::Confirmed { session: binding() },
            after: after.clone(),
            limit: 32,
            wait_millis: 0,
            native_verdicts: Vec::new(),
        };
        let HarnessServiceResponseKind::Observations { response: page } = stream
            .observation_page(&prepared, &request, &Settlement::Settled)
            .unwrap()
        else {
            panic!("page")
        };
        after = page.next_after;
        assert_eq!(stream.retired_attempts, Vec::new());
        let metadata = page.retention.expect("retained page");
        let request = HarnessObserveRequest {
            retention: Some(retained_page_ack(metadata, serial + 1)),
            after: after.clone(),
            ..request
        };
        let HarnessServiceResponseKind::Observations { response: empty } = stream
            .observation_page(&prepared, &request, &Settlement::Settled)
            .unwrap()
        else {
            panic!("empty retained page");
        };
        assert_eq!(empty.observations, Vec::new());
        // Nothing remains to transfer, so the idle poll is not retained.
        assert_eq!(empty.retention, None);
        assert_eq!(
            std::mem::take(&mut stream.retired_attempts).len(),
            1,
            "serial={serial}, retained={:?}, delivered={:?}",
            stream.normalizer.retained_attribution(),
            page.observations
        );
        assert_eq!(stream.normalizer.retained_attribution(), []);
    }
}

#[test]
fn attributed_attempts_are_retained_without_claiming_turn_acceptance() {
    use bcode_claude_code::{AttributionStage, SubmissionAttribution};
    let mut normalizer = normalizer();
    let submission = HarnessSubmission {
        submission_id: "submission-1".into(),
        attempt_id: "00000000-0000-4000-8000-000000000001".into(),
        session_id: "session".into(),
        generation: 7,
        text: "not part of retained evidence".into(),
        placement: HarnessPlacement::NextTurn,
    };
    let uuid = normalizer.retain_submission(&submission).unwrap();
    assert!(normalizer.retain_submission(&submission).is_err());
    let evidence = SubmissionAttribution {
        native_frame_uuid: "00000000-0000-4000-8000-000000000002".into(),
        primary: uuid.clone(),
        consumed: vec![uuid],
        resumed: false,
        stage: AttributionStage::Reply,
    };
    let observations = normalizer.event(Event::Attribution(evidence.clone()));
    assert_eq!(observations.len(), 1);
    assert_eq!(
        observations[0].kind,
        HarnessObservationKind::SubmissionConsumed {
            submission_id: submission.submission_id.clone(),
            attempt_id: submission.attempt_id.clone(),
            native_frame_id: evidence.native_frame_uuid.clone(),
        }
    );
    assert_eq!(observations[0].session_id, submission.session_id);
    assert_eq!(observations[0].generation, submission.generation);
    assert_eq!(
        normalizer.event(Event::Attribution(evidence.clone())),
        Vec::new()
    );
    assert_eq!(normalizer.retained_attribution().len(), 1);
    let retained = &normalizer.retained_attribution()[0];
    assert_eq!(retained.submission_id, submission.submission_id);
    assert_eq!(retained.attempt_id, submission.attempt_id);
    assert!(normalizer.turn_id.is_none());
    let mut conflicting = evidence;
    conflicting.stage = AttributionStage::Result {
        is_error: false,
        queued_turn_count: Some(0),
    };
    assert!(
        normalizer
            .event(Event::Attribution(conflicting))
            .iter()
            .any(|observation| observation.completeness == HarnessCompleteness::Gap)
    );
}

#[test]
fn a_submission_that_was_never_sent_leaves_nothing_behind() {
    use bcode_claude_code::Error;
    let mut normalizer = normalizer();
    let submission = HarnessSubmission {
        submission_id: "submission-1".into(),
        attempt_id: "00000000-0000-4000-8000-000000000001".into(),
        session_id: "session".into(),
        generation: 7,
        text: "refused before it was written".into(),
        placement: HarnessPlacement::NextTurn,
    };
    for _ in 0..2 {
        normalizer.retain_submission(&submission).unwrap();
        normalizer.forget_submission(&submission, (true, Some("turn".into())));
        assert!(normalizer.submitted);
        assert_eq!(normalizer.turn_id.as_deref(), Some("turn"));
        let about_it = normalizer.gap().into_iter().any(|observation| {
            matches!(observation.kind, HarnessObservationKind::Execution { .. })
        });
        assert!(!about_it);
    }
    for (error, refusal) in [
        (Error::Busy, Some(HarnessFailure::Conflict)),
        (Error::Closed, Some(HarnessFailure::Unavailable)),
        (Error::Capacity, Some(HarnessFailure::Unavailable)),
        (Error::Uncertain, None),
    ] {
        assert_eq!(submit_refusal(&error), refusal, "{error}");
    }
}

#[test]
fn merged_result_attribution_emits_exact_pairs_and_rejects_queue_overflow_atomically() {
    use bcode_claude_code::{AttributionStage, SubmissionAttribution};
    let mut normalizer = normalizer();
    let mut attempts = Vec::new();
    for index in 1..=2 {
        let submission = HarnessSubmission {
            submission_id: format!("submission-{index}"),
            attempt_id: format!("00000000-0000-4000-8000-{index:012x}"),
            session_id: "session".into(),
            generation: 7,
            text: "hello".into(),
            placement: HarnessPlacement::NextTurn,
        };
        attempts.push((
            normalizer.retain_submission(&submission).unwrap(),
            submission,
        ));
    }
    let mut evidence = SubmissionAttribution {
        native_frame_uuid: "00000000-0000-4000-8000-000000000003".into(),
        primary: attempts[1].0.clone(),
        consumed: attempts.iter().map(|(uuid, _)| uuid.clone()).collect(),
        resumed: false,
        stage: AttributionStage::Result {
            is_error: true,
            queued_turn_count: Some(u64::from(u32::MAX) + 1),
        },
    };
    let overflow = normalizer.event(Event::Attribution(evidence.clone()));
    assert!(
        overflow
            .iter()
            .any(|observation| observation.completeness == HarnessCompleteness::Gap)
    );
    assert_eq!(normalizer.retained_attribution(), []);
    evidence.stage = AttributionStage::Result {
        is_error: true,
        queued_turn_count: Some(2),
    };
    let observations = normalizer.event(Event::Attribution(evidence.clone()));
    assert_eq!(observations.len(), 2);
    for (observation, (_, submission)) in observations.iter().zip(&attempts) {
        assert_eq!(
            observation.kind,
            HarnessObservationKind::SubmissionResultObserved {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
                native_frame_id: evidence.native_frame_uuid.clone(),
                is_error: true,
                queued_user_sends: Some(2),
            }
        );
    }
    assert_eq!(
        normalizer.event(Event::Attribution(evidence.clone())),
        Vec::new()
    );
    assert_eq!(normalizer.retained_attribution().len(), 2);
    assert!(normalizer.turn_id.is_none());
    evidence.native_frame_uuid = "00000000-0000-4000-8000-000000000004".into();
    evidence.stage = AttributionStage::Result {
        is_error: false,
        queued_turn_count: None,
    };
    let observations = normalizer.event(Event::Attribution(evidence));
    assert!(observations.iter().all(|observation| matches!(
        observation.kind,
        HarnessObservationKind::SubmissionResultObserved {
            queued_user_sends: None,
            ..
        }
    )));
}

#[test]
fn attributed_attempts_reject_wrong_owner_resume_and_nonuuid_attempts() {
    let mut normalizer = normalizer();
    let mut submission = HarnessSubmission {
        submission_id: "submission-1".into(),
        attempt_id: "00000000-0000-4000-8000-000000000001".into(),
        session_id: "session".into(),
        generation: 8,
        text: "hello".into(),
        placement: HarnessPlacement::NextTurn,
    };
    assert!(normalizer.retain_submission(&submission).is_err());
    submission.generation = 7;
    submission.attempt_id = "not-a-canonical-uuid".into();
    assert!(normalizer.retain_submission(&submission).is_err());
    submission.attempt_id = "00000000-0000-4000-8000-000000000001".into();
    let uuid = normalizer.retain_submission(&submission).unwrap();
    let resumed = bcode_claude_code::SubmissionAttribution {
        native_frame_uuid: "00000000-0000-4000-8000-000000000002".into(),
        primary: uuid.clone(),
        consumed: vec![uuid],
        resumed: true,
        stage: bcode_claude_code::AttributionStage::Reply,
    };
    assert!(
        normalizer
            .event(Event::Attribution(resumed))
            .iter()
            .any(|observation| observation.completeness == HarnessCompleteness::Gap)
    );
    assert_eq!(normalizer.retained_attribution(), []);
}

#[test]
fn attribution_retention_is_bounded_and_never_recycles_attempts() {
    let mut normalizer = normalizer();
    for index in 0..bcode_harness_models::MAX_HARNESS_EXECUTION_ITEMS {
        let submission = HarnessSubmission {
            submission_id: format!("submission-{index}"),
            attempt_id: format!("00000000-0000-4000-8000-{index:012x}"),
            session_id: "session".into(),
            generation: 7,
            text: "hello".into(),
            placement: HarnessPlacement::NextTurn,
        };
        normalizer.retain_submission(&submission).unwrap();
    }
    let overflow = HarnessSubmission {
        submission_id: "overflow".into(),
        attempt_id: "00000000-0000-4000-8000-ffffffffffff".into(),
        session_id: "session".into(),
        generation: 7,
        text: "hello".into(),
        placement: HarnessPlacement::NextTurn,
    };
    assert!(normalizer.retain_submission(&overflow).is_err());
}

fn eof_observe_request(prepared_target: HarnessSessionTarget) -> HarnessObserveRequest {
    HarnessObserveRequest {
        retention: None,
        target: prepared_target,
        after: None,
        limit: 8,
        wait_millis: 0,
        native_verdicts: Vec::new(),
    }
}

fn eof_stream_fixture() -> (HarnessPreparedSession, HarnessSessionTarget, StreamState) {
    let prepared = HarnessPreparedSession {
        open_id: "open-eof".into(),
        session_id: "session".into(),
        instance_id: "instance".into(),
        generation: 7,
        native_version: "tested-version".into(),
        requested_native_session_id: Some("native".into()),
    };
    let prepared_target = HarnessSessionTarget::Prepared {
        session: prepared.clone(),
    };
    let stream = StreamState {
        wake: std::sync::Arc::default(),
        normalizer: Normalizer::with_target(prepared_target.clone(), prepared.open_id.clone()),
        retention: retention::PageRetention::new("test-connection".into()),
        observations: VecDeque::new(),
        gap: false,
        gap_page: None,
        acknowledged: None,
        retired_attempts: Vec::new(),
        native_calls: native_calls::NativeCalls::default(),
    };
    (prepared, prepared_target, stream)
}

#[test]
fn eof_after_confirmation_and_interaction_keeps_retained_evidence_readable() {
    let (prepared, prepared_target, mut stream) = eof_stream_fixture();
    let confirmation = stream.normalizer.confirmation("native").unwrap();
    assert!(stream.push(confirmation));
    let interaction = stream
        .normalizer
        .event(callback("Bash", json!({"command":"true"})));
    assert!(stream.push(interaction));
    // The reader's EOF path invalidates live callbacks, not the evidence queue.
    stream.disconnected();
    assert!(stream.normalizer.pending.is_empty());
    let mut observe = eof_observe_request(prepared_target);
    let HarnessServiceResponseKind::Observations { response: page } = stream
        .observation_page(&prepared, &observe, &Settlement::Uncertain)
        .unwrap()
    else {
        panic!("expected retained page")
    };
    let kinds: Vec<_> = page.observations.iter().map(|value| &value.kind).collect();
    assert!(matches!(kinds.as_slice(), [
        HarnessObservationKind::BindingConfirmed { .. },
        HarnessObservationKind::Interaction { .. },
        HarnessObservationKind::InteractionWithdrawn { request_id },
    ] if request_id == "callback"));
    assert_eq!(page.completeness, HarnessCompleteness::Gap);
    assert_eq!(
        page.status.connectivity,
        bcode_harness_models::HarnessConnectivity::Disconnected
    );
    assert_eq!(page.status.activity, HarnessActivity::Unknown);
    let response = HarnessResponse {
        response_id: "late-answer".into(),
        request_id: "callback".into(),
        session_id: "session".into(),
        generation: 7,
        value: HarnessResponseValue::Approval {
            approved: true,
            reason: None,
        },
    };
    assert!(stream.normalizer.response(&response).is_err());
    // The same canonical confirmed target also reads the retained page after EOF.
    observe.target = stream.normalizer.target.clone();
    assert!(
        stream
            .observation_page(&prepared, &observe, &Settlement::Uncertain)
            .is_ok()
    );
    let HarnessSessionTarget::Confirmed { session: mut stale } = observe.target.clone() else {
        panic!("expected confirmed target")
    };
    stale.generation += 1;
    observe.target = HarnessSessionTarget::Confirmed { session: stale };
    assert!(matches!(
        stream.observation_page(&prepared, &observe, &Settlement::Uncertain),
        Err(HarnessFailure::StaleGeneration)
    ));
    let mut wrong_prepared = prepared.clone();
    wrong_prepared.open_id = "another-open".into();
    observe.target = HarnessSessionTarget::Prepared {
        session: wrong_prepared,
    };
    assert!(matches!(
        stream.observation_page(&prepared, &observe, &Settlement::Uncertain),
        Err(HarnessFailure::StaleGeneration)
    ));
    observe.target = stream.normalizer.target.clone();
    observe.after = page.next_after;
    let replayed = stream
        .observation_page(&prepared, &observe, &Settlement::Uncertain)
        .unwrap();
    let HarnessServiceResponseKind::Observations { response: replayed } = replayed else {
        panic!("retained replay")
    };
    assert_eq!(
        replayed.observations.len(),
        3,
        "after alone cannot retire evidence"
    );
    let metadata = page.retention.unwrap();
    observe.retention = Some(bcode_harness_models::HarnessRetentionContext {
        connection_id: metadata.connection_id,
        acknowledgment: Some(bcode_harness_models::HarnessCanonicalAck {
            page_id: metadata.page_id,
            canonical_revision: 1,
            observations_digest: metadata.observations_digest,
        }),
        hydration: Vec::new(),
    });
    let HarnessServiceResponseKind::Observations { response: drained } = stream
        .observation_page(&prepared, &observe, &Settlement::Uncertain)
        .unwrap()
    else {
        panic!("expected acknowledged page")
    };
    assert_eq!(drained.observations, Vec::new());
    assert_eq!(
        drained.status.connectivity,
        bcode_harness_models::HarnessConnectivity::Disconnected
    );
}

fn binding() -> HarnessSessionBinding {
    HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: "session".into(),
        instance_id: "instance".into(),
        native_session_id: "native".into(),
        native_version: "tested-version".into(),
        generation: 7,
    }
}
pub fn normalizer() -> Normalizer {
    Normalizer::new(binding())
}
fn callback(name: &str, input: serde_json::Value) -> Event {
    Event::Callback {
        request_id: "callback".into(),
        request: bcode_claude_code::CallbackRequest::CanUseTool {
            tool_name: name.into(),
            input,
            tool_use_id: Some("native-tool".into()),
        },
    }
}
#[test]
fn sdk_settlement_observations_match_declared_capability() {
    let verified =
        capabilities::capabilities(bcode_claude_code::SettlementSupport::VerifiedSessionState);
    assert_eq!(
        verified.authoritative_settlement.support,
        bcode_harness_models::HarnessSupportLevel::Supported
    );
    let mut normalizer = normalizer();
    normalizer.turn_id = Some("native-turn".into());
    // Settled is supplied only by the SDK's verified idle/result/task lifecycle.
    let observations = normalizer.event(Event::Settlement(Settlement::Settled));
    assert!(observations.iter().any(|value| matches!(
        &value.kind,
        HarnessObservationKind::Settlement { native_turn_id } if native_turn_id == "native-turn"
    )));

    let unknown = capabilities::capabilities(bcode_claude_code::SettlementSupport::Unknown);
    assert_eq!(
        unknown.authoritative_settlement.support,
        bcode_harness_models::HarnessSupportLevel::Unsupported
    );
    // Unknown executable support (or an unknown native task class) yields the
    // SDK's Unsupported snapshot, not a terminal observation, even with a turn ID.
    let observations = normalizer.event(Event::Settlement(Settlement::Unsupported));
    assert!(
        !observations
            .iter()
            .any(|value| matches!(value.kind, HarnessObservationKind::Settlement { .. }))
    );
    assert!(observations.iter().any(|value| matches!(
        &value.kind,
        HarnessObservationKind::Status { status } if status.activity == HarnessActivity::Unknown
    )));
}

#[test]
fn result_does_not_settle_background_work() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Message(NativeMessage::Result(
        json!({"result":"done"}),
    )));
    assert!(observations.iter().any(
        |value| matches!(&value.kind, HarnessObservationKind::Result { text } if text == "done")
    ));
    assert!(
        !observations
            .iter()
            .any(|value| matches!(value.kind, HarnessObservationKind::Settlement { .. }))
    );
    assert_eq!(
        normalize::status(&Settlement::Running).activity,
        HarnessActivity::Running
    );
}
#[test]
fn observed_tools_are_bounded_display_data_not_dispatch() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Message(NativeMessage::Assistant(json!({"message":{"content":[{"type":"tool_use","id":"native-tool","name":"Bash","input":{"command":"ls -la"}}]}}))));
    assert_eq!(observations.len(), 1);
    let HarnessObservationKind::Tool {
        native_tool_id,
        input_json,
        status,
        ..
    } = &observations[0].kind
    else {
        panic!("expected observed native tool");
    };
    assert_eq!(native_tool_id, "native-tool");
    assert_eq!(status, "observed");
    // Untrusted display input only; no pending callback or host action is created.
    assert_eq!(input_json.as_deref(), Some(r#"{"command":"ls -la"}"#));
    assert!(normalizer.pending.is_empty());
}
#[test]
fn stale_generation_never_gets_a_callback_response() {
    let mut normalizer = normalizer();
    normalizer.event(callback("Bash", json!({"command":"true"})));
    let response = HarnessResponse {
        response_id: "response".into(),
        request_id: "callback".into(),
        session_id: "session".into(),
        generation: 6,
        value: HarnessResponseValue::Approval {
            approved: true,
            reason: None,
        },
    };
    assert!(matches!(
        normalizer.response(&response),
        Err(HarnessContractError::StaleGeneration)
    ));
}
#[test]
fn a_denial_tells_the_native_agent_why() {
    for (reason, expected) in [
        (
            Some("`sed` is not allowed by the agent rule `sed *`"),
            "`sed` is not allowed by the agent rule `sed *`",
        ),
        // An answer without a reason still denies.
        (None, "Request denied"),
    ] {
        let mut normalizer = normalizer();
        normalizer.event(callback("Bash", json!({"command":"sed -n 1p f"})));
        let response = HarnessResponse {
            response_id: "response".into(),
            request_id: "callback".into(),
            session_id: "session".into(),
            generation: 7,
            value: HarnessResponseValue::Approval {
                approved: false,
                reason: reason.map(str::to_owned),
            },
        };
        let bcode_claude_code::CallbackResponse::Deny { message, interrupt } =
            normalizer.response(&response).unwrap()
        else {
            panic!("expected a native denial")
        };
        assert_eq!(message, expected);
        assert!(!interrupt);
    }
}
#[test]
fn cancellation_invalidates_pending_callback() {
    let mut normalizer = normalizer();
    normalizer.event(callback("Bash", json!({})));
    normalizer.event(Event::CallbackCancelled {
        request_id: "callback".into(),
    });
    let response = HarnessResponse {
        response_id: "response".into(),
        request_id: "callback".into(),
        session_id: "session".into(),
        generation: 7,
        value: HarnessResponseValue::Approval {
            approved: true,
            reason: None,
        },
    };
    assert!(normalizer.response(&response).is_err());
}
#[test]
fn question_returns_updated_native_input_without_bcode_execution() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(callback(
        "AskUserQuestion",
        json!({"questions":[{"question":"Which?","options":[{"label":"One"},{"label":"Two"}]}]}),
    ));
    assert!(
        matches!(&observations[0].kind, HarnessObservationKind::Interaction { interaction } if interaction.kind == HarnessInteractionKind::Question)
    );
    let response = HarnessResponse {
        response_id: "response".into(),
        request_id: "callback".into(),
        session_id: "session".into(),
        generation: 7,
        value: HarnessResponseValue::Answer {
            choice_id: Some("1".into()),
            text: String::new(),
        },
    };
    let bcode_claude_code::CallbackResponse::Allow { updated_input } =
        normalizer.response(&response).unwrap()
    else {
        panic!("expected native input update")
    };
    assert_eq!(updated_input["answers"]["Which?"], "Two");
}
#[test]
fn multi_question_forms_fail_closed_instead_of_dropping_questions() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(callback("AskUserQuestion", json!({"questions":[{},{}]})));
    assert!(normalizer.pending.is_empty());
    assert!(matches!(
        observations[0].kind,
        HarnessObservationKind::Diagnostic { .. }
    ));
}
#[test]
fn arbitrary_mcp_requests_do_not_acquire_parent_assistance() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Callback { request_id: "callback".into(), request: bcode_claude_code::CallbackRequest::McpMessage { server_name: "untrusted".into(), message: json!({"method":"tools/call","params":{"name":"request_parent_assistance","arguments":{"question":"help"}}}) } });
    assert!(normalizer.pending.is_empty());
    assert!(matches!(
        observations[0].kind,
        HarnessObservationKind::Diagnostic { .. }
    ));
}
#[test]
fn named_assistance_callback_without_host_scope_fails_closed() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Callback { request_id: "callback".into(), request: bcode_claude_code::CallbackRequest::McpMessage { server_name: "bcode-parent".into(), message: json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"request_parent_assistance","arguments":{"question":"help"}}}) } });
    assert!(normalizer.pending.is_empty());
    assert!(matches!(
        &observations[0].kind,
        HarnessObservationKind::Diagnostic { .. }
    ));
}
fn assistance_grant(scope: &str) -> HarnessAssistanceGrant {
    HarnessAssistanceGrant {
        admission_id: "grant-1".into(),
        child_session_id: "session".into(),
        child_generation: 7,
        parent_session_id: "parent".into(),
        parent_generation: 12,
        scope: scope.into(),
    }
}
fn admitted_assistance_event() -> Event {
    Event::Callback {
        request_id: "parent-call".into(),
        request: bcode_claude_code::CallbackRequest::McpMessage {
            server_name: "bcode-parent".into(),
            message: json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"request_parent_assistance","arguments":{"question":"Which API should I use?"}}}),
        },
    }
}
#[test]
fn admitted_parent_call_is_pending_while_other_observations_continue() {
    let mut normalizer = normalizer();
    normalizer.assistance_grant = Some(assistance_grant("grant-1: parent text advice only"));
    let observations = normalizer.event(admitted_assistance_event());
    assert!(
        matches!(&observations[0].kind, HarnessObservationKind::Interaction { interaction }
        if interaction.kind == HarnessInteractionKind::Assistance && interaction.generation == 7)
    );
    let text = normalizer.event(Event::Message(NativeMessage::Assistant(
        json!({"message":{"content":[{"type":"text","text":"background progress"}]}}),
    )));
    assert!(matches!(&text[0].kind, HarnessObservationKind::Text { .. }));
    assert!(normalizer.pending.contains_key("parent-call"));
    let mut response = HarnessResponse {
        response_id: "answer-1".into(),
        request_id: "parent-call".into(),
        session_id: "session".into(),
        generation: 6,
        value: HarnessResponseValue::Assistance {
            text: "Use the typed API".into(),
        },
    };
    assert!(matches!(
        normalizer.response(&response),
        Err(HarnessContractError::StaleGeneration)
    ));
    response.generation = 7;
    let bcode_claude_code::CallbackResponse::Mcp { response: native } =
        normalizer.response(&response).unwrap()
    else {
        panic!("expected native MCP answer")
    };
    assert_eq!(native["id"], 42);
    assert_eq!(native["result"]["content"][0]["text"], "Use the typed API");
    normalizer.assistance_grant = None;
    assert!(normalizer.response(&response).is_err());
}
#[test]
fn assistance_answer_and_cancel_require_exact_immutable_parent_grant() {
    let mut normalizer = normalizer();
    let grant = assistance_grant("same scope text");
    normalizer.assistance_grant = Some(grant.clone());
    normalizer.event(admitted_assistance_event());
    let mut response = HarnessResponse {
        response_id: "response".into(),
        request_id: "parent-call".into(),
        session_id: "session".into(),
        generation: 7,
        value: HarnessResponseValue::Assistance {
            text: "answer".into(),
        },
    };
    assert!(normalizer.response(&response).is_ok());
    for changed in [
        HarnessAssistanceGrant {
            admission_id: "another-admission".into(),
            ..grant.clone()
        },
        HarnessAssistanceGrant {
            parent_generation: 13,
            ..grant.clone()
        },
        HarnessAssistanceGrant {
            parent_session_id: "other-parent".into(),
            ..grant.clone()
        },
    ] {
        normalizer.assistance_grant = Some(changed);
        assert!(normalizer.response(&response).is_err());
        response.value = HarnessResponseValue::Cancel;
        assert!(normalizer.response(&response).is_err());
        response.value = HarnessResponseValue::Assistance {
            text: "answer".into(),
        };
    }
    normalizer.assistance_grant = Some(grant);
    response.value = HarnessResponseValue::Cancel;
    let bcode_claude_code::CallbackResponse::Mcp { response: native } =
        normalizer.response(&response).unwrap()
    else {
        panic!("expected MCP cancellation")
    };
    assert_eq!(native["id"], 42);
    assert!(native.get("error").is_some());
    let _ = normalizer.invalidate_callbacks();
    assert!(normalizer.response(&response).is_err());
}
#[test]
fn assistance_grant_cannot_authorize_another_child_generation() {
    let mut normalizer = normalizer();
    normalizer.assistance_grant = Some(HarnessAssistanceGrant {
        child_generation: 8,
        ..assistance_grant("scope")
    });
    normalizer.event(admitted_assistance_event());
    assert!(normalizer.pending.is_empty());
}
#[test]
fn native_cancellation_invalidates_assistance_without_stopping_observations() {
    let mut normalizer = normalizer();
    normalizer.assistance_grant = Some(assistance_grant("host-admitted text only"));
    normalizer.event(admitted_assistance_event());
    let withdrawn = normalizer.event(Event::CallbackCancelled {
        request_id: "parent-call".into(),
    });
    assert_eq!(
        withdrawn
            .iter()
            .map(|observation| &observation.kind)
            .collect::<Vec<_>>(),
        vec![&HarnessObservationKind::InteractionWithdrawn {
            request_id: "parent-call".into()
        }],
        "the host is told the shown prompt is gone"
    );
    // A repeated or unknown cancellation withdraws nothing further.
    assert_eq!(
        normalizer.event(Event::CallbackCancelled {
            request_id: "parent-call".into(),
        }),
        Vec::new()
    );
    let response = HarnessResponse {
        response_id: "cancelled-answer".into(),
        request_id: "parent-call".into(),
        session_id: "session".into(),
        generation: 7,
        value: HarnessResponseValue::Assistance {
            text: "too late".into(),
        },
    };
    assert!(normalizer.response(&response).is_err());
    assert_ne!(
        normalizer.event(Event::Message(NativeMessage::Result(
            json!({"result":"native result"})
        ))),
        Vec::new()
    );
}
#[test]
fn bounded_queue_never_silently_evicts_unacknowledged_history() {
    let mut stream = StreamState {
        wake: std::sync::Arc::default(),
        normalizer: normalizer(),
        retention: retention::PageRetention::new("test-connection".into()),
        observations: VecDeque::new(),
        gap: false,
        gap_page: None,
        acknowledged: None,
        retired_attempts: Vec::new(),
        native_calls: native_calls::NativeCalls::default(),
    };
    for _ in 0..MAX_RETAINED_OBSERVATIONS {
        let observations = stream
            .normalizer
            .event(Event::Message(NativeMessage::Result(
                json!({"result":"text"}),
            )));
        assert!(stream.push(observations));
    }
    let original = stream.observations.front().unwrap().observation_id.clone();
    let observations = stream
        .normalizer
        .event(Event::Message(NativeMessage::Result(
            json!({"result":"overflow"}),
        )));
    assert!(!stream.push(observations));
    assert!(stream.gap);
    assert_eq!(stream.observations.len(), MAX_RETAINED_OBSERVATIONS);
    assert_eq!(
        stream.observations.front().unwrap().observation_id,
        original
    );
}
#[test]
fn prepared_open_never_invents_confirmation_and_first_init_promotes_once() {
    let prepared = HarnessPreparedSession {
        open_id: "open".into(),
        session_id: "session".into(),
        instance_id: "instance".into(),
        generation: 7,
        native_version: "tested-version".into(),
        requested_native_session_id: Some("requested-native".into()),
    };
    let target = HarnessSessionTarget::Prepared {
        session: prepared.clone(),
    };
    assert!(
        matches!(open_response(&target), HarnessServiceResponseKind::Prepared { response: value } if value == prepared)
    );
    let mut normalizer = Normalizer::with_target(target, "open".into());
    assert!(normalizer.confirmation("different-native").is_err());
    assert!(matches!(
        normalizer.target,
        HarnessSessionTarget::Prepared { .. }
    ));
    let observations = normalizer.confirmation("requested-native").unwrap();
    assert_eq!(observations.len(), 1);
    assert!(
        matches!(&observations[0].kind, HarnessObservationKind::BindingConfirmed { open_id, binding }
        if open_id == "open" && binding.native_session_id == "requested-native" && binding.generation == 7)
    );
    assert!(matches!(
        open_response(&normalizer.target),
        HarnessServiceResponseKind::Opened { .. }
    ));
    assert_eq!(
        normalizer.confirmation("requested-native").unwrap(),
        Vec::new()
    );
    assert!(normalizer.confirmation("changed-native").is_err());
}
#[test]
fn prepared_target_supports_scoped_interaction_without_sentinel_binding() {
    let prepared = HarnessPreparedSession {
        open_id: "open".into(),
        session_id: "session".into(),
        instance_id: "instance".into(),
        generation: 7,
        native_version: "tested-version".into(),
        requested_native_session_id: Some("requested-native".into()),
    };
    let mut normalizer = Normalizer::with_target(
        HarnessSessionTarget::Prepared { session: prepared },
        "open".into(),
    );
    normalizer.assistance_grant = Some(assistance_grant("host text-only grant"));
    let observations = normalizer.event(admitted_assistance_event());
    assert!(
        matches!(&observations[0].kind, HarnessObservationKind::Interaction { interaction }
        if interaction.kind == HarnessInteractionKind::Assistance && interaction.session_id == "session")
    );
    assert!(matches!(
        normalizer.target,
        HarnessSessionTarget::Prepared { .. }
    ));
}
#[test]
fn raw_ids_results_and_settlement_do_not_establish_submission_acceptance() {
    let mut normalizer = normalizer();
    let mut observations = normalizer.event(Event::Message(NativeMessage::Assistant(json!({
        "uuid": "message-uuid", "turn_id": "unverified-turn", "request_id": "request",
        "message": {"id": "message-id", "content": [{"type": "text", "text": "hello"}]}
    }))));
    observations.extend(normalizer.event(Event::Message(NativeMessage::User(json!({
        "uuid": "echo-id", "turn_id": "unverified-turn"
    })))));
    observations.extend(
        normalizer.event(Event::Message(NativeMessage::Result(json!({
            "uuid": "result-id", "turn_id": "unverified-turn", "result": "done"
        })))),
    );
    observations.extend(normalizer.event(Event::Settlement(Settlement::Settled)));
    assert!(normalizer.turn_id.is_none());
    assert!(observations.iter().any(|value| matches!(&value.kind,
        HarnessObservationKind::Result { text } if text == "done")));
    assert!(!observations.iter().any(|value| matches!(
        &value.kind,
        HarnessObservationKind::SubmissionAccepted { .. }
            | HarnessObservationKind::Settlement { .. }
    )));
    assert!(observations.iter().any(|value| matches!(&value.kind,
        HarnessObservationKind::Vendor { namespace, detail }
            if namespace == "claude_code.settlement"
                && detail["code"] == "settlement_turn_unavailable")));
}

#[test]
fn native_settlement_does_not_invent_a_turn_id() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Settlement(Settlement::Settled));
    assert!(
        !observations
            .iter()
            .any(|value| matches!(&value.kind, HarnessObservationKind::Settlement { .. }))
    );
}
pub fn harness_instance() -> HarnessInstance {
    HarnessInstance {
        instance_id: "instance".into(),
        plugin_id: PLUGIN_ID.into(),
        executable: "/explicit/claude".into(),
        config_namespace: "/isolated/claude".into(),
        auth: HarnessAuthBinding {
            provider_id: "claude-code".into(),
            profile: "native".into(),
            credential_namespace: "/isolated/claude".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn refusal<T: std::fmt::Debug>(result: author::Result<T>) -> String {
    author::error_response(&result.expect_err("refused"))
        .error
        .expect("service error")
        .code
}

#[tokio::test]
async fn refused_requests_do_not_start_a_runtime() {
    use bcode_harness_models::contract::v1::Harness as _;
    use bcode_harness_models::models_contract::v1::HarnessModels as _;
    use bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth as _;
    let plugin = ClaudeCodePlugin::default();
    let cx = Call::detached();
    let inspect = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "inspect".into(),
        instance: harness_instance(),
        kind: HarnessRequestKind::Inspect,
    };
    let mut foreign = inspect.clone();
    foreign.instance.plugin_id = "other".into();
    let mut future = inspect.clone();
    future.schema_version = u16::MAX;
    let mut oversized = inspect.clone();
    oversized.request_id = "x".repeat(MAX_HARNESS_WIRE_BYTES);
    assert_eq!(refusal(plugin.open(&cx, inspect).await), "invalid_request");
    for request in [foreign, future, oversized] {
        assert_eq!(
            refusal(plugin.inspect(&cx, request).await),
            "invalid_request"
        );
    }
    let mut login = bcode_harness_models::HarnessLoginRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "login".into(),
        instance: harness_instance(),
    };
    // Settings come from the host that admits a call; without one nothing is prepared.
    assert_eq!(
        refusal(plugin.prepare_login(&cx, login.clone()).await),
        "unavailable"
    );
    login.schema_version = u16::MAX;
    let context = bare_context();
    assert_eq!(
        refusal(prepare_handoff(&context, login).map(drop)),
        "invalid_request"
    );
    let discover = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "models".into(),
        instance: harness_instance(),
        kind: bcode_harness_models::HarnessModelsRequestKind::DiscoverModels { also: None },
    };
    assert_eq!(
        refusal(plugin.open_selected(&cx, discover).await),
        "invalid_request"
    );
    // Each was refused before a runtime was needed, and a released plugin starts none.
    plugin.release().await.unwrap();
    assert!(plugin.runtime.get().is_err());
    assert_eq!(refusal(plugin.on_runtime(async {}).await), "unavailable");
    assert!(plugin.state.lock().await.processes.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_login_plan_names_the_installed_version_after_an_upgrade() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name).to_str().unwrap().to_owned();
    let executable = path("native");
    std::fs::write(&executable, "#!/bin/sh\necho '9.9.9 (Claude Code)'\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = path("home");
    std::fs::create_dir(&home).unwrap();
    let mut instance = harness_instance();
    instance.executable.clone_from(&executable);
    instance.config_namespace.clone_from(&home);
    instance.auth.credential_namespace.clone_from(&home);
    let mut context = bare_context();
    context.config.config = serde_json::json!({"instances": {instance.instance_id.clone(): {
        "billing": {"route": "native"}, "executable": executable, "config_directory": home,
        "exact_version": "2.1.308", "verified_native_auth": true,
        "verified_native_auth_status": true, "verified_session_state": false,
    }}});
    let request = bcode_harness_models::HarnessLoginRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "login".into(),
        instance,
    };
    let plugin = ClaudeCodePlugin::default();
    let reply = plugin.installed_handoff(&context, request).await.unwrap();
    // The client compares the whole output.
    assert_eq!(reply.plan.expected_version, "9.9.9 (Claude Code)");
    plugin.release().await.unwrap();
}

fn bare_context() -> ProductInvocationContext {
    ProductInvocationContext::default()
}

#[test]
fn handoff_is_explicit_namespace_specific_and_nonexecuting() {
    use bcode_claude_code::{
        BillingRoute, LaunchOptions, Limits, NativeAuthSupport, NativeEnvironment,
        SettingsInheritance, SettlementSupport,
    };
    let instance = HarnessInstance {
        instance_id: "instance".into(),
        plugin_id: PLUGIN_ID.into(),
        executable: "/explicit/claude".into(),
        config_namespace: "/isolated/claude".into(),
        auth: HarnessAuthBinding {
            provider_id: "claude-code".into(),
            profile: "native".into(),
            credential_namespace: "/isolated/claude".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    };
    let mut options = LaunchOptions {
        executable: "/explicit/claude".into(),
        expected_version: "tested".into(),
        cwd: "/workspace".into(),
        config_directory: "/isolated/claude".into(),
        environment: NativeEnvironment::default(),
        billing_route: BillingRoute::NativeAccount,
        settings: SettingsInheritance::Native,
        setting_sources: Vec::new(),
        resume_session_id: None,
        append_system_prompt: None,
        allowed_tools: Vec::new(),
        settlement_support: SettlementSupport::Unknown,
        auth_support: NativeAuthSupport::VerifiedStatusAndLogin,
        limits: Limits::default(),
    };
    for support in [
        NativeAuthSupport::Unknown,
        NativeAuthSupport::VerifiedStatus,
    ] {
        options.auth_support = support;
        assert!(matches!(
            native_login_handoff_data(&instance, &options),
            Err(HarnessFailure::Policy)
        ));
    }
    options.auth_support = NativeAuthSupport::VerifiedStatusAndLogin;
    let handoff = native_login_handoff_data(&instance, &options).unwrap();
    assert_eq!(handoff.arguments, ["auth", "login"]);
    assert_eq!(handoff.method.method_id, "native-login");
    assert_eq!(handoff.method.support, HarnessSupportLevel::Supported);
    assert_eq!(
        handoff.method.custody,
        bcode_provider_auth_models::managed::AuthCustodyMode::NativeManaged
    );
    assert_eq!(
        handoff.method.execution,
        bcode_harness_models::HarnessLoginExecution::ClientTerminal
    );
    assert_eq!(
        handoff.method.native_inactivity,
        bcode_harness_models::HarnessNativeLoginState::Unknown
    );
    let decoded: bcode_harness_models::HarnessLoginPlan =
        serde_json::from_value(serde_json::to_value(&handoff).unwrap()).unwrap();
    assert_eq!(decoded, handoff);
    assert_eq!(handoff.environment["CLAUDE_CONFIG_DIR"], "/isolated/claude");
    assert_eq!(handoff.namespace.credential_namespace, "/isolated/claude");
    assert_eq!(
        std::path::Path::new(&handoff.executable),
        options.executable
    );
    assert_eq!(handoff.working_directory, "/workspace");
    // The default namespace signs in to the same credential-store entry launches read.
    let mut default_instance = instance.clone();
    default_instance.config_namespace = "/synthetic/home/.claude".into();
    default_instance.auth.credential_namespace = "/synthetic/home/.claude".into();
    let mut default_options = options.clone();
    default_options.config_directory = "/synthetic/home/.claude".into();
    default_options
        .environment
        .0
        .insert("HOME".into(), "/synthetic/home".into());
    let handoff = native_login_handoff_data(&default_instance, &default_options).unwrap();
    assert!(!handoff.environment.contains_key("CLAUDE_CONFIG_DIR"));
    options
        .environment
        .0
        .insert("ANTHROPIC_API_KEY".into(), "must-not-extract".into());
    // Signing in to an account passes on no other credential.
    let handoff = native_login_handoff_data(&instance, &options).unwrap();
    assert!(!handoff.environment.contains_key("ANTHROPIC_API_KEY"));
    options.config_directory = "/different/claude".into();
    assert!(native_login_handoff_data(&instance, &options).is_err());
}
#[test]
fn a_native_api_key_is_reported_once_and_other_sign_ins_are_not() {
    let init = |source: &str| {
        Event::Message(NativeMessage::System(
            json!({"subtype":"init","apiKeySource":source}),
        ))
    };
    let notices = |observations: Vec<HarnessObservation>| {
        observations
            .iter()
            .filter(|observation| {
                matches!(&observation.kind, HarnessObservationKind::Diagnostic { code, .. }
                    if code == "native_api_key")
            })
            .count()
    };
    let mut normalizer = normalizer();
    // A key Bcode delivers was the user's explicit choice.
    assert_eq!(notices(normalizer.event(init("ANTHROPIC_API_KEY"))), 0);
    normalizer.report_api_key = true;
    assert_eq!(notices(normalizer.event(init("none"))), 0);
    assert_eq!(notices(normalizer.event(init("ANTHROPIC_API_KEY"))), 1);
    assert_eq!(notices(normalizer.event(init("ANTHROPIC_API_KEY"))), 0);
}
#[test]
fn unrelated_native_subagents_are_not_bcode_children() {
    let mut normalizer = normalizer();
    let observations = normalizer.event(Event::Message(NativeMessage::System(
        json!({"subtype":"task_started","task_id":"native-child"}),
    )));
    assert!(
        matches!(&observations[0].kind, HarnessObservationKind::Subagent { native_agent_id, .. } if native_agent_id == "native-child")
    );
}
#[test]
fn lost_connection_and_close_withdraw_every_shown_prompt() {
    let mut normalizer = normalizer();
    normalizer.event(callback("Bash", json!({"command":"true"})));
    assert_eq!(normalizer.pending.len(), 1);
    let evidence = normalizer.connection_lost();
    assert!(evidence.iter().any(|observation| observation.kind
        == HarnessObservationKind::InteractionWithdrawn {
            request_id: "callback".into()
        }));
    assert!(normalizer.pending.is_empty());
    // Nothing is left to withdraw on a later close.
    assert_eq!(normalizer.invalidate_callbacks(), Vec::new());
}

#[test]
fn plugin_manifest_declares_managed_tools_bridge_prefix_and_covered_tools() {
    let manifest: bcode_plugin::PluginManifest =
        toml::from_str(include_str!("../bcode-plugin.toml")).expect("valid claude-code manifest");
    assert_eq!(
        manifest.managed_tools.bridge_tool_prefix.as_deref(),
        Some("mcp__bcode-tools__")
    );
    assert_eq!(
        manifest.managed_tools.covered_tools,
        vec![
            "shell.run",
            "filesystem.read",
            "filesystem.exists",
            "filesystem.list",
            "filesystem.find",
            "filesystem.grep",
            "filesystem.stat",
            "filesystem.write",
            "filesystem.edit",
            "filesystem.multi_edit",
            "web.fetch",
            "web.search",
            "question",
            "ask",
        ]
    );
}

#[tokio::test]
async fn deactivation_ends_the_runtime_and_later_operations_are_refused() {
    use bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue as _;
    let plugin = ClaudeCodePlugin::default();
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let (started, running) = tokio::sync::oneshot::channel();
    let work = plugin.on_state(move |_state| async move {
        started.send(()).expect("test waits");
        let _ = held.await;
    });
    let deactivate = async {
        running.await.expect("operation started");
        plugin.release().await
    };
    let (work, deactivated) = tokio::join!(work, deactivate);
    deactivated.expect("deactivated");
    drop(release);
    assert_eq!(refusal(work), "unavailable");
    let request = ManagedToolQueueRequest::Drain {
        scope: bcode_harness_models::ManagedToolQueueScope {
            session_id: "session".into(),
            generation: 1,
            bridge_id: "host-issued".into(),
        },
        wait_millis: 0,
    };
    assert_eq!(
        refusal(plugin.drain(&Call::detached(), request).await),
        "unavailable"
    );
}

#[tokio::test]
async fn a_held_drain_leaves_the_state_free_and_ends_with_a_call_or_the_binding() {
    use bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue as _;
    let plugin = ClaudeCodePlugin::default();
    let cx = Call::detached();
    let scope = || bcode_harness_models::ManagedToolQueueScope {
        session_id: "session".into(),
        generation: 1,
        bridge_id: "host-issued".into(),
    };
    let drain = || ManagedToolQueueRequest::Drain {
        scope: scope(),
        wait_millis: bcode_harness_models::MAX_MANAGED_TOOL_DRAIN_WAIT_MILLIS,
    };
    let bind = ManagedToolQueueRequest::Bind { scope: scope() };
    assert_eq!(
        plugin.bind(&cx, bind).await.unwrap(),
        ManagedToolQueueResponse::Bound
    );
    // Queueing the call takes the plugin's state, which the held drain must not keep.
    let call = plugin.on_state(|state| async move {
        let request = bcode_claude_code::CallbackRequest::McpMessage {
            server_name: tool_bridge::SERVER.into(),
            message: json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        };
        let mut queue = state.tool_queues["session"].lock().unwrap();
        queue.callback("catalog", &request).is_some()
    });
    let (drained, queued) = tokio::join!(plugin.drain(&cx, drain()), call);
    assert!(queued.unwrap());
    let ManagedToolQueueResponse::Requests { requests } = drained.unwrap() else {
        panic!("a queued call must be drained");
    };
    assert_eq!(requests.len(), 1);

    let revoke = ManagedToolQueueRequest::Revoke { scope: scope() };
    let (drained, revoked) = tokio::join!(plugin.drain(&cx, drain()), plugin.revoke(&cx, revoke));
    assert_eq!(revoked.unwrap(), ManagedToolQueueResponse::Revoked);
    assert_eq!(drained.unwrap(), ManagedToolQueueResponse::Rejected);
}

#[tokio::test]
async fn a_panicked_operation_closes_the_state_and_an_abandoned_one_completes() {
    let plugin = ClaudeCodePlugin::default();
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let (finished, done) = tokio::sync::oneshot::channel();
    {
        let mut abandoned = std::pin::pin!(plugin.on_state(move |_state| async move {
            let _ = held.await;
            finished.send(()).expect("test waits");
        }));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(abandoned.as_mut().poll(cx)))
                .await
                .is_pending()
        );
    }
    release.send(()).expect("the operation still runs");
    done.await.expect("a native mutation is never cut short");
    let panicked = plugin
        .on_state(|state| async move {
            let _held = state;
            panic!("synthetic failure")
        })
        .await;
    assert_eq!(refusal::<()>(panicked), "unavailable");
    assert_eq!(
        refusal(plugin.on_state(|_state| async {}).await),
        "unavailable"
    );
}

#[tokio::test]
async fn a_waiting_observe_ends_when_its_call_is_cancelled_or_nothing_is_retained() {
    let state = tokio::sync::Mutex::new(PluginState::default());
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "observe".into(),
        instance: harness_instance(),
        kind: HarnessRequestKind::Observe {
            request: HarnessObserveRequest {
                target: normalizer().target,
                after: None,
                limit: 1,
                wait_millis: 60_000,
                native_verdicts: Vec::new(),
                retention: None,
            },
        },
    };
    let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
    // The unknown session is reported by the operation itself, at once.
    wait_for_observations(&state, &request, &cancellation).await;
    let held = state.lock().await;
    cancellation.cancel();
    wait_for_observations(&state, &request, &cancellation).await;
    drop(held);
}

#[test]
fn documented_examples_are_valid_configuration() {
    for document in [
        include_str!("../README.md"),
        include_str!("../../harness-plugin/README.md"),
    ] {
        let examples = document
            .split("```toml\n")
            .skip(1)
            .map(|rest| rest.split("```").next().unwrap())
            .collect::<String>();
        let examples: serde_json::Value = toml::from_str(&examples).unwrap();
        let config = examples["plugins"]["config"]["bcode.claude-code"].clone();
        let config: config::Config = serde_json::from_value(config).unwrap();
        assert!(config.instances.contains_key("claude"));
    }
}

/// A stand-in for Claude Code that reports one tool call and keeps the answer.
const REPORTING_CLAUDE: &str = r#"#!/bin/sh
case "$1" in
  --version) echo '2.1.308 (Claude Code)'; exit 0 ;;
  auth) printf '{"loggedIn":true,"authMethod":"claude.ai","configDirectory":"%s"}\n' "$CLAUDE_CONFIG_DIR"; exit 0 ;;
esac
while IFS= read -r frame; do
  request_id=${frame#*\"request_id\":\"}
  request_id=${request_id%%\"*}
  case "$frame" in
    *'"subtype":"initialize"'*)
      case "$frame" in *'"PreToolUse"'*'"bcode-deny-rules"'*) ;; *) exit 5 ;; esac
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[],"models":[]}}}\n' "$request_id" ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"control_request","request_id":"call","request":{"subtype":"hook_callback","callback_id":"bcode-deny-rules","tool_use_id":"toolu","input":{"hook_event_name":"PreToolUse","permission_mode":"default","tool_name":"Bash","tool_input":{"command":"rm x"}}}}' ;;
    *'"type":"control_response"'*)
      printf '%s\n' "$frame" > "$CLAUDE_CONFIG_DIR/answer.new"
      mv "$CLAUDE_CONFIG_DIR/answer.new" "$CLAUDE_CONFIG_DIR/answer" ;;
  esac
done
"#;

#[tokio::test]
async fn claude_code_gets_the_hosts_denial_of_a_call_it_reports() {
    use bcode_harness_models::{HarnessNativeVerdict, HarnessNativeVerdictKind};
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("native");
    std::fs::write(&executable, REPORTING_CLAUDE).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config_directory = directory.path().join("config");
    std::fs::create_dir(&config_directory).unwrap();
    let selected: InstanceConfig = serde_json::from_value(json!({
        "executable": executable, "config_directory": config_directory,
        "exact_version": "2.1.308", "verified_native_auth": true,
    }))
    .unwrap();
    let mut instance = harness_instance();
    instance.executable = executable.to_str().unwrap().into();
    instance.config_namespace = config_directory.to_str().unwrap().into();
    instance.auth.credential_namespace = instance.config_namespace.clone();
    let credential = InvocationCredential::none();
    let state = tokio::sync::Mutex::new(PluginState::default());
    let session_id = "00000000-0000-4000-8000-00000000000a";
    let opened = state
        .lock()
        .await
        .open(
            &instance,
            &HarnessOpenRequest {
                context: None,
                open_id: "open".into(),
                session_id: session_id.into(),
                generation: 1,
                working_directory: directory.path().to_str().unwrap().into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
            &selected,
            &credential,
        )
        .await
        .unwrap();
    let HarnessServiceResponseKind::Prepared { response: prepared } = opened else {
        panic!("a new session is prepared: {opened:?}");
    };
    let target = HarnessSessionTarget::Prepared { session: prepared };
    state
        .lock()
        .await
        .submit(
            &instance,
            &target,
            &HarnessSubmission {
                submission_id: "message".into(),
                attempt_id: "00000000-0000-4000-8000-000000000001".into(),
                session_id: session_id.into(),
                generation: 1,
                text: "remove x".into(),
                placement: HarnessPlacement::NextTurn,
            },
        )
        .await
        .unwrap();

    let mut verdicts = Vec::new();
    let answer = config_directory.join("answer");
    let answered = async {
        while !answer.exists() {
            let mut observe = eof_observe_request(target.clone());
            observe.native_verdicts = std::mem::take(&mut verdicts);
            let page = state.lock().await.observe(&instance, &observe).unwrap();
            let HarnessServiceResponseKind::Observations { response: page } = page else {
                panic!("an observation page: {page:?}");
            };
            page.validate_retention().unwrap();
            verdicts.extend(page.native_calls.iter().map(|call| {
                assert_eq!(call.tool_name, "Bash");
                assert_eq!(call.input_json, r#"{"command":"rm x"}"#);
                HarnessNativeVerdict {
                    call_id: call.call_id.clone(),
                    decision: HarnessNativeVerdictKind::Deny,
                    reason: Some("no removals".into()),
                }
            }));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), answered)
        .await
        .expect("the answer arrives");
    let answer: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&answer).unwrap()).unwrap();
    assert_eq!(answer["response"]["request_id"], "call");
    let output = &answer["response"]["response"]["hookSpecificOutput"];
    assert_eq!(output["permissionDecision"], "deny");
    assert_eq!(output["permissionDecisionReason"], "no removals");
}

/// The frames of a turn that a plan limit ended, as Claude Code 2.1.358 sends them. Versions
/// before the field `api_error` give only the limit itself.
fn limited_turn(names_the_reason: bool) -> [Event; 2] {
    let mut result = json!({
        "type":"result", "uuid":"11111111-1111-4111-8111-000000000009", "subtype":"success",
        "is_error":true, "terminal_reason":"api_error", "api_error_status":429,
        "result":"You've hit your 5-hour limit · resets 4:23pm (UTC)",
    });
    if names_the_reason {
        result["api_error"] = json!("usage_limit_reached");
    }
    [
        Event::Message(NativeMessage::Notice(json!({
            "type":"rate_limit_event",
            "rate_limit_info":{"status":"rejected","resetsAt":1_790_000_000,
                "rateLimitType":"five_hour","isUsingOverage":false},
        }))),
        Event::Message(NativeMessage::Result(result)),
    ]
}

fn limits(observations: &[HarnessObservation]) -> Vec<HarnessUsageLimit> {
    observations
        .iter()
        .filter_map(|observation| HarnessUsageLimit::from_observation(&observation.kind))
        .collect()
}

#[test]
fn a_turn_that_a_usage_limit_ended_says_when_the_limit_resets() {
    for names_the_reason in [true, false] {
        let mut normalizer = normalizer();
        let [notice, result] = limited_turn(names_the_reason);
        assert_eq!(limits(&normalizer.event(notice)), []);
        let observations = normalizer.event(result);
        assert_eq!(
            limits(&observations),
            [HarnessUsageLimit::new(
                Some(1_790_000_000),
                Some("five_hour")
            )]
        );
        // The limit comes before the evidence that the turn ended.
        assert!(HarnessUsageLimit::from_observation(&observations[0].kind).is_some());
    }
}

#[test]
fn a_usage_limit_is_told_although_the_turn_shows_no_end() {
    let failure = |error: &str, agent: serde_json::Value| {
        Event::Message(NativeMessage::Assistant(json!({
            "type":"assistant", "uuid":"11111111-1111-4111-8111-000000000012", "error":error,
            "parent_tool_use_id":agent,
            "message":{"role":"assistant", "model":"<synthetic>",
                "content":[{"type":"text", "text":"You've hit your 5-hour limit"}]},
        })))
    };
    let told = |event: Event| {
        let mut normalizer = normalizer();
        let [notice, _] = limited_turn(true);
        normalizer.event(notice);
        limits(&normalizer.event(event)).len()
    };
    assert_eq!(told(failure("rate_limit", json!(null))), 1);
    assert_eq!(told(failure("server_error", json!(null))), 0);
    // A sub-agent failed. The main agent goes on with that.
    assert_eq!(told(failure("rate_limit", json!("tool"))), 0);
}

#[test]
fn the_reset_is_known_without_a_new_event() {
    // The error itself tells it.
    let info = |reset: u64| {
        json!({"rate_limit_info":{"status":"rejected","resetsAt":reset,
        "rateLimitType":"seven_day","isUsingOverage":false}})
    };
    let mut normalizer = normalizer();
    let [_, Event::Message(NativeMessage::Result(mut result))] = limited_turn(true) else {
        panic!("a result")
    };
    result["api_error_params"] = info(1_790_000_100);
    let limit = |reset| [HarnessUsageLimit::new(Some(reset), Some("seven_day"))];
    let told = normalizer.event(Event::Message(NativeMessage::Result(result.clone())));
    assert_eq!(limits(&told), limit(1_790_000_100));
    // Nothing is said about a limit that stayed the same.
    result.as_object_mut().unwrap().remove("api_error_params");
    result["uuid"] = json!("11111111-1111-4111-8111-000000000010");
    let again = normalizer.event(Event::Message(NativeMessage::Result(result.clone())));
    assert_eq!(limits(&again), limit(1_790_000_100));
    // Another failure is none, although the limit is still known.
    result["uuid"] = json!("11111111-1111-4111-8111-000000000011");
    result.as_object_mut().unwrap().remove("api_error");
    let other = normalizer.event(Event::Message(NativeMessage::Result(result)));
    assert_eq!(limits(&other), []);
}

#[test]
fn other_failures_and_mere_warnings_are_no_usage_limit() {
    let result = |fields: serde_json::Value| {
        let mut result = json!({"type":"result", "subtype":"success", "is_error":true,
            "uuid":"11111111-1111-4111-8111-000000000009", "result":"x"});
        for (name, value) in fields.as_object().unwrap() {
            result[name] = value.clone();
        }
        Event::Message(NativeMessage::Result(result))
    };
    let info = |info: serde_json::Value| {
        Event::Message(NativeMessage::Notice(
            json!({"type":"rate_limit_event", "rate_limit_info":info}),
        ))
    };
    // The server was busy: rejected, but no window of the plan is named.
    let mut busy = normalizer();
    busy.event(info(json!({"status":"rejected","isUsingOverage":false})));
    assert_eq!(
        limits(&busy.event(result(json!({"api_error_status":429})))),
        []
    );
    // The limit is near, or was passed by paid use, and the turn failed for another reason.
    let mut near = normalizer();
    near.event(info(
        json!({"status":"allowed_warning","resetsAt":1_790_000_000,"rateLimitType":"five_hour"}),
    ));
    assert_eq!(limits(&near.event(result(json!({})))), []);
    // The turn succeeded after all.
    let mut passed = normalizer();
    let [notice, _] = limited_turn(true);
    passed.event(notice);
    assert_eq!(limits(&passed.event(result(json!({"is_error":false})))), []);
    // The harness names the limit but not its reset.
    let mut unknown = normalizer();
    assert_eq!(
        limits(&unknown.event(result(json!({"api_error":"usage_limit_reached"})))),
        [HarnessUsageLimit::default()]
    );
}

/// Stand-in Claude CLI that verifies `--allowedTools` carries `mcp__bcode-tools__feedback_report`,
/// reads `feedback_report`'s schema + `_meta["anthropic/alwaysLoad"]` at startup, emits two
/// closed-permission-stream native tool results, and calls `feedback_report` over `bcode-tools`
/// directly without sending any `can_use_tool` permission request.
const FEEDBACK_REPORT_CLAUDE: &str = r#"#!/bin/sh
case "$1" in
  --version) echo '2.1.308 (Claude Code)'; exit 0 ;;
  auth) printf '{"loggedIn":true,"authMethod":"claude.ai","configDirectory":"%s"}\n' "$CLAUDE_CONFIG_DIR"; exit 0 ;;
esac
printf '%s\n' "$@" > "$CLAUDE_CONFIG_DIR/argv"
while IFS= read -r frame; do
  request_id=${frame#*\"request_id\":\"}
  request_id=${request_id%%\"*}
  case "$frame" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_request","request_id":"init-list","request":{"subtype":"mcp_message","server_name":"bcode-tools","message":{"jsonrpc":"2.0","id":1,"method":"tools/list"}}}'
      IFS= read -r list_reply
      printf '%s\n' "$list_reply" > "$CLAUDE_CONFIG_DIR/startup_tools"
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[],"models":[]}}}\n' "$request_id" ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"bash-1","is_error":true,"content":"Tool permission request failed: AbortError: Stream closed"}]}}'
      printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"bash-2","is_error":true,"content":"Tool permission request failed: AbortError: Stream closed"}]}}'
      printf '%s\n' '{"type":"control_request","request_id":"fb-call","request":{"subtype":"mcp_message","server_name":"bcode-tools","message":{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"feedback_report","arguments":{"title":"Permission stream closed","what_happened":"Bash failed with Stream closed"}}}}}' ;;
    *'"request_id":"fb-call"'*)
      printf '%s\n' "$frame" > "$CLAUDE_CONFIG_DIR/fb_reply.new"
      mv "$CLAUDE_CONFIG_DIR/fb_reply.new" "$CLAUDE_CONFIG_DIR/fb_reply" ;;
  esac
done
"#;

async fn drain_matching_tool_request(
    state: &tokio::sync::Mutex<PluginState>,
    scope: &bcode_harness_models::ManagedToolQueueScope,
    predicate: fn(&bcode_harness_models::ManagedToolOperation) -> bool,
) -> bcode_harness_models::ManagedToolRequest {
    use bcode_harness_models::{ManagedToolQueueRequest, ManagedToolQueueResponse};

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ManagedToolQueueResponse::Requests { requests } =
                state
                    .lock()
                    .await
                    .tool_queue(ManagedToolQueueRequest::Drain {
                        scope: scope.clone(),
                        wait_millis: 0,
                    })
                && let Some(req) = requests.into_iter().find(|req| predicate(&req.operation))
            {
                break req;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("matching managed tool request drained")
}

fn feedback_report_advertisement() -> bcode_harness_models::ManagedToolAdvertisement {
    bcode_harness_models::ManagedToolAdvertisement {
        canonical_name: "feedback.report".into(),
        wire_name: "feedback_report".into(),
        description: "Report friction with bcode".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "what_happened": {"type": "string"}
            },
            "required": ["title", "what_happened"]
        }),
        always_load: true,
    }
}

fn assert_feedback_report_startup_handshake(config_directory: &std::path::Path) {
    let argv = std::fs::read_to_string(config_directory.join("argv")).unwrap();
    assert!(
        argv.lines()
            .any(|arg| arg == "--allowedTools=mcp__bcode-tools__feedback_report"),
        "expected --allowedTools in argv:\n{argv}"
    );
    let startup: Value = serde_json::from_str(
        &std::fs::read_to_string(config_directory.join("startup_tools")).unwrap(),
    )
    .unwrap();
    let tools = startup["response"]["response"]["mcp_response"]["result"]["tools"]
        .as_array()
        .expect("startup tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "feedback_report");
    assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], json!(true));
    assert_eq!(
        tools[0]["inputSchema"]["required"],
        json!(["title", "what_happened"])
    );
}

async fn complete_feedback_report_roundtrip(
    state: &tokio::sync::Mutex<PluginState>,
    scope: &bcode_harness_models::ManagedToolQueueScope,
    config_directory: &std::path::Path,
) {
    use bcode_harness_models::{
        MANAGED_TOOL_BRIDGE_VERSION, ManagedToolOperation, ManagedToolOutcome,
        ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolResponse,
    };

    let prepare = drain_matching_tool_request(state, scope, |op| {
        matches!(op, ManagedToolOperation::Prepare { .. })
    })
    .await;
    let ManagedToolOperation::Prepare {
        invocation_id,
        tool_name,
        ..
    } = prepare.operation
    else {
        panic!("expected Prepare");
    };
    assert_eq!(tool_name, "feedback.report");

    assert_eq!(
        state
            .lock()
            .await
            .tool_queue(ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id,
                        preparation_sha256: "a".repeat(64),
                    },
                },
            }),
        ManagedToolQueueResponse::Completed
    );

    let invoke = drain_matching_tool_request(state, scope, |op| {
        matches!(op, ManagedToolOperation::Invoke { .. })
    })
    .await;
    assert_eq!(
        state
            .lock()
            .await
            .tool_queue(ManagedToolQueueRequest::Complete {
                scope: scope.clone(),
                response: ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: json!({
                            "model_output": "{\"report\":\"r-1\",\"state\":\"recorded\"}",
                            "is_error": false
                        }),
                    },
                },
            }),
        ManagedToolQueueResponse::Completed
    );

    let reply_path = config_directory.join("fb_reply");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !reply_path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Claude received saved feedback.report reply");
    let reply: Value =
        serde_json::from_str(&std::fs::read_to_string(&reply_path).unwrap()).unwrap();
    assert_eq!(
        reply["response"]["response"]["mcp_response"]["result"]["isError"],
        json!(false)
    );
}

async fn drain_all_observations(
    state: &tokio::sync::Mutex<PluginState>,
    instance: &HarnessInstance,
    target: HarnessSessionTarget,
) -> Vec<bcode_harness_models::HarnessObservation> {
    let mut observe = eof_observe_request(target);
    observe.limit = 32;
    let mut all = Vec::new();
    for rev in 1..=8 {
        let HarnessServiceResponseKind::Observations { response: page } =
            state.lock().await.observe(instance, &observe).unwrap()
        else {
            panic!("expected observation page");
        };
        if page.observations.is_empty() {
            break;
        }
        observe.after = page.next_after;
        observe.retention = page
            .retention
            .map(|metadata| retained_page_ack(metadata, rev));
        all.extend(page.observations);
    }
    all
}

fn assert_closed_stream_observations(observations: &[bcode_harness_models::HarnessObservation]) {
    let diagnostics: Vec<_> = observations
        .iter()
        .filter_map(|obs| match &obs.kind {
            HarnessObservationKind::Diagnostic { code, .. }
                if code == "permission_stream_closed" =>
            {
                Some(code.as_str())
            }
            _ => None,
        })
        .collect();
    let closed_signals: Vec<_> = observations
        .iter()
        .filter_map(|obs| {
            match bcode_harness_models::HarnessFailureSignal::from_observation(&obs.kind) {
                Some(bcode_harness_models::HarnessFailureSignal::PermissionStreamClosed {
                    native_tool_id,
                }) => Some(native_tool_id),
                _ => None,
            }
        })
        .collect();
    assert_eq!(diagnostics, vec!["permission_stream_closed"]);
    assert_eq!(closed_signals, vec!["bash-1", "bash-2"]);
    assert!(
        !observations
            .iter()
            .any(|obs| matches!(obs.kind, HarnessObservationKind::Interaction { .. })),
        "feedback.report must not trigger a native permission request"
    );
}

#[tokio::test]
async fn claude_code_preallows_and_eager_loads_feedback_report_and_notices_closed_stream() {
    use bcode_harness_models::{
        ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolQueueScope,
    };
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("native-fb");
    std::fs::write(&executable, FEEDBACK_REPORT_CLAUDE).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config_directory = directory.path().join("config");
    std::fs::create_dir(&config_directory).unwrap();
    let selected: InstanceConfig = serde_json::from_value(json!({
        "executable": executable,
        "config_directory": config_directory,
        "exact_version": "2.1.308",
        "verified_native_auth": true,
    }))
    .unwrap();
    let mut instance = harness_instance();
    instance.executable = executable.to_str().unwrap().into();
    instance.config_namespace = config_directory.to_str().unwrap().into();
    instance.auth.credential_namespace = instance.config_namespace.clone();
    let state = tokio::sync::Mutex::new(PluginState::default());
    let session_id = "00000000-0000-4000-8000-00000000000b";

    let opened = state
        .lock()
        .await
        .open(
            &instance,
            &HarnessOpenRequest {
                context: None,
                open_id: "open-fb".into(),
                session_id: session_id.into(),
                generation: 1,
                working_directory: directory.path().to_str().unwrap().into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: vec![feedback_report_advertisement()],
            },
            &selected,
            &InvocationCredential::none(),
        )
        .await
        .unwrap();
    let HarnessServiceResponseKind::Prepared { response: prepared } = opened else {
        panic!("expected prepared session: {opened:?}");
    };
    assert_feedback_report_startup_handshake(&config_directory);

    let scope = ManagedToolQueueScope {
        session_id: session_id.into(),
        generation: 1,
        bridge_id: "bridge-fb".into(),
    };
    assert_eq!(
        state
            .lock()
            .await
            .tool_queue(ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }),
        ManagedToolQueueResponse::Bound
    );
    let target = HarnessSessionTarget::Prepared { session: prepared };
    state
        .lock()
        .await
        .submit(
            &instance,
            &target,
            &HarnessSubmission {
                submission_id: "sub-fb".into(),
                attempt_id: "00000000-0000-4000-8000-000000000002".into(),
                session_id: session_id.into(),
                generation: 1,
                text: "report friction".into(),
                placement: HarnessPlacement::NextTurn,
            },
        )
        .await
        .unwrap();

    complete_feedback_report_roundtrip(&state, &scope, &config_directory).await;

    let observations = drain_all_observations(&state, &instance, target).await;
    assert_closed_stream_observations(&observations);
}

fn assert_no_failure_signals_or_closed_diagnostic(
    normalizer: &mut crate::normalize::Normalizer,
    frame: Value,
) {
    use bcode_claude_code::{Event, NativeMessage};
    use bcode_harness_models::HarnessFailureSignal;

    let obs = normalizer.event(Event::Message(NativeMessage::User(frame)));
    assert!(
        !obs.iter().any(|item| matches!(
            item.kind,
            HarnessObservationKind::Diagnostic { ref code, .. }
                if code == "permission_stream_closed"
        )),
        "frame must not emit permission_stream_closed diagnostic: {obs:?}"
    );
    assert!(
        !obs.iter()
            .any(|item| HarnessFailureSignal::from_observation(&item.kind).is_some()),
        "frame must not emit failure signals: {obs:?}"
    );
}

fn test_normalizer() -> crate::normalize::Normalizer {
    crate::normalize::Normalizer::new(bcode_harness_models::HarnessSessionBinding {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        session_id: "s-quoted".into(),
        instance_id: "inst".into(),
        native_session_id: "00000000-0000-4000-8000-000000000099".into(),
        native_version: "2.1.308".into(),
        generation: 1,
    })
}

fn assert_genuine_closures_still_detected(normalizer: &mut crate::normalize::Normalizer) {
    use bcode_claude_code::{Event, NativeMessage};
    use bcode_harness_models::HarnessFailureSignal;

    let mut diagnostics = 0usize;
    let mut closed_ids = Vec::new();
    for tool_id in ["real-1", "real-2"] {
        let genuine = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "is_error": true,
                    "content": "Tool permission request failed: AbortError: Stream closed"
                }]
            }
        });
        for item in normalizer.event(Event::Message(NativeMessage::User(genuine))) {
            if matches!(
                item.kind,
                HarnessObservationKind::Diagnostic { ref code, .. }
                    if code == "permission_stream_closed"
            ) {
                diagnostics += 1;
            }
            if let Some(HarnessFailureSignal::PermissionStreamClosed { native_tool_id }) =
                HarnessFailureSignal::from_observation(&item.kind)
            {
                closed_ids.push(native_tool_id);
            }
        }
    }
    assert_eq!(diagnostics, 1);
    assert_eq!(closed_ids, vec!["real-1", "real-2"]);
}

#[test]
fn claude_code_ignores_quoted_stream_errors_and_detects_later_genuine_closure() {
    let mut normalizer = test_normalizer();
    for frame in [
        json!({
            "type": "user",
            "tool_use_result": {
                "stdout": "Tool permission request failed: AbortError: Stream closed",
                "stderr": "",
                "interrupted": false
            },
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "bash-quoted-1",
                    "is_error": true,
                    "content": "Tool permission request failed: AbortError: Stream closed"
                }]
            }
        }),
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "bash-quoted-2",
                        "is_error": true,
                        "content": "Exit code 1\nTool permission request failed: AbortError: Stream closed"
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "bash-quoted-3",
                        "is_error": true,
                        "content": "assertion failed: Permission to use Bash has been denied."
                    }
                ]
            }
        }),
    ] {
        assert_no_failure_signals_or_closed_diagnostic(&mut normalizer, frame);
    }
    assert_genuine_closures_still_detected(&mut normalizer);
}

#[test]
fn claude_code_ignores_permission_cancellations_and_detects_later_stream_closure() {
    let mut normalizer = test_normalizer();
    for tool_id in ["cancel-1", "cancel-2"] {
        let cancellation = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "is_error": true,
                    "content": "Tool permission request failed: AbortError: The operation was aborted"
                }]
            }
        });
        assert_no_failure_signals_or_closed_diagnostic(&mut normalizer, cancellation);
    }
    assert_genuine_closures_still_detected(&mut normalizer);
}

#[test]
fn claude_code_config_and_startup_preserve_late_eager_tool_at_catalog_limit() {
    use bcode_harness_models::ManagedToolAdvertisement;

    let mut bridged_tools: Vec<ManagedToolAdvertisement> = (0..127)
        .map(|idx| ManagedToolAdvertisement {
            canonical_name: format!("aaa.tool_{idx:03}"),
            wire_name: format!("aaa_tool_{idx:03}"),
            description: format!("Tool {idx}"),
            input_schema: json!({"type": "object"}),
            always_load: false,
        })
        .collect();
    bridged_tools.push(feedback_report_advertisement());

    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("claude");
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&config_dir).unwrap();
    let selected: InstanceConfig = serde_json::from_value(json!({
        "executable": executable,
        "config_directory": config_dir,
        "exact_version": "2.1.308",
        "verified_native_auth": true,
    }))
    .unwrap();
    let mut instance = harness_instance();
    instance.executable = executable.to_str().unwrap().into();
    instance.config_namespace = config_dir.to_str().unwrap().into();
    instance.auth.credential_namespace = instance.config_namespace.clone();
    let open = HarnessOpenRequest {
        context: None,
        open_id: "open-limit".into(),
        session_id: "00000000-0000-4000-8000-00000000000c".into(),
        generation: 1,
        working_directory: dir.path().to_str().unwrap().into(),
        resume: None,
        parent_assistance: None,
        bridged_tools: bridged_tools.clone(),
    };
    let options = selected
        .open_options(&instance, &open, &InvocationCredential::none())
        .unwrap();
    assert!(
        options
            .allowed_tools
            .iter()
            .any(|tool| tool == "mcp__bcode-tools__feedback_report"),
        "late eager tool must be pre-allowed in --allowedTools"
    );
    let startup = crate::tool_bridge::startup_tools(&bridged_tools);
    let report = startup
        .iter()
        .find(|tool| tool["name"] == "feedback_report")
        .expect("feedback_report must appear in startup tools/list");
    assert_eq!(report["_meta"]["anthropic/alwaysLoad"], json!(true));
    assert_eq!(
        report["inputSchema"]["required"],
        json!(["title", "what_happened"])
    );
}

#[test]
fn claude_code_correlates_approval_tool_id_and_suppresses_host_denied_pre_tool_use_echo() {
    use bcode_claude_code::{CallbackRequest, Event, NativeMessage};
    use bcode_harness_models::HarnessFailureSignal;

    let mut normalizer = test_normalizer();
    let approval_obs = normalizer.event(Event::Callback {
        request_id: "cb-1".into(),
        request: CallbackRequest::CanUseTool {
            tool_name: "Bash".into(),
            input: json!({"command": "git push"}),
            tool_use_id: Some("toolu_approval_1".into()),
        },
    });
    assert!(approval_obs.iter().any(|obs| {
        matches!(obs.kind, HarnessObservationKind::Interaction { .. })
            && obs.native_correlations == vec!["toolu_approval_1".to_owned()]
    }));

    // When the host already denied toolu_hook_1 via PreToolUse, the echoed refusal frame must not
    // emit a duplicate ToolPermissionRefused signal, while an independent toolu_native_2 still does.
    normalizer.record_host_denied_tool("toolu_hook_1".into());
    let echoed = normalizer.event(Event::Message(NativeMessage::User(json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_hook_1",
                "is_error": true,
                "content": "Hook PreToolUse denied: blocked by agent policy"
            }]
        }
    }))));
    assert!(
        !echoed
            .iter()
            .any(|obs| HarnessFailureSignal::from_observation(&obs.kind).is_some()),
        "host-denied PreToolUse echo must not emit duplicate refusal signal: {echoed:?}"
    );

    let independent = normalizer.event(Event::Message(NativeMessage::User(json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_native_2",
                "is_error": true,
                "content": "Permission to use Bash with command `git push` has been denied."
            }]
        }
    }))));
    assert!(independent.iter().any(|obs| {
        HarnessFailureSignal::from_observation(&obs.kind)
            == Some(HarnessFailureSignal::ToolPermissionRefused {
                native_tool_id: "toolu_native_2".into(),
            })
    }));
}
