//! Real client queue, recovery and canonical claims with fixture ownership and a fake native transport.
use super::*;
use bcode_session_models::external_harness::{
    ExternalHarnessLifetime, ExternalHarnessRecovery, ExternalHarnessTransportRelease,
};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Native {
    calls: Arc<Mutex<Vec<HarnessRequest>>>,
    refusal: Arc<Mutex<Option<HarnessFailure>>>,
}

impl super::super::ManagedHarnessTransport for Native {
    async fn invoke(&self, request: &HarnessRequest) -> ReleasedResult {
        tokio::task::yield_now().await;
        if let HarnessRequestKind::Observe { request: query } = &request.kind {
            return Ok(reply(request, finished(query)));
        }
        self.calls.lock().unwrap().push(request.clone());
        let kind = match &request.kind {
            HarnessRequestKind::Configure { request: control } => {
                let HarnessSessionSetting::Model { model_id } = &control.setting else {
                    panic!("expected a model control");
                };
                if model_id != "working"
                    && let Some(response) = *self.refusal.lock().unwrap()
                {
                    HarnessServiceResponseKind::Failure { response }
                } else {
                    HarnessServiceResponseKind::Acknowledged {
                        mutation_id: request.request_id.clone(),
                    }
                }
            }
            HarnessRequestKind::Submit { submission, .. } => HarnessServiceResponseKind::Receipt {
                response: HarnessReceipt {
                    submission_id: submission.submission_id.clone(),
                    attempt_id: submission.attempt_id.clone(),
                    session_id: submission.session_id.clone(),
                    generation: submission.generation,
                    state: HarnessDeliveryState::NativeAccepted,
                    native_request_id: Some("prompt".into()),
                },
            },
            _ => panic!("unexpected operation"),
        };
        Ok(reply(request, kind))
    }
}

fn finished(query: &HarnessObserveRequest) -> HarnessServiceResponseKind {
    let observations = vec![HarnessObservation {
        observation_id: "retained-end".into(),
        session_id: query.target.session_id().into(),
        generation: query.target.generation(),
        native_correlations: vec!["frame".into()],
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                attempt: HarnessAttemptIdentity {
                    submission_id: "retained".into(),
                    attempt_id: "retained-attempt".into(),
                },
                native_turn_id: None,
                native_frame_id: Some("frame".into()),
                disposition: HarnessTerminalDisposition::Completed,
                output: None,
            },
        },
    }];
    HarnessServiceResponseKind::Observations {
        response: HarnessObservationPage {
            live: Vec::new(),
            approval_inputs: Vec::new(),
            native_calls: Vec::new(),
            retention: Some(HarnessRetentionPage {
                connection_id: "connection".into(),
                page_id: "finished".into(),
                observations_digest: harness_observations_digest(&observations).unwrap(),
            }),
            hydration_requests: Vec::new(),
            inventory_page: None,
            observations,
            next_after: Some("finished".into()),
            completeness: HarnessCompleteness::Complete,
            status: HarnessExecutionStatus {
                connectivity: HarnessConnectivity::Connected,
                activity: HarnessActivity::Idle,
                attention: HarnessAttention::None,
                continuation: HarnessContinuation::Unknown,
                completeness: HarnessCompleteness::Complete,
            },
        },
    }
}

fn reply(request: &HarnessRequest, kind: HarnessServiceResponseKind) -> HarnessServiceResponse {
    HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        operation: request.kind.operation(),
        kind,
    }
}

async fn record(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    request: &HarnessRequest,
    kind: HarnessServiceResponseKind,
) {
    sessions
        .claim_external_harness_request(owner, request)
        .await
        .unwrap();
    sessions
        .complete_external_harness_request(owner, request, &reply(request, kind))
        .await
        .unwrap();
}

fn switch(binding: &HarnessSessionBinding, id: &str, model: &str) -> HarnessRequest {
    HarnessRequest {
        request_id: id.into(),
        kind: HarnessRequestKind::Configure {
            request: HarnessConfigureRequest {
                mutation_id: id.into(),
                target: HarnessSessionTarget::Confirmed {
                    session: binding.clone(),
                },
                setting: HarnessSessionSetting::Model {
                    model_id: model.into(),
                },
            },
        },
        ..request()
    }
}

async fn release(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    binding: HarnessSessionBinding,
    opening: &HarnessRequest,
) {
    record(
        sessions,
        owner,
        opening,
        HarnessServiceResponseKind::Opened {
            response: binding.clone(),
        },
    )
    .await;
    record(
        sessions,
        owner,
        &switch(&binding, "choose", "offline"),
        HarnessServiceResponseKind::Acknowledged {
            mutation_id: "choose".into(),
        },
    )
    .await;
    let close = HarnessRequest {
        request_id: "close".into(),
        kind: HarnessRequestKind::Close {
            request: HarnessControlRequest {
                target: HarnessSessionTarget::Confirmed {
                    session: binding.clone(),
                },
                mutation_id: "close".into(),
                expected_submission_id: None,
            },
        },
        ..request()
    };
    record(
        sessions,
        owner,
        &close,
        HarnessServiceResponseKind::Acknowledged {
            mutation_id: "close".into(),
        },
    )
    .await;
    let release = ExternalHarnessTransportRelease {
        follow_up_questions: Vec::new(),
        close_request_id: "close".into(),
        instance: opening.instance.clone(),
        binding,
        lifetime: ExternalHarnessLifetime {
            daemon_instance_id: owner.daemon_id.clone(),
            artifact_id: "artifact".into(),
            state_location_id: "location".into(),
        },
        reap_id: "reaped".into(),
    };
    sessions
        .release_external_harness_transport(owner, release, |_| Ok(()))
        .await
        .unwrap();
}

async fn recovered() -> (HeldInput, Native, HarnessSessionBinding) {
    let (root, sessions, previous) = queue_session().await;
    let mut opening = request();
    let HarnessRequestKind::Open { request: open } = &mut opening.kind else {
        unreachable!()
    };
    open.session_id = previous.session_id.to_string();
    open.working_directory = root.path().to_str().unwrap().into();
    let capabilities = fixture_capabilities(HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: vec![],
    });
    sessions
        .configure_external_harness(&previous, opening.instance.clone(), capabilities.clone())
        .await
        .unwrap();
    let mut binding = HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: previous.session_id.to_string(),
        instance_id: opening.instance.instance_id.clone(),
        generation: 1,
        native_version: "fixture-v1".into(),
        native_session_id: "native".into(),
    };
    Box::pin(release(&sessions, &previous, binding.clone(), &opening)).await;
    let (release_event_sequence, release) = sessions
        .session_external_harness_transport_release(&previous)
        .await
        .unwrap()
        .unwrap();
    let owner = ExternalHarnessOwner {
        generation: 2,
        ..previous.clone()
    };
    binding.generation = 2;
    opening.request_id = "resume".into();
    let HarnessRequestKind::Open { request: open } = &mut opening.kind else {
        unreachable!()
    };
    open.open_id = "resume".into();
    open.generation = 2;
    open.resume = Some(binding.clone());
    let recovery = ExternalHarnessRecovery {
        previous_owner: previous,
        release_event_sequence,
        release,
        abandoned: false,
        capabilities,
        resume_request: ExternalHarnessRequest::from_request(&opening).unwrap(),
    };
    sessions
        .prepare_external_harness_recovery(&owner, recovery, |_| Ok(()))
        .await
        .unwrap();
    record(
        &sessions,
        &owner,
        &opening,
        HarnessServiceResponseKind::Opened {
            response: binding.clone(),
        },
    )
    .await;
    let mut queue = HeldInput {
        state: owning_state(&sessions, &owner),
        _root: root,
        sessions,
        owner,
        admission: RefusingAdmission::default(),
    };
    queue.admission.3 = Some(
        super::super::CanonicalHarnessStore::new(&queue.state)
            .current_owner(queue.owner.session_id)
            .await
            .unwrap(),
    );
    let native = Native {
        calls: Arc::default(),
        refusal: Arc::new(Mutex::new(Some(HarnessFailure::Unavailable))),
    };
    queue
        .state
        .install_managed_transport(
            super::super::CanonicalHarnessStore::new(&queue.state),
            queue.admission.clone(),
            native.clone(),
        )
        .unwrap();
    queue.queue("retained", "retained", 1).await;
    (queue, native, binding)
}

async fn configure(
    queue: &HeldInput,
    binding: &HarnessSessionBinding,
    id: &str,
    model: &str,
) -> HarnessServiceResponseKind {
    let call = bcode_plugin_sdk::managed_session::ManagedSessionCall {
        session_id: Some(queue.owner.session_id.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: switch(binding, id, model),
    };
    let caller =
        crate::harness_dispatch::ManagedCaller::Client(bcode_session_models::ClientId::new());
    queue
        .state
        .managed_sessions
        .get()
        .unwrap()
        .execute(&caller, call)
        .await
        .unwrap()
        .kind
}

async fn check(queue: &HeldInput, native: &Native, ids: &[&str]) {
    let calls = native.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|r| r.request_id.as_str())
            .collect::<Vec<_>>(),
        ids
    );
    for call in calls {
        assert!(matches!(
            queue
                .sessions
                .read_external_harness_retained_request(queue.owner.session_id, &call)
                .await
                .unwrap(),
            Some(bcode_session_models::ExternalHarnessClaim::Recorded(_))
        ));
    }
}

#[tokio::test]
async fn queued_restore_waits_between_unavailable_controls_without_turn_evidence() {
    use std::time::Duration;
    let (queue, native, _) = Box::pin(recovered()).await;
    tokio::time::pause();
    let mut ids = Vec::new();
    for seconds in [30, 60, 120, 240, 300, 300] {
        let state = queue
            .sessions
            .external_harness_state(&queue.owner)
            .await
            .unwrap();
        ids.push(
            bcode_session_models::external_harness::restore_model_mutation_id(
                2,
                state.restore_retry_after,
            ),
        );
        assert!(!queue.release().await);
        for _ in 0..3 {
            assert!(!queue.release().await);
        }
        tokio::time::advance(Duration::from_secs(seconds - 1)).await;
        assert!(!queue.release().await);
        check(
            &queue,
            &native,
            &ids.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        assert_eq!(queue.held().await, [held("retained", "retained")]);
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    let state = queue
        .sessions
        .external_harness_state(&queue.owner)
        .await
        .unwrap();
    ids.push(
        bcode_session_models::external_harness::restore_model_mutation_id(
            2,
            state.restore_retry_after,
        ),
    );
    *native.refusal.lock().unwrap() = None;
    ids.push("retained".into());
    assert!(queue.release().await);
    assert_eq!(queue.held().await, Vec::<(String, String)>::new());
    check(
        &queue,
        &native,
        &ids.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
}

#[tokio::test]
async fn queued_restore_switch_unblocks_fifo_client_input_before_deadline() {
    let (queue, native, binding) = Box::pin(recovered()).await;
    tokio::time::pause();
    assert!(!queue.release().await);
    let receipt = Box::pin(queue.go_on("later", "new words")).await.unwrap();
    assert!(matches!(
        receipt.kind,
        HarnessServiceResponseKind::Receipt {
            response: HarnessReceipt {
                state: HarnessDeliveryState::Accepted,
                ..
            }
        }
    ));
    assert_eq!(
        queue.held().await,
        [held("retained", "retained"), held("later", "new words")]
    );
    assert!(!queue.release().await);
    check(&queue, &native, &["restore-model-2"]).await;
    assert!(matches!(
        configure(&queue, &binding, "failed", "offline").await,
        HarnessServiceResponseKind::Failure {
            response: HarnessFailure::Unavailable
        }
    ));
    assert!(!queue.release().await);
    check(&queue, &native, &["restore-model-2", "failed"]).await;
    assert!(matches!(
        configure(&queue, &binding, "change", "working").await,
        HarnessServiceResponseKind::Acknowledged { .. }
    ));
    assert!(queue.release().await);
    assert_eq!(queue.held().await, [held("later", "new words")]);
    check(
        &queue,
        &native,
        &["restore-model-2", "failed", "change", "retained"],
    )
    .await;
    assert!(!queue.release().await);
    let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: queue.owner.session_id.into(),
        instance_id: binding.instance_id,
        generation: queue.owner.generation,
        limit: 16,
    };
    let caller =
        crate::harness_dispatch::ManagedCaller::Client(bcode_session_models::ClientId::new());
    queue
        .state
        .managed_sessions
        .get()
        .unwrap()
        .poll_observations(&caller, &query, 0)
        .await
        .unwrap();
    assert!(queue.release().await);
    assert_eq!(queue.held().await, Vec::<(String, String)>::new());
    assert!(!queue.release().await);
    check(
        &queue,
        &native,
        &["restore-model-2", "failed", "change", "retained", "later"],
    )
    .await;
}

#[tokio::test]
async fn queued_restore_uncertainty_and_policy_never_advance_identity() {
    for refusal in [HarnessFailure::Uncertain, HarnessFailure::Policy] {
        let (queue, native, _) = Box::pin(recovered()).await;
        *native.refusal.lock().unwrap() = Some(refusal);
        assert!(!queue.release().await);
        *native.refusal.lock().unwrap() = None;
        assert!(!queue.release().await);
        check(&queue, &native, &["restore-model-2"]).await;
        assert_eq!(queue.held().await, [held("retained", "retained")]);
    }
}
