//! Native session application. It is deliberately separate from model-turn scheduling.

use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessControlRequest, HarnessFailure, HarnessInspection,
    HarnessObservationPage, HarnessObserveRequest, HarnessOpenRequest, HarnessOperation,
    HarnessReconcileRequest, HarnessReconciliation, HarnessRequest, HarnessRequestKind,
    HarnessResponse, HarnessServiceResponse, HarnessServiceResponseKind, HarnessSessionSetting,
    HarnessSessionTarget, HarnessSubmission, HarnessSupportLevel, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_OBSERVATIONS,
};
use bcode_session_models::SessionId;

use super::{
    ManagedHarnessError, policy,
    store::{DeliveryClaim, HarnessOwner, ManagedHarnessStore, ManagedSession},
    transport::{HarnessPluginTransport, ManagedHarnessTransport},
};

/// Preserve normalized native refusal semantics on the read-only observation path.
///
/// A lost native process is not evidence that an enabled plugin disappeared, nor permission
/// to reconstruct a prepared transport. Mutation failure handling remains uncertainty-fenced.
const fn observation_failure(failure: HarnessFailure) -> ManagedHarnessError {
    match failure {
        HarnessFailure::Unsupported | HarnessFailure::Authentication | HarnessFailure::Policy => {
            ManagedHarnessError::Unsupported
        }
        HarnessFailure::InvalidRequest => ManagedHarnessError::Invalid,
        HarnessFailure::Unavailable => ManagedHarnessError::Unavailable,
        HarnessFailure::StaleGeneration => ManagedHarnessError::StaleOwner,
        HarnessFailure::Conflict => ManagedHarnessError::Conflict,
        HarnessFailure::Uncertain => ManagedHarnessError::Uncertain,
    }
}

/// One application boundary shared by interactive and delegated callers.
///
/// Construct only after ordinary caller admission; the store independently verifies durable owner.
pub struct ManagedHarnessRuntime<S, T = HarnessPluginTransport> {
    store: S,
    transport: T,
    activity: super::activity::NativeActivity,
    approvals: std::sync::Arc<super::native_approvals::NativeApprovals>,
    /// Where a reached usage limit is noted, if anywhere.
    limits: Option<std::sync::Arc<crate::usage_limits::UsageLimits>>,
    /// Status of the last page committed per session, so an idle poll that changes nothing
    /// is not written to history.
    committed_status: std::sync::Mutex<
        std::collections::BTreeMap<SessionId, bcode_harness_models::HarnessExecutionStatus>,
    >,
    /// Identity of the last page per session recorded with a notice in place of a refused
    /// observation, as its adapter offered it. The adapter releases a page only for the digest
    /// it offered. The adapter's connection ends with this daemon, so this is not persisted.
    replaced_pages: std::sync::Mutex<
        std::collections::BTreeMap<SessionId, bcode_harness_models::HarnessRetentionPage>,
    >,
    /// Verdicts per session for native calls of its last page, which the next request carries.
    /// The plugin offers a call again until it has its verdict, so a lost one is only made anew.
    native_verdicts: std::sync::Mutex<
        std::collections::BTreeMap<SessionId, Vec<bcode_harness_models::HarnessNativeVerdict>>,
    >,
}

/// Whether the native agent took the answer that `response` is the reply to.
const fn taken(response: &HarnessServiceResponse) -> bool {
    !matches!(response.kind, HarnessServiceResponseKind::Failure { .. })
}

impl<S: ManagedHarnessStore, T: ManagedHarnessTransport> ManagedHarnessRuntime<S, T> {
    /// Bind canonical persistence and selected-plugin transport. No native process is started.
    #[must_use]
    pub fn new(store: S, transport: T) -> Self {
        Self {
            store,
            transport,
            activity: super::activity::NativeActivity::new(),
            approvals: std::sync::Arc::default(),
            limits: None,
            committed_status: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            replaced_pages: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            native_verdicts: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Note in `limits` when a usage limit ends a turn.
    #[must_use]
    pub fn with_usage_limits(
        mut self,
        limits: std::sync::Arc<crate::usage_limits::UsageLimits>,
    ) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Managed sessions with live native foreground or unsettled background work, derived
    /// from committed canonical evidence. Idle shutdown must not stop such a session.
    #[must_use]
    pub fn busy_native_sessions(&self) -> usize {
        self.activity.busy_sessions()
    }

    /// The sessions that [`Self::busy_native_sessions`] counts, as far as they are known.
    #[must_use]
    pub fn busy_native_session_ids(&self) -> Vec<SessionId> {
        self.activity.busy_session_ids()
    }

    /// Whether `session` has live native work by its committed evidence.
    #[must_use]
    pub fn native_session_busy(&self, session: SessionId) -> bool {
        self.activity.busy(session)
    }

    /// What `session` does by its committed evidence: it runs, or waits for an answer.
    #[must_use]
    pub fn native_session_states(
        &self,
        session: SessionId,
    ) -> Vec<bcode_session_models::SessionActivityState> {
        self.activity.states(session)
    }

    /// Every native request that waits for the user's answer, by session.
    #[must_use]
    pub fn native_requests(
        &self,
    ) -> Vec<(
        SessionId,
        std::sync::Arc<bcode_harness_models::HarnessInteraction>,
    )> {
        self.activity.requests()
    }

    /// Requests of `session` whose recorded answer did not reach the native agent for certain.
    #[must_use]
    pub fn lost_answers(
        &self,
        session: SessionId,
    ) -> Vec<std::sync::Arc<bcode_harness_models::HarnessInteraction>> {
        self.activity.lost_answers(session)
    }

    /// Reserve a waiting request for one answer; `None` when it does not wait for one.
    pub fn reserve_answer(
        &self,
        session: SessionId,
        request_id: &str,
    ) -> Option<super::activity::Reservation<'_>> {
        self.activity.reserve(session, request_id)
    }

    /// The host's decision for `request_id` was not sent yet, so the user may answer too.
    pub fn native_decision_undelivered(&self, session: SessionId, request_id: &str) {
        self.activity.undelivered(session, request_id);
    }

    /// The session stepped out of permission bypass: what bypass approved and was not sent yet is
    /// the user's to answer.
    pub fn revoke_bypass_approvals(&self, session: SessionId) {
        for request_id in self.approvals.revoke_bypass(session) {
            self.activity.undelivered(session, &request_id);
        }
    }

    /// The host's decisions for native approvals whose answer is not recorded yet.
    #[must_use]
    pub fn native_approvals(&self) -> &super::native_approvals::NativeApprovals {
        &self.approvals
    }

    /// Whether new input for `session` must wait: a native foreground turn is running, or its
    /// native process is gone until the conversation is resumed.
    pub fn holds_input(&self, session: SessionId) -> bool {
        self.activity.holds_input(session)
    }

    /// Counts the evidence about native turns of `session`: while it stays the same, an agent that
    /// refused input as busy would refuse it again.
    pub fn turn_evidence(&self, session: SessionId) -> u64 {
        self.activity.turn_evidence(session)
    }

    /// What it means that the turn of `session` shows no end.
    pub fn silence(&self, session: SessionId) -> super::activity::Silence {
        self.activity.silence(session)
    }

    /// In what time the agent of `session` has to show a turn, when it agreed to stop.
    pub fn silence_due(&self, session: SessionId) -> Option<std::time::Duration> {
        self.activity.silence_due(session)
    }

    /// Take the turn of `session` for ended when its agent agreed to stop and showed nothing of a
    /// turn since. Whether that is so.
    pub fn presume_rest(&self, session: SessionId) -> bool {
        self.activity.presume_rest(session)
    }

    /// Since when all that is known of the agent of `session` is that it refused a message as busy.
    pub fn only_refuses(&self, session: SessionId) -> Option<std::time::Instant> {
        self.activity.only_refuses(session)
    }

    /// Whether `session` is at rest only by [`Self::presume_rest`].
    pub fn presumed_at_rest(&self, session: SessionId) -> bool {
        self.activity.presumed(session)
    }

    /// Verify an admitted full owner while retaining a real canonical lease for the check.
    /// Every operation reacquires and holds that lease through native I/O and commit.
    /// # Errors
    /// Rejects stale/foreign owner identity and unavailable canonical selection.
    pub async fn verify_owner(&self, owner: &HarnessOwner) -> Result<(), ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        self.store.load(owner).await.map(|_| ())
    }

    fn build_request(
        owner: &HarnessOwner,
        session: &ManagedSession,
        request_id: String,
        kind: HarnessRequestKind,
    ) -> Result<HarnessRequest, ManagedHarnessError> {
        session
            .instance
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        if owner.generation == 0
            || [&owner.artifact_id, &owner.daemon_id].iter().any(|id| {
                id.is_empty() || id.len() > MAX_HARNESS_ID_BYTES || id.chars().any(char::is_control)
            })
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        if let Some(target) = &session.target {
            target
                .validate_owner(&owner.session_id.to_string(), owner.generation)
                .map_err(|_| ManagedHarnessError::StaleOwner)?;
        }
        if let Some(binding) = &session.binding {
            binding
                .validate_owner(&owner.session_id.to_string(), owner.generation)
                .map_err(|_| ManagedHarnessError::StaleOwner)?;
        }
        // Recheck the binding after assembling an operation. No caller may race a changed
        // association and deliver against the stale native identity from its earlier load.
        let supplied_target = match &kind {
            HarnessRequestKind::Submit { target, .. }
            | HarnessRequestKind::Respond { target, .. } => Some(target),
            HarnessRequestKind::Observe { request: value } => Some(&value.target),
            HarnessRequestKind::Interrupt { request: value }
            | HarnessRequestKind::Close { request: value } => Some(&value.target),
            HarnessRequestKind::Configure { request: value } => Some(&value.target),
            _ => None,
        };
        if supplied_target.is_some_and(|target| session.target.as_ref() != Some(target)) {
            return Err(ManagedHarnessError::Conflict);
        }
        let request = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id,
            instance: session.instance.clone(),
            kind,
        };
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        Ok(request)
    }

    async fn request(
        &self,
        owner: &HarnessOwner,
        request_id: String,
        kind: HarnessRequestKind,
    ) -> Result<(ManagedSession, HarnessRequest), ManagedHarnessError> {
        let session = self.store.load(owner).await?;
        let request = Self::build_request(owner, &session, request_id, kind)?;
        Ok((session, request))
    }

    async fn native(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let response = self.transport.invoke(request).await?;
        response
            .validate_for(request)
            .map_err(|error| {
                tracing::warn!(target: "bcode_server::harness", stage = "native_response_contract", operation = request.kind.operation().as_str(), category = ?error, "managed native response rejected");
                ManagedHarnessError::Invalid
            })?;
        Ok(response)
    }

    async fn mutate(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let assistance = self.store.assistance_guard(owner, request).await?;
        self.mutate_guarded(owner, request, assistance).await
    }

    async fn mutate_guarded(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
        _assistance: Box<dyn Send + Sync>,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        match self.store.claim(owner, request).await? {
            DeliveryClaim::Recorded(response) => {
                response
                    .validate_for(request)
                    .map_err(|_| ManagedHarnessError::Conflict)?;
                return Ok(*response);
            }
            DeliveryClaim::Uncertain => return Err(ManagedHarnessError::Uncertain),
            DeliveryClaim::New => {}
        }
        let submitting = match &request.kind {
            HarnessRequestKind::Submit { submission, .. } => Some(
                self.activity
                    .submitting(owner.session_id, &submission.submission_id),
            ),
            _ => None,
        };
        // A cancelled/dropped future still leaves the durable claim. It never grants retry.
        let Ok(response) = self.native(request).await else {
            let _ = self.store.uncertain(owner, request).await;
            return Err(ManagedHarnessError::Uncertain);
        };
        if let (
            HarnessRequestKind::Submit { submission, .. },
            HarnessServiceResponseKind::Receipt { response: receipt },
        ) = (&request.kind, &response.kind)
            && policy::receipt(submission, receipt).is_err()
        {
            let _ = self.store.uncertain(owner, request).await;
            return Err(ManagedHarnessError::Uncertain);
        }
        if self.store.commit(owner, request, &response).await.is_err() {
            let _ = self.store.uncertain(owner, request).await;
            return Err(ManagedHarnessError::Uncertain);
        }
        match (&request.kind, &response.kind) {
            (
                HarnessRequestKind::Submit { .. },
                HarnessServiceResponseKind::Receipt { response: receipt },
            ) => {
                use bcode_harness_models::HarnessDeliveryState::{Rejected, Uncertain};
                match (submitting, receipt.state) {
                    (Some(submitting), Rejected) => submitting.refused(),
                    (Some(submitting), state) => submitting.sent(state == Uncertain),
                    (None, _) => {}
                }
            }
            // An agent that is busy, or of which nothing is known, is not at rest as before.
            (
                HarnessRequestKind::Submit { .. },
                HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Conflict,
                },
            ) => {
                drop(submitting);
                self.activity.refused_as_busy(owner.session_id);
            }
            (
                HarnessRequestKind::Submit { .. },
                HarnessServiceResponseKind::Failure { response: failure },
            ) if !matches!(failure, HarnessFailure::Uncertain) => {
                if let Some(submitting) = submitting {
                    submitting.refused();
                }
            }
            (HarnessRequestKind::Close { .. }, HarnessServiceResponseKind::Acknowledged { .. }) => {
                self.activity.closed(owner.session_id);
                self.approvals.closed(owner.session_id);
            }
            _ => {}
        }
        Ok(response)
    }

    /// Inspect selected executable/config provenance under verified ownership without starting a turn.
    /// # Errors
    /// Rejects unavailable plugins, wrong namespace, malformed capabilities and stale ownership.
    pub async fn inspect(
        &self,
        owner: &HarnessOwner,
        request_id: String,
    ) -> Result<HarnessInspection, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        let (_, request) = self
            .request(owner, request_id, HarnessRequestKind::Inspect)
            .await?;
        let response = self.native(&request).await?;
        let HarnessServiceResponseKind::Inspection {
            response: inspection,
        } = response.kind
        else {
            return Err(ManagedHarnessError::Unavailable);
        };
        Ok(inspection)
    }

    /// Deliver an exact selected Open under a selected canonical claim, never a legacy claim.
    /// # Errors
    /// Rejects invalid ownership, unsupported persistence, conflicts and ambiguous delivery.
    pub async fn open_selected(
        &self,
        owner: &HarnessOwner,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError> {
        use super::store::SelectedDeliveryClaim;
        use bcode_harness_models::{HarnessModelsRequestKind, HarnessModelsResponseKind};
        request
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let HarnessModelsRequestKind::OpenSelected { open, .. } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        if open.resume.is_some() || open.parent_assistance.is_some() {
            return Err(ManagedHarnessError::Unsupported);
        }
        if open.session_id != owner.session_id.to_string() || open.generation != owner.generation {
            return Err(ManagedHarnessError::StaleOwner);
        }
        let _ownership = self.store.acquire(owner).await?;
        let selected = self.store.load(owner).await?;
        if selected.instance != request.instance {
            return Err(ManagedHarnessError::Conflict);
        }
        match self.store.claim_selected(owner, request).await? {
            SelectedDeliveryClaim::Recorded(response) => {
                response
                    .validate_for(request)
                    .map_err(|_| ManagedHarnessError::Conflict)?;
                return Ok(*response);
            }
            SelectedDeliveryClaim::Uncertain => return Err(ManagedHarnessError::Uncertain),
            SelectedDeliveryClaim::New => {}
        }
        // Only the exact selected claim above authorizes this extension. Cancellation or a
        // dropped future leaves the claim non-replayable even if uncertainty append fails.
        let response = self.transport.invoke_selected(request).await;
        let response = match response {
            Ok(response)
                if response.validate_for(request).is_ok()
                    && matches!(
                        &response.kind,
                        HarnessModelsResponseKind::Selected { .. }
                            | HarnessModelsResponseKind::Failure { .. }
                    ) =>
            {
                response
            }
            _ => {
                let _ = self.store.uncertain_selected(owner, request).await;
                return Err(ManagedHarnessError::Uncertain);
            }
        };
        if self
            .store
            .commit_selected(owner, request, &response)
            .await
            .is_err()
        {
            let _ = self.store.uncertain_selected(owner, request).await;
            return Err(ManagedHarnessError::Uncertain);
        }
        Ok(response)
    }

    /// Open native execution for an already-created ordinary top-level or child Bcode session.
    /// Caller creation must use the existing session application and immutable parent contract.
    /// # Errors
    /// Rejects foreign generations, conflicting open IDs and ambiguous prior creation delivery.
    pub async fn open(
        &self,
        owner: &HarnessOwner,
        open: HarnessOpenRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.open_admitted(owner, open, false).await
    }

    // Only explicit application recovery may use a per-intent native constraint receipt.
    // The canonical store requires this exact CAS-published prepared_open; this is not
    // a blanket promotion of Constrained resume capability for ordinary Open calls.
    pub(crate) async fn open_validated_recovery(
        &self,
        owner: &HarnessOwner,
        open: HarnessOpenRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        if open.resume.is_none() || !crate::harness::recovery_published() {
            return Err(ManagedHarnessError::Unsupported);
        }
        self.open_admitted(owner, open, true).await
    }

    async fn open_admitted(
        &self,
        owner: &HarnessOwner,
        open: HarnessOpenRequest,
        constraints_validated: bool,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        if open.session_id != owner.session_id.to_string() || open.generation != owner.generation {
            return Err(ManagedHarnessError::StaleOwner);
        }
        let (session, request) = self
            .request(
                owner,
                open.open_id.clone(),
                HarnessRequestKind::Open { request: open },
            )
            .await?;
        let HarnessRequestKind::Open { request: open } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        if let Some(resume) = &open.resume
            && ((!constraints_validated
                && session.target.as_ref()
                    != Some(&HarnessSessionTarget::Confirmed {
                        session: resume.clone(),
                    }))
                || (constraints_validated && session.target.is_some())
                || session.binding.as_ref() != Some(resume))
        {
            return Err(ManagedHarnessError::Conflict);
        }
        if open.resume.is_some()
            && session.capabilities.resume.support != HarnessSupportLevel::Supported
            && !(constraints_validated
                && session.capabilities.resume.support == HarnessSupportLevel::Constrained)
        {
            return Err(ManagedHarnessError::Unsupported);
        }
        self.mutate(owner, &request).await
    }

    /// Submit retained text or steer an exact native turn; never enters Bcode's model loop.
    /// # Errors
    /// Rejects stale ownership, unsupported steering, conflicting IDs or uncertain delivery.
    pub async fn submit(
        &self,
        owner: &HarnessOwner,
        submission: HarnessSubmission,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _model = super::application::model_guard(owner)?.lock_owned().await;
        let _ownership = self.store.acquire(owner).await?;
        let session = self.store.load(owner).await?;
        let target = session.target.ok_or(ManagedHarnessError::Conflict)?;
        policy::submission(&target, &session.capabilities, &submission)?;
        if let Some(model_id) = session.resume_model
            && matches!(
                session.capabilities.model_switch.support,
                HarnessSupportLevel::Supported | HarnessSupportLevel::Constrained
            )
        {
            // Only a committed temporary refusal advances this identity. The prompt
            // has no claim yet, even if the control's delivery became uncertain.
            let id = bcode_session_models::external_harness::restore_model_mutation_id(
                owner.generation,
                session.restore_retry_after,
            );
            let restored = self
                .configure_owned(owner, id, HarnessSessionSetting::Model { model_id })
                .await
                .map_err(|error| match error {
                    ManagedHarnessError::Uncertain | ManagedHarnessError::Deadline => {
                        ManagedHarnessError::ModelRestore
                    }
                    other => other,
                })?;
            match restored.kind {
                HarnessServiceResponseKind::Acknowledged { .. } => {}
                HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Conflict,
                } => {
                    self.activity.refused_as_busy(owner.session_id);
                    return Ok(HarnessServiceResponse {
                        schema_version: HARNESS_SCHEMA_VERSION,
                        request_id: submission.submission_id,
                        operation: HarnessOperation::Submit,
                        kind: restored.kind,
                    });
                }
                HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Unavailable,
                } => {
                    return Err(ManagedHarnessError::RestoreUnavailable);
                }
                _ => return Err(ManagedHarnessError::ModelRestore),
            }
        }
        let (_, request) = self
            .request(
                owner,
                submission.submission_id.clone(),
                HarnessRequestKind::Submit { target, submission },
            )
            .await?;
        self.mutate(owner, &request).await
    }

    /// Record that the submission in `request` is refused, without giving it to the plugin.
    /// # Errors
    /// Rejects stale ownership, conflicting IDs and storage that cannot record the refusal.
    pub(crate) async fn refuse(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
        refusal: HarnessFailure,
    ) -> Result<(), ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        // Any other claim says that history tells of this request already.
        if !matches!(self.store.claim(owner, request).await?, DeliveryClaim::New) {
            return Ok(());
        }
        let response = HarnessServiceResponse {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: request.kind.operation(),
            kind: HarnessServiceResponseKind::Failure { response: refusal },
        };
        self.store.commit(owner, request, &response).await
    }

    /// Respond to the exact outstanding question, approval or assistance request.
    /// Parentage is not admission; store claim atomically consumes the interaction.
    /// # Errors
    /// Rejects stale/resolved requests, wrong response types and uncertain prior delivery.
    pub async fn respond(
        &self,
        owner: &HarnessOwner,
        response: HarnessResponse,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        let session = self.store.load(owner).await?;
        let target = session.target.ok_or(ManagedHarnessError::Conflict)?;
        let (_, request) = self
            .request(
                owner,
                response.response_id.clone(),
                HarnessRequestKind::Respond {
                    target: target.clone(),
                    response,
                },
            )
            .await?;
        let HarnessRequestKind::Respond { response, .. } = &request.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        let interaction = match self.store.interaction(owner, &response.request_id).await {
            Ok(interaction) => interaction,
            Err(ManagedHarnessError::Conflict) => {
                // A response claim consumes the pending interaction, including when native
                // delivery or its acknowledgement is uncertain. Compare the exact retained
                // request before interpreting its absence as a conflicting new response.
                // The actor checks existing claims BEFORE new-claim interaction validation.
                // This branch never dispatches, even if a noncanonical store returns New.
                let retained = match self.store.claim(owner, &request).await {
                    Ok(DeliveryClaim::Recorded(recorded)) => recorded
                        .validate_for(&request)
                        .map(|()| *recorded)
                        .map_err(|_| ManagedHarnessError::Conflict),
                    Ok(DeliveryClaim::Uncertain | DeliveryClaim::New) => {
                        Err(ManagedHarnessError::Uncertain)
                    }
                    Err(error) => Err(error),
                };
                // Whatever this answer meets, the request is consumed and takes no other.
                if retained.as_ref().is_ok_and(taken) {
                    self.activity
                        .answered(owner.session_id, &response.request_id);
                } else {
                    self.activity
                        .consumed(owner.session_id, &response.request_id);
                }
                return retained;
            }
            Err(error) => return Err(error),
        };
        policy::response(&target, &interaction, response)?;
        // The last moment before the answer is claimed: the session may have left bypass while
        // this answer waited for its turn.
        if self.approvals.is_revoked(
            owner.session_id,
            &interaction.request_id,
            &response.response_id,
        ) {
            return Err(ManagedHarnessError::Unsupported);
        }
        let _delivery = self
            .activity
            .deliver(owner.session_id, &interaction.request_id);
        let answered = self.mutate(owner, &request).await;
        match &answered {
            Ok(response) if taken(response) => self
                .activity
                .answered(owner.session_id, &interaction.request_id),
            Ok(_) | Err(ManagedHarnessError::Uncertain) => self
                .activity
                .lost(owner.session_id, &interaction.request_id),
            // It came before the claim, which leaves the request to be answered.
            Err(_) => {}
        }
        answered
    }

    /// Note a usage limit that ended a turn, and that a later turn went on.
    async fn note_limits(
        &self,
        owner: &HarnessOwner,
        auth: &bcode_harness_models::HarnessAuthBinding,
        observations: &[bcode_harness_models::HarnessObservation],
    ) {
        let Some(limits) = &self.limits else {
            return;
        };
        let position = if crate::usage_limits::reached(observations).is_none() {
            None
        } else if self.store.waits_for_limits(owner).await {
            self.store.history_position(owner).await
        } else {
            return;
        };
        let now = crate::current_unix_millis();
        limits.observed(owner.session_id, auth, observations, position, now);
    }

    /// Observe one bounded live page, persisting normalized observations before returning them.
    /// Native tools/subagents are inert evidence; idle/results never complete an assignment.
    /// # Errors
    /// Rejects gaps in authority, malformed pages, capability violations or unavailable plugins.
    pub async fn observe(
        &self,
        owner: &HarnessOwner,
        request_id: String,
        after: Option<String>,
        limit: u16,
        wait_millis: u32,
    ) -> Result<HarnessObservationPage, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        let session = self.store.load(owner).await?;
        let target = session
            .target
            .clone()
            .ok_or(ManagedHarnessError::Conflict)?;
        let previous_after = after.clone();
        let mut retention = self
            .store
            .retention_context(owner, &target, previous_after.as_deref())
            .await?;
        self.acknowledge_as_offered(owner.session_id, retention.as_mut());
        let had_retention = retention.as_ref().is_some_and(|context| {
            context.acknowledgment.is_some() || !context.hydration.is_empty()
        });
        let request = Self::build_request(
            owner,
            &session,
            request_id,
            HarnessRequestKind::Observe {
                request: HarnessObserveRequest {
                    target: target.clone(),
                    retention,
                    after,
                    limit,
                    wait_millis,
                    native_verdicts: self.take_native_verdicts(owner.session_id),
                },
            },
        )?;
        let response = self.native(&request).await.inspect_err(|error| {
            tracing::warn!(target: "bcode_server::harness", stage = "observe_native", category = %error, "managed observation stage failed");
        })?;
        if let HarnessServiceResponseKind::Failure { response: failure } = &response.kind {
            tracing::warn!(target: "bcode_server::harness", stage = "observe_native_failure", category = ?failure, "managed observation stage failed");
            return Err(observation_failure(*failure));
        }
        let HarnessServiceResponseKind::Observations { response: mut page } = response.kind else {
            tracing::warn!(target: "bcode_server::harness", stage = "observe_response_family", "managed observation stage failed");
            return Err(ManagedHarnessError::Unavailable);
        };
        for observation in &page.observations {
            policy::observation(&target, &session.capabilities, observation).inspect_err(|error| {
                tracing::warn!(target: "bcode_server::harness", stage = "observe_policy", category = %error, "managed observation stage failed");
            })?;
        }
        // The live sidecar is transient presentation: it is never persisted and is not part of
        // the retention digest, so strip it before canonical commit. It is reattached only to
        // the in-memory result, where daemon ingestion publishes it as session live events.
        let live = std::mem::take(&mut page.live);
        let native_calls = std::mem::take(&mut page.native_calls);
        // Before the commit, so that whoever reads the page finds the wait. A page that fails to
        // commit is offered again and changes nothing then.
        self.note_limits(owner, &session.instance.auth, &page.observations)
            .await;
        let mut host_decisions = Vec::new();
        let mut approval_inputs = Vec::new();
        if self.unchanged_idle_page(
            owner.session_id,
            previous_after.as_deref(),
            had_retention,
            &page,
        ) {
            // Nothing to record: the canonical cursor stays where it was, and so does the
            // caller's.
            page.next_after.clone_from(&previous_after);
        } else {
            let committed = self
                .store
                .observation_page(owner, previous_after.as_deref(), &page, &self.approvals)
                .await?;
            host_decisions = committed.host_decisions;
            approval_inputs = std::mem::take(&mut page.approval_inputs);
            if let Ok(mut replaced) = self.replaced_pages.lock() {
                match (&committed.replaced, page.retention.take()) {
                    (Some(_), Some(offered)) => replaced.insert(owner.session_id, offered),
                    (_, offered) => {
                        page.retention = offered;
                        replaced.remove(&owner.session_id)
                    }
                };
            }
            if let Some(recorded) = committed.replaced {
                page = *recorded;
            }
            if let Ok(mut committed) = self.committed_status.lock() {
                committed.insert(owner.session_id, page.status.clone());
            }
        }
        page.live = live;
        self.judge_native_calls(owner, &native_calls).await;
        page.native_calls = native_calls;
        let native = super::activity::NativePage {
            observations: &page.observations,
            approval_inputs: &approval_inputs,
            decisions: &host_decisions,
            gap: page.completeness == bcode_harness_models::HarnessCompleteness::Gap,
            live: !page.live.is_empty(),
        };
        self.advance_activity(owner, &session.capabilities, native, &page.status);
        if !page.live.is_empty() {
            self.store.publish_live(owner, &page).await;
        }
        Ok(page)
    }

    /// Advance the live view from one committed page, and have the end of the wait for a turn
    /// announced if the page began one.
    fn advance_activity(
        &self,
        owner: &HarnessOwner,
        capabilities: &bcode_harness_models::HarnessCapabilities,
        page: super::activity::NativePage<'_>,
        status: &bcode_harness_models::HarnessExecutionStatus,
    ) {
        let turn_awaited_until =
            self.activity
                .observed(owner.session_id, capabilities, page, status);
        if let Some(until) = turn_awaited_until {
            self.store.activity_changes_at(owner, until);
        }
    }

    /// The verdicts for the native calls that the session's last page carried.
    fn take_native_verdicts(
        &self,
        session: SessionId,
    ) -> Vec<bcode_harness_models::HarnessNativeVerdict> {
        self.native_verdicts
            .lock()
            .ok()
            .and_then(|mut verdicts| verdicts.remove(&session))
            .unwrap_or_default()
    }

    /// Judge the native calls that wait, for the next request. Like live text they are transient
    /// and no part of the history.
    async fn judge_native_calls(
        &self,
        owner: &HarnessOwner,
        calls: &[bcode_harness_models::HarnessNativeCall],
    ) {
        if calls.is_empty() {
            return;
        }
        let judged = self.store.judge_native_calls(owner, calls).await;
        if let Ok(mut verdicts) = self.native_verdicts.lock() {
            verdicts.insert(owner.session_id, judged);
        }
    }

    /// Acknowledge a page recorded with a notice in place of a refused observation under the
    /// digest its adapter offered, so the adapter releases it instead of offering it forever.
    fn acknowledge_as_offered(
        &self,
        session: SessionId,
        retention: Option<&mut bcode_harness_models::HarnessRetentionContext>,
    ) {
        if let Some(ack) = retention.and_then(|context| context.acknowledgment.as_mut())
            && let Ok(replaced) = self.replaced_pages.lock()
            && let Some(offered) = replaced.get(&session)
            && offered.page_id == ack.page_id
        {
            ack.observations_digest
                .clone_from(&offered.observations_digest);
        }
    }

    /// Whether `page` carries nothing durable, keeps the exact same cursor without clearing a
    /// pending retention acknowledgment, and reports the status last committed: an idle poll
    /// result, which history does not need.
    fn unchanged_idle_page(
        &self,
        session: SessionId,
        previous_after: Option<&str>,
        had_retention: bool,
        page: &bcode_harness_models::HarnessObservationPage,
    ) -> bool {
        page.observations.is_empty()
            && page.hydration_requests.is_empty()
            && page.retention.is_none()
            && page.inventory_page.is_none()
            && page.completeness != bcode_harness_models::HarnessCompleteness::Gap
            && !had_retention
            && page.next_after.as_deref() == previous_after
            && self
                .committed_status
                .lock()
                .is_ok_and(|committed| committed.get(&session) == Some(&page.status))
    }

    /// Durably request native interruption; acknowledgement does not prove settlement/no effects.
    ///
    /// Native active-versus-settled control semantics belong to the selected plugin. Results and
    /// idle hints never justify a host-generated acknowledgement. Revoke assistance even when
    /// interruption is unsupported; revocation alone does not interrupt native execution.
    /// # Errors
    /// Rejects stale ownership, unsupported interruption and ambiguous control delivery.
    pub async fn cancel(
        &self,
        owner: &HarnessOwner,
        mutation_id: String,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.cancel_turn(owner, mutation_id, None).await
    }

    /// Like [`Self::cancel`], limited to the turn of `expected_submission_id` when given: a
    /// plugin that tracks its active submission acknowledges without native effect when another
    /// turn (or none) runs, so a stale or repeated interrupt never stops the next turn.
    /// # Errors
    /// Rejects stale ownership, unsupported interruption and ambiguous control delivery.
    pub async fn cancel_turn(
        &self,
        owner: &HarnessOwner,
        mutation_id: String,
        expected_submission_id: Option<String>,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        let session = self.store.load(owner).await?;
        // The plugin enforces native constraints (e.g. a retained active turn).
        // Permission to send an interrupt does not imply settlement.
        let interruption_supported = matches!(
            session.capabilities.interrupt.support,
            HarnessSupportLevel::Supported | HarnessSupportLevel::Constrained
        );
        let target = session.target.ok_or(ManagedHarnessError::Conflict)?;
        let (_, request) = self
            .request(
                owner,
                mutation_id.clone(),
                HarnessRequestKind::Interrupt {
                    request: HarnessControlRequest {
                        target,
                        mutation_id,
                        expected_submission_id,
                    },
                },
            )
            .await?;
        // Cancellation revokes parent assistance independently of whether this native
        // backend supports interrupt. Keep the revocation drain guard until return, and
        // do not reacquire it in mutate (canonical revocation takes an exclusive gate).
        let assistance = self.store.assistance_guard(owner, &request).await?;
        if !interruption_supported {
            return Err(ManagedHarnessError::Unsupported);
        }
        let answered = self.mutate_guarded(owner, &request, assistance).await?;
        if matches!(
            answered.kind,
            HarnessServiceResponseKind::Acknowledged { .. }
        ) {
            self.activity.stopped(owner.session_id);
        }
        Ok(answered)
    }

    /// Durably request one mid-session setting change for subsequent native turns.
    ///
    /// The canonical claim precedes native delivery exactly like interruption. Acknowledgement
    /// is not proof of native effect, and an ambiguous outcome is never replayed.
    /// # Errors
    /// Rejects stale ownership, undeclared capabilities, conflicting identities and ambiguous
    /// delivery.
    pub async fn configure(
        &self,
        owner: &HarnessOwner,
        mutation_id: String,
        setting: HarnessSessionSetting,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        // Caller-supplied controls must never advance the daemon's retry identity.
        if bcode_session_models::external_harness::is_restore_model_mutation(
            owner.generation,
            &mutation_id,
        ) {
            return Err(ManagedHarnessError::Conflict);
        }
        let _model = super::application::model_guard(owner)?.lock_owned().await;
        let _ownership = self.store.acquire(owner).await?;
        self.configure_owned(owner, mutation_id, setting).await
    }

    async fn configure_owned(
        &self,
        owner: &HarnessOwner,
        mutation_id: String,
        setting: HarnessSessionSetting,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let session = self.store.load(owner).await?;
        let target = session.target.ok_or(ManagedHarnessError::Conflict)?;
        policy::configuration(&target, &session.capabilities, &setting)?;
        let (_, request) = self
            .request(
                owner,
                mutation_id.clone(),
                HarnessRequestKind::Configure {
                    request: bcode_harness_models::HarnessConfigureRequest {
                        target,
                        mutation_id,
                        setting,
                    },
                },
            )
            .await?;
        self.mutate(owner, &request).await
    }

    /// Close native transport explicitly. It is not assignment completion or descendant cancellation.
    /// # Errors
    /// Rejects stale ownership and ambiguous prior delivery.
    pub async fn close(
        &self,
        owner: &HarnessOwner,
        mutation_id: String,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        let target = self
            .store
            .load(owner)
            .await?
            .target
            .ok_or(ManagedHarnessError::Conflict)?;
        let (_, request) = self
            .request(
                owner,
                mutation_id.clone(),
                HarnessRequestKind::Close {
                    request: HarnessControlRequest {
                        target,
                        mutation_id,
                        expected_submission_id: None,
                    },
                },
            )
            .await?;
        self.mutate(owner, &request).await
    }

    /// Read-only native reconciliation of exact retained identities. Never calls submit/open again.
    /// Daemon loss alone neither terminalizes work nor establishes that native effects were absent.
    /// # Errors
    /// Rejects unverifiable ownership, foreign binding/correlations and unavailable native evidence.
    pub async fn reconcile(
        &self,
        owner: &HarnessOwner,
        request_id: String,
        reconciliation: HarnessReconcileRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let _ownership = self.store.acquire(owner).await?;
        if reconciliation.session_id != owner.session_id.to_string()
            || reconciliation.generation != owner.generation
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        let (session, request) = self
            .request(
                owner,
                request_id,
                HarnessRequestKind::Reconcile {
                    request: reconciliation,
                },
            )
            .await?;
        let HarnessRequestKind::Reconcile {
            request: reconciliation,
        } = &request.kind
        else {
            return Err(ManagedHarnessError::Invalid);
        };
        if reconciliation.binding != session.binding {
            return Err(ManagedHarnessError::Conflict);
        }
        if let (Some(submission), Some(attempt)) =
            (&reconciliation.submission_id, &reconciliation.attempt_id)
            && self
                .store
                .receipt(owner, submission, attempt)
                .await?
                .is_none()
        {
            return Err(ManagedHarnessError::Conflict);
        }
        // Reconciliation itself is read-only. Retain its exact query before recording evidence;
        // a lost read reply may be queried again, unlike open/submit/respond/control mutations.
        match self.store.claim(owner, &request).await? {
            DeliveryClaim::Recorded(response) => {
                response
                    .validate_for(&request)
                    .map_err(|_| ManagedHarnessError::Conflict)?;
                return Ok(*response);
            }
            DeliveryClaim::New | DeliveryClaim::Uncertain => {}
        }
        let response = self.native(&request).await?;
        if let HarnessServiceResponseKind::Reconciled {
            response:
                HarnessReconciliation::Known {
                    receipt: Some(receipt),
                    ..
                }
                | HarnessReconciliation::KnownPrepared {
                    receipt: Some(receipt),
                    ..
                },
        } = &response.kind
        {
            if let Some(prior) = self
                .store
                .receipt(owner, &receipt.submission_id, &receipt.attempt_id)
                .await?
            {
                policy::transition(prior.state, receipt.state)?;
            } else {
                return Err(ManagedHarnessError::Conflict);
            }
        }
        // Commit only evidence; even NotApplied does not authorize automatic replay.
        self.store.commit(owner, &request, &response).await?;
        Ok(response)
    }

    /// Read canonical observations without requiring a running/enabled native plugin.
    /// The outer application verifies selected-location read authority.
    /// # Errors
    /// Rejects oversized pages and damaged/stale canonical projections.
    pub async fn history(
        &self,
        session_id: SessionId,
        after: Option<String>,
        limit: u16,
    ) -> Result<HarnessObservationPage, ManagedHarnessError> {
        if limit == 0
            || usize::from(limit) > MAX_HARNESS_OBSERVATIONS
            || after
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > MAX_HARNESS_ID_BYTES)
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let page = self.store.history(session_id, after, limit).await?;
        if page.observations.len() > usize::from(limit)
            || page
                .observations
                .iter()
                .any(|event| event.session_id != session_id.to_string())
        {
            return Err(ManagedHarnessError::Invalid);
        }
        let envelope = HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "canonical-history".into(),
            operation: HarnessOperation::Observe,
            kind: HarnessServiceResponseKind::Observations { response: page },
        };
        envelope
            .validate()
            .map_err(|_| ManagedHarnessError::Invalid)?;
        let HarnessServiceResponseKind::Observations { response: page } = envelope.kind else {
            return Err(ManagedHarnessError::Invalid);
        };
        Ok(page)
    }
}

#[cfg(test)]
mod observation_failure_tests {
    use super::*;

    #[test]
    fn observation_process_loss_never_becomes_plugin_discovery_failure() {
        assert_eq!(
            observation_failure(HarnessFailure::Uncertain),
            ManagedHarnessError::Uncertain
        );
        assert_eq!(
            observation_failure(HarnessFailure::StaleGeneration),
            ManagedHarnessError::StaleOwner
        );
        assert_eq!(
            observation_failure(HarnessFailure::Conflict),
            ManagedHarnessError::Conflict
        );
    }
}
