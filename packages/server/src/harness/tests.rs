//! Behavioral application tests. Test-local state is not the production persistence adapter.

use super::{
    DeliveryClaim, HarnessOwner, ManagedHarnessError, ManagedHarnessRuntime, ManagedHarnessStore,
    ManagedHarnessTransport, ManagedSession,
};
use bcode_harness_models::*;
use bcode_session_models::SessionId;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone)]
struct Store {
    owner: HarnessOwner,
    resume_model: Option<String>,
    model_switch: HarnessCapability,
    restore_retry_after: Arc<Mutex<Option<u64>>>,
    prepared: bool,
    interrupt_support: HarnessSupportLevel,
    steering_support: HarnessSupportLevel,
    revocations: Arc<AtomicUsize>,
    claims: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    completed: Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    retention: Option<HarnessRetentionContext>,
    retention_failure: bool,
}

impl Store {
    fn new() -> Self {
        Self {
            owner: HarnessOwner {
                session_id: SessionId::new(),
                generation: 1,
                artifact_id: "artifact".into(),
                daemon_id: "daemon".into(),
            },
            resume_model: None,
            model_switch: HarnessCapability::unsupported(),
            restore_retry_after: Arc::default(),
            prepared: false,
            interrupt_support: HarnessSupportLevel::Supported,
            steering_support: HarnessSupportLevel::Supported,
            revocations: Arc::default(),
            claims: Arc::default(),
            completed: Arc::default(),
            retention: None,
            retention_failure: false,
        }
    }
    fn verify(&self, owner: &HarnessOwner) -> Result<(), ManagedHarnessError> {
        if owner == &self.owner {
            Ok(())
        } else {
            Err(ManagedHarnessError::StaleOwner)
        }
    }
    fn binding(&self) -> HarnessSessionBinding {
        HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: self.owner.session_id.to_string(),
            instance_id: "instance".into(),
            native_session_id: "native".into(),
            native_version: "1".into(),
            generation: self.owner.generation,
        }
    }
}

impl Store {
    fn assistance_guard_result(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> Result<Box<dyn Send + Sync>, ManagedHarnessError> {
        self.verify(owner)?;
        if matches!(&request.kind, HarnessRequestKind::Open { request: open } if open.parent_assistance.is_some())
            || matches!(&request.kind, HarnessRequestKind::Respond { response, .. }
                if matches!(&response.value, HarnessResponseValue::Assistance { .. }))
        {
            return Err(ManagedHarnessError::Unsupported);
        }
        if matches!(
            &request.kind,
            HarnessRequestKind::Interrupt { .. } | HarnessRequestKind::Close { .. }
        ) {
            self.revocations.fetch_add(1, Ordering::SeqCst);
        }
        Ok(Box::new(()) as Box<dyn Send + Sync>)
    }

    fn load_result(&self, owner: &HarnessOwner) -> Result<ManagedSession, ManagedHarnessError> {
        self.verify(owner)?;
        let cap = HarnessCapability {
            support: HarnessSupportLevel::Supported,
            constraints: vec![],
        };
        Ok(ManagedSession {
            resume_model: self.resume_model.clone(),
            restore_retry_after: *self.restore_retry_after.lock().unwrap(),
            instance: HarnessInstance {
                instance_id: "instance".into(),
                plugin_id: "plugin".into(),
                executable: "/native".into(),
                config_namespace: "/config".into(),
                auth: HarnessAuthBinding {
                    provider_id: "auth".into(),
                    profile: "profile".into(),
                    credential_namespace: "account".into(),
                    custody: HarnessAuthCustody::NativeManaged,
                },
            },
            binding: (!self.prepared).then(|| self.binding()),
            target: Some(if self.prepared {
                HarnessSessionTarget::Prepared {
                    session: HarnessPreparedSession {
                        open_id: "retained-open".into(),
                        session_id: self.owner.session_id.to_string(),
                        instance_id: "instance".into(),
                        generation: self.owner.generation,
                        native_version: "1".into(),
                        requested_native_session_id: None,
                    },
                }
            } else {
                HarnessSessionTarget::Confirmed {
                    session: self.binding(),
                }
            }),
            capabilities: HarnessCapabilities {
                model_switch: self.model_switch.clone(),
                permission_mode: bcode_harness_models::HarnessCapability::unsupported(),
                resume: cap.clone(),
                steering: HarnessCapability {
                    support: self.steering_support,
                    constraints: if self.steering_support == HarnessSupportLevel::Constrained {
                        vec!["Plugin-enforced steering constraint".into()]
                    } else {
                        vec![]
                    },
                },
                approval: cap.clone(),
                questions: cap.clone(),
                assistance: cap.clone(),
                interrupt: HarnessCapability {
                    support: self.interrupt_support,
                    constraints: if self.interrupt_support == HarnessSupportLevel::Constrained {
                        vec!["Acknowledgement is not settlement".into()]
                    } else {
                        vec![]
                    },
                },
                authoritative_settlement: cap.clone(),
                background_continuation: cap.clone(),
                authentication: cap,
            },
        })
    }

    fn claim_result(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> Result<DeliveryClaim, ManagedHarnessError> {
        self.verify(owner)?;
        let bytes = serde_json::to_vec(request).unwrap();
        let prior = {
            let mut claims = self.claims.lock().unwrap();
            let prior = claims.get(&request.request_id).cloned();
            if prior.is_none() {
                claims.insert(request.request_id.clone(), bytes.clone());
            }
            drop(claims);
            prior
        };
        if let Some(prior) = prior {
            return if prior == bytes {
                self.completed
                    .lock()
                    .unwrap()
                    .get(&request.request_id)
                    .map_or_else(
                        || Ok(DeliveryClaim::Uncertain),
                        |recorded| {
                            Ok(DeliveryClaim::Recorded(Box::new(
                                serde_json::from_slice(recorded).unwrap(),
                            )))
                        },
                    )
            } else {
                Err(ManagedHarnessError::Conflict)
            };
        }
        Ok(DeliveryClaim::New)
    }
}

impl ManagedHarnessStore for Store {
    type OwnershipGuard = ();
    fn acquire(
        &self,
        owner: &HarnessOwner,
    ) -> impl std::future::Future<Output = Result<(), ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| std::task::Poll::Ready(self.verify(owner)))
    }
    fn assistance_guard(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> impl std::future::Future<Output = Result<Box<dyn Send + Sync>, ManagedHarnessError>> + Send
    {
        std::future::poll_fn(move |_| {
            std::task::Poll::Ready(self.assistance_guard_result(owner, request))
        })
    }
    fn load(
        &self,
        owner: &HarnessOwner,
    ) -> impl std::future::Future<Output = Result<ManagedSession, ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| std::task::Poll::Ready(self.load_result(owner)))
    }
    fn claim(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> impl std::future::Future<Output = Result<DeliveryClaim, ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| std::task::Poll::Ready(self.claim_result(owner, request)))
    }
    fn commit(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
        response: &HarnessServiceResponse,
    ) -> impl std::future::Future<Output = Result<(), ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| {
            std::task::Poll::Ready(self.verify(owner).map(|()| {
                if request.kind.operation() == HarnessOperation::Configure {
                    let mut completed = self.completed.lock().unwrap();
                    completed.insert(
                        request.request_id.clone(),
                        serde_json::to_vec(response).unwrap(),
                    );
                    if matches!(
                        response.kind,
                        HarnessServiceResponseKind::Failure {
                            response: HarnessFailure::Conflict | HarnessFailure::Unavailable
                        }
                    ) {
                        *self.restore_retry_after.lock().unwrap() =
                            Some(u64::try_from(completed.len()).unwrap());
                    }
                }
            }))
        })
    }
    fn uncertain(
        &self,
        owner: &HarnessOwner,
        _: &HarnessRequest,
    ) -> impl std::future::Future<Output = Result<(), ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| std::task::Poll::Ready(self.verify(owner)))
    }
    fn interaction(
        &self,
        _: &HarnessOwner,
        _: &str,
    ) -> impl std::future::Future<Output = Result<HarnessInteraction, ManagedHarnessError>> + Send
    {
        std::future::poll_fn(move |_| std::task::Poll::Ready(Err(ManagedHarnessError::Conflict)))
    }
    fn receipt(
        &self,
        _: &HarnessOwner,
        _: &str,
        _: &str,
    ) -> impl std::future::Future<Output = Result<Option<HarnessReceipt>, ManagedHarnessError>> + Send
    {
        std::future::poll_fn(move |_| std::task::Poll::Ready(Ok(None)))
    }
    fn claim_selected(
        &self,
        owner: &HarnessOwner,
        request: &HarnessModelsRequest,
    ) -> impl std::future::Future<
        Output = Result<super::store::SelectedDeliveryClaim, ManagedHarnessError>,
    > + Send {
        let result = (|| {
            self.verify(owner)?;
            let bytes = serde_json::to_vec(request).unwrap();
            let mut claims = self.claims.lock().unwrap();
            if let Some(previous) = claims.get(&request.request_id) {
                if previous != &bytes {
                    return Err(ManagedHarnessError::Conflict);
                }
                return Ok(self
                    .completed
                    .lock()
                    .unwrap()
                    .get(&request.request_id)
                    .map_or(super::store::SelectedDeliveryClaim::Uncertain, |response| {
                        super::store::SelectedDeliveryClaim::Recorded(Box::new(
                            serde_json::from_slice(response).unwrap(),
                        ))
                    }));
            }
            claims.insert(request.request_id.clone(), bytes);
            drop(claims);
            Ok(super::store::SelectedDeliveryClaim::New)
        })();
        async move { result }
    }

    fn commit_selected(
        &self,
        owner: &HarnessOwner,
        request: &HarnessModelsRequest,
        response: &HarnessModelsResponse,
    ) -> impl std::future::Future<Output = Result<(), ManagedHarnessError>> + Send {
        let result = self.verify(owner).and_then(|()| {
            response
                .validate_for(request)
                .map_err(|_| ManagedHarnessError::Invalid)?;
            self.completed.lock().unwrap().insert(
                request.request_id.clone(),
                serde_json::to_vec(response).unwrap(),
            );
            Ok(())
        });
        async move { result }
    }

    async fn retention_context(
        &self,
        owner: &HarnessOwner,
        _: &HarnessSessionTarget,
        _: Option<&str>,
    ) -> Result<Option<HarnessRetentionContext>, ManagedHarnessError> {
        std::future::ready(self.verify(owner)).await?;
        if self.retention_failure {
            return Err(ManagedHarnessError::Storage);
        }
        Ok(self.retention.clone())
    }
    fn observations(
        &self,
        owner: &HarnessOwner,
        _: &HarnessObservationPage,
    ) -> impl std::future::Future<Output = Result<(), ManagedHarnessError>> + Send {
        std::future::poll_fn(move |_| std::task::Poll::Ready(self.verify(owner)))
    }
    fn history(
        &self,
        _: SessionId,
        _: Option<String>,
        _: u16,
    ) -> impl std::future::Future<Output = Result<HarnessObservationPage, ManagedHarnessError>> + Send
    {
        std::future::poll_fn(move |_| {
            std::task::Poll::Ready(Ok(HarnessObservationPage {
                live: Vec::new(),
                approval_inputs: Vec::new(),
                native_calls: Vec::new(),
                retention: None,
                hydration_requests: vec![],
                inventory_page: None,
                observations: vec![],
                next_after: None,
                completeness: HarnessCompleteness::Partial,
                status: HarnessExecutionStatus {
                    connectivity: HarnessConnectivity::Unknown,
                    activity: HarnessActivity::Unknown,
                    attention: HarnessAttention::Unknown,
                    continuation: HarnessContinuation::Unknown,
                    completeness: HarnessCompleteness::Partial,
                },
            }))
        })
    }
}

#[derive(Clone)]
struct ObserveRetention {
    expected: HarnessRetentionContext,
    calls: Arc<AtomicUsize>,
}
impl ManagedHarnessTransport for ObserveRetention {
    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        std::future::ready(()).await;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let HarnessRequestKind::Observe { request: observe } = &request.kind else {
            panic!("expected read-only observation");
        };
        assert_eq!(observe.retention.as_ref(), Some(&self.expected));
        Err(ManagedHarnessError::Unavailable)
    }
}

#[tokio::test]
async fn observation_receives_only_store_retention_and_storage_failure_prevents_poll() {
    let retention = HarnessRetentionContext {
        connection_id: "connection".into(),
        acknowledgment: Some(HarnessCanonicalAck {
            page_id: "page".into(),
            canonical_revision: 7,
            observations_digest: "a".repeat(64),
        }),
        hydration: vec![],
    };
    let mut store = Store::new();
    store.retention = Some(retention.clone());
    let owner = store.owner.clone();
    let transport = ObserveRetention {
        expected: retention,
        calls: Arc::default(),
    };
    let runtime = ManagedHarnessRuntime::new(store.clone(), transport.clone());
    assert!(matches!(
        runtime
            .observe(&owner, "poll".into(), Some("committed".into()), 1, 0)
            .await,
        Err(ManagedHarnessError::Unavailable)
    ));
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    store.retention_failure = true;
    let runtime = ManagedHarnessRuntime::new(store, transport.clone());
    assert!(matches!(
        runtime
            .observe(&owner, "poll-next".into(), Some("committed".into()), 1, 0)
            .await,
        Err(ManagedHarnessError::Storage)
    ));
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Default)]
struct LostAck(Arc<AtomicUsize>);
impl ManagedHarnessTransport for LostAck {
    fn invoke(
        &self,
        _: &HarnessRequest,
    ) -> impl std::future::Future<Output = Result<HarnessServiceResponse, ManagedHarnessError>> + Send
    {
        std::future::poll_fn(move |_| {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(Err(ManagedHarnessError::Unavailable))
        })
    }
}

fn input(owner: &HarnessOwner) -> HarnessSubmission {
    HarnessSubmission {
        submission_id: "retained".into(),
        attempt_id: "attempt".into(),
        session_id: owner.session_id.to_string(),
        generation: owner.generation,
        text: "task".into(),
        placement: HarnessPlacement::NextTurn,
    }
}

#[tokio::test]
async fn resolved_response_retry_returns_retained_ack_without_native_delivery() {
    let store = Store::new();
    let owner = store.owner.clone();
    let response = HarnessResponse {
        response_id: "answer".into(),
        request_id: "question".into(),
        session_id: owner.session_id.to_string(),
        generation: owner.generation,
        value: HarnessResponseValue::Answer {
            choice_id: Some("0".into()),
            text: String::new(),
        },
    };
    let selected = store.load(&owner).await.unwrap();
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "answer".into(),
        instance: selected.instance,
        kind: HarnessRequestKind::Respond {
            target: selected.target.unwrap(),
            response,
        },
    };
    store
        .claims
        .lock()
        .unwrap()
        .insert("answer".into(), serde_json::to_vec(&request).unwrap());
    let ack = HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "answer".into(),
        operation: HarnessOperation::Respond,
        kind: HarnessServiceResponseKind::Acknowledged {
            mutation_id: "answer".into(),
        },
    };
    store
        .completed
        .lock()
        .unwrap()
        .insert("answer".into(), serde_json::to_vec(&ack).unwrap());
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store.clone(), native.clone());
    let HarnessRequestKind::Respond { mut response, .. } = request.kind else {
        panic!("fixture")
    };
    // Test store has no pending interaction: only exact canonical evidence may satisfy this retry.
    let retained = runtime.respond(&owner, response.clone()).await.unwrap();
    assert!(matches!(
        retained.kind,
        HarnessServiceResponseKind::Acknowledged { .. }
    ));
    let mut stale = owner.clone();
    stale.generation += 1;
    assert_eq!(
        runtime.respond(&stale, response.clone()).await.unwrap_err(),
        ManagedHarnessError::StaleOwner
    );
    store.completed.lock().unwrap().clear();
    assert_eq!(
        runtime.respond(&owner, response.clone()).await.unwrap_err(),
        ManagedHarnessError::Uncertain
    );
    response.value = HarnessResponseValue::Answer {
        choice_id: Some("1".into()),
        text: String::new(),
    };
    assert_eq!(
        runtime.respond(&owner, response).await.unwrap_err(),
        ManagedHarnessError::Conflict
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn prepared_owner_comes_from_durable_state_without_inventing_a_native_binding() {
    use bcode_session_models::external_harness::{ExternalHarnessOwner, ExternalHarnessState};
    let mut store = Store::new();
    store.prepared = true;
    let owner = store.owner.clone();
    let selected = store.load(&owner).await.unwrap();
    let mut snapshot = ExternalHarnessState {
        resume_model: None,
        restore_retry_after: None,
        owner: ExternalHarnessOwner {
            session_id: owner.session_id,
            generation: owner.generation,
            artifact_id: owner.artifact_id.clone(),
            daemon_id: owner.daemon_id.clone(),
        },
        instance: selected.instance,
        capabilities: selected.capabilities,
        binding: None,
        target: selected.target,
        observation_after: None,
        prepared_open: None,
    };
    assert_eq!(
        super::CanonicalHarnessStore::owner_from_snapshot(owner.session_id, &snapshot).unwrap(),
        owner
    );
    snapshot.owner.daemon_id = "foreign-daemon".into();
    // Discovery preserves the actual durable owner instead of adopting the serving daemon.
    assert_eq!(
        super::CanonicalHarnessStore::owner_from_snapshot(owner.session_id, &snapshot)
            .unwrap()
            .daemon_id,
        "foreign-daemon"
    );
    snapshot.binding = Some(store.binding());
    assert_eq!(
        super::CanonicalHarnessStore::owner_from_snapshot(owner.session_id, &snapshot).unwrap_err(),
        ManagedHarnessError::Conflict
    );
}

#[tokio::test]
async fn prepared_target_cannot_be_resumed_with_an_invented_binding() {
    let mut store = Store::new();
    store.prepared = true;
    let owner = store.owner.clone();
    let fake_resume = store.binding();
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    let open = HarnessOpenRequest {
        context: None,
        open_id: "resume".into(),
        session_id: owner.session_id.to_string(),
        generation: owner.generation,
        working_directory: "/workspace".into(),
        resume: Some(fake_resume),
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    assert_eq!(
        runtime.open(&owner, open).await.unwrap_err(),
        ManagedHarnessError::Conflict
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn prepared_transport_can_deliver_first_input_without_a_fake_native_binding() {
    let mut store = Store::new();
    store.prepared = true;
    let owner = store.owner.clone();
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store.clone(), native.clone());
    assert!(store.load(&owner).await.unwrap().binding.is_none());
    assert_eq!(
        runtime.submit(&owner, input(&owner)).await.unwrap_err(),
        ManagedHarnessError::Uncertain
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 1);
    drop(runtime);
    // Recreating the host runtime is not permission to recreate the lost prepared process.
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    assert_eq!(
        runtime.submit(&owner, input(&owner)).await.unwrap_err(),
        ManagedHarnessError::Uncertain
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 1);
}

struct ResumeTransport {
    refusal: Option<HarnessFailure>,
    calls: Arc<Mutex<Vec<HarnessOperation>>>,
}

impl ManagedHarnessTransport for ResumeTransport {
    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        tokio::task::yield_now().await;
        self.calls.lock().unwrap().push(request.kind.operation());
        let kind = match &request.kind {
            HarnessRequestKind::Configure { request: change } => {
                assert_eq!(
                    change.setting,
                    HarnessSessionSetting::Model {
                        model_id: "opus".into()
                    }
                );
                self.refusal.map_or_else(
                    || HarnessServiceResponseKind::Acknowledged {
                        mutation_id: change.mutation_id.clone(),
                    },
                    |response| HarnessServiceResponseKind::Failure { response },
                )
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
            _ => panic!("unexpected recovery operation"),
        };
        Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: request.kind.operation(),
            kind,
        })
    }
}

fn resumed_store() -> Store {
    let mut store = Store::new();
    store.owner.generation = 2;
    store.resume_model = Some("opus".into());
    store.model_switch = HarnessCapability {
        support: HarnessSupportLevel::Constrained,
        constraints: vec!["next prompt".into()],
    };
    store
}

/// Drive real runtime submissions only when the queue reaches admission.
pub(super) struct QueuedRestore {
    store: Store,
    calls: Arc<Mutex<Vec<HarnessOperation>>>,
    refusals: usize,
}

impl QueuedRestore {
    pub(super) fn new(refusals: usize) -> Self {
        Self {
            store: resumed_store(),
            calls: Arc::default(),
            refusals,
        }
    }

    pub(super) async fn submit(
        &self,
        submission: HarnessSubmission,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let mut store = self.store.clone();
        store.owner.session_id = submission.session_id.parse().unwrap();
        store.owner.generation = submission.generation;
        let owner = store.owner.clone();
        let refusal = (store.completed.lock().unwrap().len() < self.refusals)
            .then_some(HarnessFailure::Unavailable);
        let runtime = ManagedHarnessRuntime::new(
            store,
            ResumeTransport {
                refusal,
                calls: Arc::clone(&self.calls),
            },
        );
        runtime.submit(&owner, submission).await
    }

    pub(super) fn check(&self, controls: usize, prompt: Option<&str>) {
        let mut expected = vec![HarnessOperation::Configure; controls];
        let mut ids = vec!["restore-model-1".to_owned()];
        ids.extend((1..controls).map(|n| format!("restore-model-1.retry{n}")));
        let completed = self.store.completed.lock().unwrap();
        assert_eq!(completed.len(), controls);
        assert!(ids.iter().all(|id| completed.contains_key(id)));
        drop(completed);
        if let Some(prompt) = prompt {
            expected.push(HarnessOperation::Submit);
            ids.push(prompt.to_owned());
        }
        assert_eq!(*self.calls.lock().unwrap(), expected);
        let claims = self.store.claims.lock().unwrap();
        assert_eq!(claims.len(), ids.len());
        assert!(ids.iter().all(|id| claims.contains_key(id)));
    }
}

#[tokio::test]
async fn resumed_input_retries_only_committed_temporary_refusals() {
    let store = resumed_store();
    let owner = &store.owner;
    let calls = Arc::default();
    let runtime = |refusal| {
        ManagedHarnessRuntime::new(
            store.clone(),
            ResumeTransport {
                refusal,
                calls: Arc::clone(&calls),
            },
        )
    };
    let busy = runtime(Some(HarnessFailure::Conflict));
    assert_eq!(
        busy.configure(
            owner,
            "restore-model-2.retry1".into(),
            HarnessSessionSetting::Model {
                model_id: "opus".into()
            }
        )
        .await
        .unwrap_err(),
        ManagedHarnessError::Conflict
    );
    let response = busy.submit(owner, input(owner)).await.unwrap();
    assert_eq!(response.operation, HarnessOperation::Submit);
    assert_eq!(response.request_id, "retained");
    assert!(matches!(
        response.kind,
        HarnessServiceResponseKind::Failure {
            response: HarnessFailure::Conflict
        }
    ));
    assert!(busy.only_refuses(owner.session_id).is_some());
    Box::pin(super::canonical_tests::assert_restore_queue_result(
        Ok(response),
        "retained.retry1",
    ))
    .await;
    assert_eq!(*calls.lock().unwrap(), [HarnessOperation::Configure]);
    let unavailable = runtime(Some(HarnessFailure::Unavailable));
    assert_eq!(
        unavailable.submit(owner, input(owner)).await.unwrap_err(),
        ManagedHarnessError::RestoreUnavailable
    );
    assert_eq!(*calls.lock().unwrap(), [HarnessOperation::Configure; 2]);
    assert!(!store.claims.lock().unwrap().contains_key("retained"));
    let accepted = runtime(None).submit(owner, input(owner)).await.unwrap();
    assert!(matches!(
        accepted.kind,
        HarnessServiceResponseKind::Receipt { .. }
    ));
    assert_eq!(
        *calls.lock().unwrap(),
        [
            HarnessOperation::Configure,
            HarnessOperation::Configure,
            HarnessOperation::Configure,
            HarnessOperation::Submit
        ]
    );
    assert_eq!(
        store
            .claims
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        [
            "restore-model-2",
            "restore-model-2.retry1",
            "restore-model-2.retry2",
            "retained"
        ]
    );
}

#[tokio::test]
async fn resumed_input_policy_unknown_and_uncertain_replies_stay_fenced() {
    for failure in [
        HarnessFailure::Policy,
        HarnessFailure::InvalidRequest,
        HarnessFailure::Uncertain,
    ] {
        let store = resumed_store();
        let owner = &store.owner;
        let calls = Arc::default();
        for refusal in [Some(failure), None] {
            let runtime = ManagedHarnessRuntime::new(
                store.clone(),
                ResumeTransport {
                    refusal,
                    calls: Arc::clone(&calls),
                },
            );
            assert_eq!(
                runtime.submit(owner, input(owner)).await.unwrap_err(),
                ManagedHarnessError::ModelRestore
            );
        }
        assert_eq!(*calls.lock().unwrap(), [HarnessOperation::Configure]);
        assert!(!store.claims.lock().unwrap().contains_key("retained"));
    }
}

#[tokio::test]
async fn resumed_input_lost_restore_ack_never_claims_the_prompt_or_repeats_the_switch() {
    let store = resumed_store();
    let owner = &store.owner;
    let lost = LostAck::default();
    for _ in 0..2 {
        let runtime = ManagedHarnessRuntime::new(store.clone(), lost.clone());
        let error = runtime.submit(owner, input(owner)).await.unwrap_err();
        assert_eq!(error, ManagedHarnessError::ModelRestore);
        assert!(error.to_string().contains("no message was sent"));
        Box::pin(super::canonical_tests::assert_restore_queue_result(
            Err(error),
            "retained",
        ))
        .await;
        assert_eq!(
            store
                .claims
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["restore-model-2"]
        );
    }
    assert_eq!(lost.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resumed_input_skips_configuration_without_a_pending_supported_choice() {
    for supported in [true, false] {
        let mut store = Store::new();
        store.owner.generation = 2;
        if supported {
            // A current-generation switch has already consumed the pending choice.
            store.model_switch = HarnessCapability {
                support: HarnessSupportLevel::Supported,
                constraints: vec![],
            };
        } else {
            store.resume_model = Some("opus".into());
        }
        let owner = store.owner.clone();
        let calls = Arc::default();
        let runtime = ManagedHarnessRuntime::new(
            store,
            ResumeTransport {
                refusal: Some(HarnessFailure::Policy),
                calls: Arc::clone(&calls),
            },
        );
        runtime.submit(&owner, input(&owner)).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), [HarnessOperation::Submit]);
    }
}

#[tokio::test]
async fn lost_ack_and_runtime_recreation_never_repeat_mutation() {
    let store = Store::new();
    let owner = store.owner.clone();
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store.clone(), native.clone());
    assert_eq!(
        runtime.submit(&owner, input(&owner)).await.unwrap_err(),
        ManagedHarnessError::Uncertain
    );
    drop(runtime);
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    assert_eq!(
        runtime.submit(&owner, input(&owner)).await.unwrap_err(),
        ManagedHarnessError::Uncertain
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 1);
    let mut conflicting = input(&owner);
    conflicting.text = "different task".into();
    assert_eq!(
        runtime.submit(&owner, conflicting).await.unwrap_err(),
        ManagedHarnessError::Conflict
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stale_owner_and_generation_do_not_reach_native_transport() {
    let store = Store::new();
    let mut owner = store.owner.clone();
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    owner.generation = 2;
    assert_eq!(
        runtime.submit(&owner, input(&owner)).await.unwrap_err(),
        ManagedHarnessError::StaleOwner
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 0);
}

/// Fake plugin that enforces its own steering constraint: it accepts a steer only for the
/// running native turn it can name, and never treats a refused steer as next-turn input.
#[derive(Clone, Default)]
struct SteeringPlugin {
    steerable_turn: Option<&'static str>,
    delivered: Arc<Mutex<Vec<HarnessPlacement>>>,
}
impl ManagedHarnessTransport for SteeringPlugin {
    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        tokio::task::yield_now().await;
        let HarnessRequestKind::Submit { submission, .. } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        let kind = match &submission.placement {
            HarnessPlacement::Steer {
                expected_native_turn_id,
            } if Some(expected_native_turn_id.as_str()) == self.steerable_turn => {
                self.delivered
                    .lock()
                    .unwrap()
                    .push(submission.placement.clone());
                HarnessServiceResponseKind::Receipt {
                    response: HarnessReceipt {
                        submission_id: submission.submission_id.clone(),
                        attempt_id: submission.attempt_id.clone(),
                        session_id: submission.session_id.clone(),
                        generation: submission.generation,
                        state: HarnessDeliveryState::NativeAccepted,
                        native_request_id: Some("native-request".into()),
                    },
                }
            }
            _ => HarnessServiceResponseKind::Failure {
                response: HarnessFailure::Unsupported,
            },
        };
        Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: HarnessOperation::Submit,
            kind,
        })
    }
}

fn steer(owner: &HarnessOwner, id: &str, turn: &str) -> HarnessSubmission {
    HarnessSubmission {
        submission_id: id.into(),
        placement: HarnessPlacement::Steer {
            expected_native_turn_id: turn.into(),
        },
        ..input(owner)
    }
}

#[tokio::test]
async fn declared_steering_is_routed_and_the_plugin_enforces_its_constraint() {
    // Supported, and constrained to an exact native turn (Codex-style).
    for support in [
        HarnessSupportLevel::Supported,
        HarnessSupportLevel::Constrained,
    ] {
        let mut store = Store::new();
        store.steering_support = support;
        let owner = store.owner.clone();
        let plugin = SteeringPlugin {
            steerable_turn: Some("turn-7"),
            ..SteeringPlugin::default()
        };
        let runtime = ManagedHarnessRuntime::new(store, plugin.clone());
        let accepted = runtime
            .submit(&owner, steer(&owner, "steer", "turn-7"))
            .await
            .unwrap();
        assert!(matches!(
            accepted.kind,
            HarnessServiceResponseKind::Receipt {
                response: HarnessReceipt {
                    state: HarnessDeliveryState::NativeAccepted,
                    ..
                }
            }
        ));
        let mismatched = runtime
            .submit(&owner, steer(&owner, "stale-steer", "turn-6"))
            .await
            .unwrap();
        assert!(matches!(
            mismatched.kind,
            HarnessServiceResponseKind::Failure {
                response: HarnessFailure::Unsupported
            }
        ));
        assert_eq!(plugin.delivered.lock().unwrap().len(), 1);
    }

    // Constrained, but the plugin has no mid-turn input: it refuses, nothing is queued.
    let mut store = Store::new();
    store.steering_support = HarnessSupportLevel::Constrained;
    let owner = store.owner.clone();
    let plugin = SteeringPlugin::default();
    let runtime = ManagedHarnessRuntime::new(store, plugin.clone());
    let refused = runtime
        .submit(&owner, steer(&owner, "steer", "turn-7"))
        .await
        .unwrap();
    assert!(matches!(
        refused.kind,
        HarnessServiceResponseKind::Failure {
            response: HarnessFailure::Unsupported
        }
    ));
    assert!(plugin.delivered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn undeclared_steering_never_reaches_the_plugin() {
    for support in [
        HarnessSupportLevel::Unsupported,
        HarnessSupportLevel::Unknown,
    ] {
        let mut store = Store::new();
        store.steering_support = support;
        let owner = store.owner.clone();
        let native = LostAck::default();
        let runtime = ManagedHarnessRuntime::new(store.clone(), native.clone());
        assert_eq!(
            runtime
                .submit(&owner, steer(&owner, "steer", "turn-7"))
                .await
                .unwrap_err(),
            ManagedHarnessError::Unsupported
        );
        assert_eq!(native.0.load(Ordering::SeqCst), 0);
        assert!(store.claims.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn unavailable_interrupt_still_revokes_assistance_without_claim_or_native_ack() {
    for support in [
        HarnessSupportLevel::Unsupported,
        HarnessSupportLevel::Unknown,
    ] {
        let mut store = Store::new();
        store.interrupt_support = support;
        let owner = store.owner.clone();
        let native = LostAck::default();
        let runtime = ManagedHarnessRuntime::new(store.clone(), native.clone());
        assert_eq!(
            runtime.cancel(&owner, "cancel".into()).await.unwrap_err(),
            ManagedHarnessError::Unsupported
        );
        assert_eq!(store.revocations.load(Ordering::SeqCst), 1);
        assert!(store.claims.lock().unwrap().is_empty());
        assert_eq!(native.0.load(Ordering::SeqCst), 0);
        let mut stale = owner;
        stale.generation += 1;
        assert_eq!(
            runtime
                .cancel(&stale, "cancel-stale".into())
                .await
                .unwrap_err(),
            ManagedHarnessError::StaleOwner
        );
        assert_eq!(store.revocations.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn interruption_uncertainty_does_not_become_settlement_or_repeat_signal() {
    for support in [
        HarnessSupportLevel::Supported,
        HarnessSupportLevel::Constrained,
    ] {
        let mut store = Store::new();
        store.interrupt_support = support;
        let owner = store.owner.clone();
        let native = LostAck::default();
        let runtime = ManagedHarnessRuntime::new(store, native.clone());
        assert_eq!(
            runtime.cancel(&owner, "cancel".into()).await.unwrap_err(),
            ManagedHarnessError::Uncertain
        );
        assert_eq!(
            runtime.cancel(&owner, "cancel".into()).await.unwrap_err(),
            ManagedHarnessError::Uncertain
        );
        assert_eq!(native.0.load(Ordering::SeqCst), 1);
    }
}

#[derive(Clone)]
struct SelectedAck(Arc<AtomicUsize>);
impl ManagedHarnessTransport for SelectedAck {
    async fn invoke(
        &self,
        _: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        tokio::task::yield_now().await;
        panic!("selected Open must never use legacy transport")
    }
    async fn invoke_selected(
        &self,
        request: &HarnessModelsRequest,
    ) -> Result<HarnessModelsResponse, ManagedHarnessError> {
        tokio::task::yield_now().await;
        self.0.fetch_add(1, Ordering::SeqCst);
        let HarnessModelsRequestKind::OpenSelected { open, selection } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        Ok(HarnessModelsResponse {
            schema_version: request.schema_version,
            request_id: request.request_id.clone(),
            instance_id: request.instance.instance_id.clone(),
            kind: HarnessModelsResponseKind::Selected {
                target: HarnessSessionTarget::Prepared {
                    session: HarnessPreparedSession {
                        open_id: open.open_id.clone(),
                        session_id: open.session_id.clone(),
                        instance_id: request.instance.instance_id.clone(),
                        generation: open.generation,
                        native_version: "1".into(),
                        requested_native_session_id: None,
                    },
                },
                evidence: HarnessModelEvidence {
                    requested_model_id: selection.model_id.clone(),
                    effective_model_id: None,
                },
            },
        })
    }
}

#[tokio::test]
async fn selected_open_exact_completed_retry_returns_evidence_without_transport() {
    let store = Store::new();
    let owner = store.owner.clone();
    let selected = store.load(&owner).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = ManagedHarnessRuntime::new(store.clone(), SelectedAck(Arc::clone(&calls)));
    let mut request = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "selected-open".into(),
        instance: selected.instance,
        kind: HarnessModelsRequestKind::OpenSelected {
            open: Box::new(HarnessOpenRequest {
                context: None,
                open_id: "selected-open".into(),
                session_id: owner.session_id.to_string(),
                generation: owner.generation,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            }),
            selection: HarnessModelSelection {
                model_id: "exact-model".into(),
            },
        },
    };
    let first = runtime.open_selected(&owner, &request).await.unwrap();
    let retry = runtime.open_selected(&owner, &request).await.unwrap();
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(&retry).unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    if let HarnessModelsRequestKind::OpenSelected { selection, .. } = &mut request.kind {
        selection.model_id = "replacement".into();
    }
    assert!(matches!(
        runtime.open_selected(&owner, &request).await,
        Err(ManagedHarnessError::Conflict)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn selected_open_failed_delivery_is_not_replayed_or_replaced() {
    let store = Store::new();
    let owner = store.owner.clone();
    let selected = store.load(&owner).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = ManagedHarnessRuntime::new(store.clone(), LostAck(Arc::clone(&calls)));
    let request = HarnessModelsRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "selected-open".into(),
        instance: selected.instance,
        kind: HarnessModelsRequestKind::OpenSelected {
            open: Box::new(HarnessOpenRequest {
                context: None,
                open_id: "selected-open".into(),
                session_id: owner.session_id.to_string(),
                generation: owner.generation,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            }),
            selection: HarnessModelSelection {
                model_id: "exact-model".into(),
            },
        },
    };
    assert!(matches!(
        runtime.open_selected(&owner, &request).await,
        Err(ManagedHarnessError::Uncertain)
    ));
    assert!(matches!(
        runtime.open_selected(&owner, &request).await,
        Err(ManagedHarnessError::Uncertain)
    ));
    let mut conflicting = request;
    if let HarnessModelsRequestKind::OpenSelected { selection, .. } = &mut conflicting.kind {
        selection.model_id = "different-model".into();
    }
    assert!(matches!(
        runtime.open_selected(&owner, &conflicting).await,
        Err(ManagedHarnessError::Conflict)
    ));
    // Selected failure never invokes the legacy transport entry point.
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.claims.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn offline_history_and_invalid_bounds_never_contact_native() {
    let store = Store::new();
    let owner = store.owner.clone();
    let native = LostAck::default();
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    assert!(runtime.history(owner.session_id, None, 8).await.is_ok());
    assert_eq!(
        runtime
            .history(owner.session_id, None, 0)
            .await
            .unwrap_err(),
        ManagedHarnessError::Invalid
    );
    assert_eq!(
        runtime
            .history(owner.session_id, None, 129)
            .await
            .unwrap_err(),
        ManagedHarnessError::Invalid
    );
    assert_eq!(native.0.load(Ordering::SeqCst), 0);
}

/// A plugin whose native agent holds one tool call back until a request carries its verdict.
#[derive(Clone, Default)]
struct HeldCall(Arc<Mutex<Vec<Vec<HarnessNativeVerdict>>>>);
impl ManagedHarnessTransport for HeldCall {
    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        std::future::ready(()).await;
        let HarnessRequestKind::Observe { request: observe } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        let judged = {
            let mut received = self.0.lock().unwrap();
            received.push(observe.native_verdicts.clone());
            received.iter().any(|verdicts| !verdicts.is_empty())
        };
        let mut page = Store::new()
            .history(SessionId::new(), None, 1)
            .await
            .unwrap();
        if !judged {
            page.native_calls.push(HarnessNativeCall {
                call_id: "call".into(),
                tool_name: "Bash".into(),
                input_json: "{}".into(),
            });
        }
        Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: HarnessOperation::Observe,
            kind: HarnessServiceResponseKind::Observations { response: page },
        })
    }
}

#[tokio::test]
async fn the_next_request_carries_the_verdict_for_a_held_native_call() {
    let store = Store::new();
    let owner = store.owner.clone();
    let native = HeldCall::default();
    let runtime = ManagedHarnessRuntime::new(store, native.clone());
    for (poll, waits) in [("first", true), ("second", false), ("third", false)] {
        let page = runtime
            .observe(&owner, poll.into(), None, 1, 0)
            .await
            .unwrap();
        assert_eq!(!page.native_calls.is_empty(), waits, "{poll}");
    }
    let received = native.0.lock().unwrap().clone();
    // A store without rules has the native agent ask, and never lets the call pass unjudged.
    assert_eq!(received[0], []);
    assert_eq!(received[1].len(), 1);
    assert_eq!(received[1][0].call_id, "call");
    assert_eq!(received[1][0].decision, HarnessNativeVerdictKind::Ask);
    assert_eq!(received[2], []);
}
