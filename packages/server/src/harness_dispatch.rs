//! Central managed-session dispatch.
//!
//! All entry points retain authenticated caller context.
//! Canonical mutation storage/admission is injected together; absence is a hard failure,
//! never an in-memory substitute or a direct native-service fallback.
pub(crate) mod follow_up;
use crate::harness::Silence;
use crate::harness::{
    HarnessOwner, HarnessPluginTransport, ManagedHarnessError, ManagedHarnessRuntime,
    ManagedHarnessStore,
};
use bcode_harness_models::{HarnessRequestKind, HarnessServiceResponse};
use bcode_ipc::{ErrorResponse, ManagedSessionRequest, ManagedSessionResponse};
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, ManagedDelegationAgent, ManagedDelegationHistoryResponse,
    ManagedSessionCall, contract, contract::client,
};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_session_models::{
    ClientId, SessionId, external_harness::ExternalHarnessTransportRelease,
};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// Sendable application operation tied to the caller/admission borrow.
pub type ManagedSessionTask<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ManagedHarnessError>> + Send + 'a>>;
type Task<'a, T> = ManagedSessionTask<'a, T>;

/// Observations per page of the daemon's watch over a delegated child.
const DELEGATED_WATCH_PAGE_LIMIT: u16 = 64;

/// Identity retained by the daemon bridge, never decoded from a plugin payload.
#[derive(Debug, Clone)]
pub enum ManagedCaller {
    /// Authenticated IPC connection.
    Client(ClientId),
    /// Tool or command invocation with its exact host-authorized session.
    Invocation {
        session_id: SessionId,
        plugin_id: String,
        invocation_id: String,
    },
    /// The delegating authority of `parent` over its managed child, after a parent tool call
    /// opened or continued that child. The daemon derives it only from an admitted
    /// [`Self::Invocation`] of the child's immutable canonical parent; it is never decoded
    /// from a request. The daemon uses it only for the child's bridged Bcode tool grant,
    /// re-admitted on every call against the child's recorded parent and workspace, so the child
    /// keeps its tools after the parent's tool call returns. It never creates a session, and what
    /// the host decides about the child's native approvals is delivered as
    /// [`Self::HostDecision`].
    ParentDelegation { parent: SessionId },
    /// The user's decision on a request that `session_id`'s native agent waits for, made by an
    /// authenticated client wherever it runs, as for Bcode's own pending permissions. The daemon
    /// derives it only from a client's answer, by the listed id or by the harness's own ids. It
    /// authorizes only that answer: every operation but `Respond` refuses it.
    Decision {
        client: ClientId,
        session_id: SessionId,
    },
    /// The host's own decision on an approval that `session_id`'s native agent asked for, which
    /// is recorded with the request. The daemon delivers it whether or not a client is attached,
    /// without credentials. It authorizes only that: every operation but answering an approval
    /// refuses it.
    HostDecision { session_id: SessionId },
}

/// A current canonical lease retained through native auth dispatch and response handling.
/// Admission must supply its real ownership guard, not a process-local lock.
pub struct ManagedAuthAdmission {
    /// Host-verified auth namespace, waiter, custody and method.
    pub scope: crate::harness_auth::VerifiedHarnessAuthScope,
    /// Exact enabled plugin/executable/config binding.
    pub instance: bcode_harness_models::HarnessInstance,
    /// Canonical ownership guard retained until this operation finishes.
    pub ownership_hold: Box<dyn Send + Sync>,
    /// Positive host evidence that this credential namespace has no unresolved native login
    /// from an earlier daemon. Ready/login-required status alone is not inactivity proof.
    pub fresh_begin_authorized: bool,
}

/// Canonical admission paired with the runtime store.
///
/// Implementations must verify active authorization, workspace and exact plugin/config
/// selection on every call. Live delivery additionally requires the current durable lease;
/// reading exact retained outcomes never transfers that lease.
/// Parent or assistance hints are never execution/response/interrupt authority. The only
/// parent-relative control is delegated control: the active authenticated tool invocation of
/// a child's immutable canonical parent session, or the [`ManagedCaller::ParentDelegation`]
/// derived from it, may address that existing managed child, subject to the same per-operation
/// policy, ownership, generation and retained-target checks.
pub trait ManagedSessionAdmission: Send + Sync {
    /// Read exact retained mutation evidence after current caller, workspace, plugin/config,
    /// parent and target-association authorization, but without acquiring a live owner.
    /// Returns only a canonical response or explicit uncertainty; this grants no execution
    /// authority. Conflicting request content and unverifiable canonical storage must fail.
    /// `None` means normal live-owner admission is still required, never permission to replay.
    ///
    /// # Errors
    /// Fails for failed authorization, conflicting request content and unverifiable storage.
    fn retained_result<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        call: &'a ManagedSessionCall,
    ) -> Task<'a, Option<HarnessServiceResponse>>;
    /// Authorize an existing operation and resolve its current durable owner. The supplied
    /// instance and any native binding must equal canonical state, not replace it.
    ///
    /// # Errors
    /// Fails when the caller is not authorized or no matching current owner can be verified.
    fn existing<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        call: &'a ManagedSessionCall,
    ) -> Task<'a, HarnessOwner>;
    /// Create an ordinary canonical top-level/child session and durable pre-open claim.
    /// Must compare the retained open ID before creating; never replay a lost native open.
    ///
    /// # Errors
    /// Fails when admission is refused, the open conflicts or the claim cannot be stored.
    fn create<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        call: &'a ManagedSessionCall,
    ) -> Task<'a, HarnessOwner>;
    /// Prepare exact selected creation with canonical conflict detection before native I/O.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when
    /// admission is refused or the creation conflicts.
    fn create_selected<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: &'a bcode_plugin_sdk::managed_session::ManagedSelectedStartRequest,
    ) -> Task<'a, HarnessOwner> {
        let _ = (caller, request);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }

    /// Resolve current auth scope from canonical bindings, not a client profile or generation.
    ///
    /// # Errors
    /// Fails when the caller is not authorized or the binding cannot be verified.
    fn auth_scope<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
        instance_id: &'a str,
    ) -> Task<'a, ManagedAuthAdmission>;

    /// Authorize an invocation-scoped read of a delegated child's retained routing evidence
    /// and canonical history. Grants no mutation, replay or transport authority.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// invocation may not read this child.
    fn delegated_read<'a>(&'a self, caller: &'a ManagedCaller, child: SessionId) -> Task<'a, ()> {
        let _ = (caller, child);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
}

/// Object-safe application adapter. Only typed managed operations cross this boundary.
pub trait ManagedSessionBackend: Send + Sync {
    /// Close only transports admitted by this daemon, preserving ambiguous delivery evidence.
    ///
    /// # Errors
    /// Fails when the transports cannot all be closed and released.
    fn shutdown(&self) -> Task<'_, ()>;
    /// Dispatch through the canonical runtime, after caller admission.
    ///
    /// # Errors
    /// Fails when admission, ownership, the request contract, storage or native delivery fails.
    fn execute<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        call: ManagedSessionCall,
    ) -> Task<'a, HarnessServiceResponse>;
    /// Deliver a resolved selected creation through canonical admission and selected claim.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when
    /// admission, the claim or delivery fails.
    fn execute_selected<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: bcode_plugin_sdk::managed_session::ManagedSelectedStartRequest,
        selection: bcode_model::execution::ResolvedExecutionModel,
    ) -> Task<'a, bcode_plugin_sdk::managed_session::ManagedSelectedStartResponse> {
        let _ = (caller, request, selection);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }

    /// Send the oldest input queued for `session_id` if its native agent is idle. Returns
    /// whether one was sent (or retired), so the caller can look again promptly.
    ///
    /// # Errors
    /// The default never fails. Implementations fail when the queue cannot be read or updated,
    /// not when sending fails.
    fn release_queued_input<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
    ) -> Task<'a, bool> {
        let _ = (caller, session_id);
        Box::pin(async { Ok(false) })
    }

    /// Hold `text` for the native agent of `session_id` as submission `submission_id`, unless the
    /// agent got that one before. Returns whether it waits now.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when another
    /// daemon owns the session, or its queue cannot be read or written.
    fn queue_input<'a>(
        &'a self,
        session_id: SessionId,
        submission_id: &'a str,
        text: &'a str,
    ) -> Task<'a, bool> {
        let _ = (session_id, submission_id, text);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }

    /// Deliver what the host decided about native approvals (by the conversation's agent policy
    /// or a permission bypass); others stay with the user. Returns whether any was answered.
    ///
    /// # Errors
    /// The default never fails. An answer that was not sent is kept for a later call (see
    /// [`Self::answer_due`]), and the user may give one meanwhile.
    fn apply_agent_policy(&self, session_id: SessionId) -> Task<'_, bool> {
        let _ = session_id;
        Box::pin(async { Ok(false) })
    }

    /// How long until [`Self::apply_agent_policy`] should be called to deliver what the host
    /// decided, or `None` when no such answer waits.
    fn answer_due(&self, session_id: SessionId) -> Option<Duration> {
        let _ = session_id;
        None
    }

    /// Withdraw one held input unless it is already being sent; returns whether it was.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// held input cannot be read or removed.
    fn withdraw_queued_input<'a>(
        &'a self,
        session_id: SessionId,
        submission_id: &'a str,
    ) -> Task<'a, bool> {
        let _ = (session_id, submission_id);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }

    /// Retain an explicitly recovered current owner for normal shutdown cleanup.
    /// Implementations without canonical runtime ownership must reject this operation.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// owner cannot be retained.
    fn retain_recovery_owner(&self, owner: HarnessOwner) -> Task<'_, ()> {
        let _ = owner;
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Close and durably release this daemon's transport for `session_id` so it can be
    /// resumed, as daemon shutdown does for every session. Used when the native process
    /// ended while this daemon kept running.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// transport cannot be closed and released.
    fn release_ended_transport(&self, session_id: SessionId) -> Task<'_, ()> {
        let _ = session_id;
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Close and durably release this daemon's transport for `session_id` at `generation`
    /// unless its native work is live. The caller must first make sure that no client is attached
    /// (see `docs/daemon-dormancy.md`). The conversation stays resumable by any daemon. Returns
    /// whether it was released; a conversation its native agent never confirmed is kept,
    /// because it could not be resumed.
    ///
    /// # Errors
    /// The default never fails. Implementations fail when an idle transport cannot be released.
    fn release_idle_transport(&self, session_id: SessionId, generation: u64) -> Task<'_, bool> {
        let _ = (session_id, generation);
        Box::pin(async { Ok(false) })
    }
    /// Something may wait for the end of a native turn that will never be observed: ask the native
    /// agent of `session_id` to stop, and let go of one that cannot be asked, so that the
    /// conversation resumes. Whether anything changed.
    fn end_silent_turn(&self, session_id: SessionId) -> Task<'_, bool> {
        let _ = session_id;
        Box::pin(async { Ok(false) })
    }
    /// How soon [`Self::end_silent_turn`] can tell more of `session_id`, when it asked its agent.
    fn silence_due(&self, session_id: SessionId) -> Option<Duration> {
        let _ = session_id;
        None
    }
    /// Whether nothing more is to be expected of the work of the session's agent.
    fn native_session_lost(&self, session_id: SessionId) -> bool {
        let _ = session_id;
        false
    }
    /// Deliver an already-CAS-published exact resume under renewed caller admission.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when
    /// admission or native delivery fails.
    fn resume_recovery<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        owner: HarnessOwner,
        call: ManagedSessionCall,
    ) -> Task<'a, HarnessServiceResponse> {
        let _ = (caller, owner, call);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Read a delegated child's exact retained routing target for its parent's invocation.
    /// The binding is `None` when no canonical session with that identity exists yet, or when it
    /// has no native target yet.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// read is not authorized or storage cannot be verified.
    fn delegated_binding<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: &'a bcode_plugin_sdk::managed_session::ManagedDelegationBindingRequest,
    ) -> Task<'a, bcode_plugin_sdk::managed_session::ManagedDelegationBindingResponse> {
        let _ = (caller, request);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Read one bounded canonical history page of a delegated child for its parent's
    /// invocation, after a best-effort bounded native observation drain.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// read is not authorized or history cannot be read.
    fn delegated_history<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: &'a bcode_plugin_sdk::managed_session::ManagedDelegationHistoryRequest,
    ) -> Task<'a, ManagedDelegationHistoryResponse> {
        let _ = (caller, request);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Poll canonical native observations for an admitted interactive attachment, letting the
    /// adapter hold the page for up to `wait_millis`. Returns the committed page's progress,
    /// counting durable observations, hydration requests and transient live updates.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when
    /// admission, native observation or the page commit fails.
    fn poll_observations<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
        wait_millis: u32,
    ) -> Task<'a, usize> {
        let _ = (caller, query, wait_millis);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// The daemon's own observation of a session it owns, after its last attached client left
    /// while native work was still running: one page under the session's canonical owner, with
    /// its pinned configuration and no credentials. Observation only: no input, approvals or
    /// other effects (see `docs/daemon-dormancy.md`).
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// owner, native observation or the page commit fails.
    fn poll_owned_observations<'a>(
        &'a self,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
        wait_millis: u32,
    ) -> Task<'a, usize> {
        let _ = (query, wait_millis);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Whether `session_id` has live native work by its committed evidence.
    fn native_session_busy(&self, session_id: SessionId) -> bool {
        let _ = session_id;
        false
    }
    /// What the native agent of `session_id` does by its committed evidence: it runs, or waits
    /// for an answer.
    fn native_session_states(
        &self,
        session_id: SessionId,
    ) -> Vec<bcode_session_models::SessionActivityState> {
        let _ = session_id;
        Vec::new()
    }
    /// Every native request that waits for the user's answer, by session.
    fn native_requests(&self) -> Vec<(SessionId, Arc<bcode_harness_models::HarnessInteraction>)> {
        Vec::new()
    }
    /// Requests of `session_id` whose recorded answer did not reach the native agent for certain,
    /// so that nobody can answer them any more.
    fn lost_answers(
        &self,
        session_id: SessionId,
    ) -> Vec<Arc<bcode_harness_models::HarnessInteraction>> {
        let _ = session_id;
        Vec::new()
    }
    /// Answer `interaction`, which the native agent of `session_id` waits for. `false` when it
    /// waits no longer, or somebody else is answering it.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// caller or owner is not admitted, the answer does not fit the interaction, or it was not
    /// delivered for certain.
    fn answer_native_request<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
        interaction: &'a bcode_harness_models::HarnessInteraction,
        value: bcode_harness_models::HarnessResponseValue,
    ) -> Task<'a, bool> {
        let _ = (caller, session_id, interaction, value);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Admit an interactive attachment, drain once, then keep ingesting native observations in
    /// the daemon while any client stays attached or native work is live. Committed pages reach
    /// clients through their ordinary session event subscription.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// attachment is not admitted or the first drain fails.
    fn watch_observations<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
    ) -> Task<'a, ()> {
        let _ = (caller, query);
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    /// Managed sessions whose committed evidence shows live native foreground work or
    /// unsettled background work. Idle shutdown is blocked while this is nonzero.
    fn busy_native_sessions(&self) -> usize {
        0
    }
    /// The sessions that [`Self::busy_native_sessions`] counts, as far as they are known.
    fn busy_native_session_ids(&self) -> Vec<SessionId> {
        Vec::new()
    }
    /// Immediately revoke permission bypass on any live managed tool queue for `session_id`.
    /// Native approvals that bypass decided and that were not sent yet become the user's.
    fn revoke_tool_queue_bypass(&self, session_id: SessionId) {
        let _ = session_id;
    }
    /// Whether `session_id` currently has a live bound managed tool queue.
    fn has_live_tool_queue(&self, session_id: SessionId) -> bool {
        let _ = session_id;
        false
    }
    /// Resolve auth from the same admitted canonical runtime.
    fn auth_scope<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
        instance_id: &'a str,
    ) -> Task<'a, ManagedAuthAdmission>;
}

impl std::fmt::Debug for dyn ManagedSessionBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ManagedSessionBackend { .. }")
    }
}

use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HarnessRecoveryRequest as NativeRecoveryRequest,
    HarnessRecoveryRequestKind as NativeRecoveryKind,
    HarnessRecoveryResponse as NativeRecoveryResponse,
    HarnessRecoveryResponseKind as NativeRecoveryResult,
};

fn validate_native_recovery_request(
    request: &NativeRecoveryRequest,
) -> Result<(), ManagedHarnessError> {
    if request.schema_version != HARNESS_RECOVERY_SCHEMA_VERSION
        || request.request_id.is_empty()
        || request.request_id.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
        || request.request_id.chars().any(char::is_control)
    {
        return Err(ManagedHarnessError::Invalid);
    }
    let kind = match &request.kind {
        NativeRecoveryKind::PrepareResume { request: open } if open.resume.is_some() => {
            HarnessRequestKind::Open {
                request: open.clone(),
            }
        }
        NativeRecoveryKind::PrepareResume { .. } => return Err(ManagedHarnessError::Invalid),
        NativeRecoveryKind::ReleaseTransport { request: control } => HarnessRequestKind::Close {
            request: control.clone(),
        },
    };
    bcode_harness_models::HarnessRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        instance: request.instance.clone(),
        kind,
    }
    .validate()
    .map_err(|_| ManagedHarnessError::Invalid)
}

fn validate_native_recovery_result(
    request: &NativeRecoveryRequest,
    response: NativeRecoveryResponse,
) -> Result<NativeRecoveryResult, ManagedHarnessError> {
    validate_native_recovery_request(request)?;
    if response.schema_version != HARNESS_RECOVERY_SCHEMA_VERSION
        || response.request_id != request.request_id
    {
        return Err(ManagedHarnessError::Invalid);
    }
    match (&request.kind, &response.kind) {
        (
            NativeRecoveryKind::PrepareResume { request: expected },
            NativeRecoveryResult::ResumeValidated { request: actual },
        ) if expected == actual => {}
        (
            NativeRecoveryKind::ReleaseTransport { request: expected },
            NativeRecoveryResult::TransportReleased {
                target,
                mutation_id,
                reap_id,
            },
        ) if target == &expected.target
            && mutation_id == &expected.mutation_id
            && !reap_id.is_empty()
            && reap_id.len() <= bcode_harness_models::MAX_HARNESS_ID_BYTES
            && !reap_id.chars().any(char::is_control) => {}
        _ => return Err(ManagedHarnessError::Invalid),
    }
    Ok(response.kind)
}

/// Ask the selected plugin for exact recovery evidence. `view` is the configuration the
/// conversation runs under: it carries registered native installations, which the daemon's
/// startup configuration alone does not.
async fn native_recovery_service(
    state: &Arc<crate::ServerState>,
    view: &bcode_plugin::PluginServiceConfigView,
    request: &NativeRecoveryRequest,
) -> Result<NativeRecoveryResult, ManagedHarnessError> {
    validate_native_recovery_request(request)?;
    // No vendor fallback or generic arbitrary service route. Exactly one declared
    // service on the canonically selected enabled plugin is required.
    if state
        .plugins
        .service_summaries()
        .iter()
        .filter(|(plugin, service)| {
            plugin == &request.instance.plugin_id
                && service.interface_id == bcode_harness_models::recovery_contract::INTERFACE_ID_STR
        })
        .count()
        != 1
    {
        return Err(ManagedHarnessError::Unsupported);
    }
    let (operation, payload) = bcode_harness_models::encode_recovery_request(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    if payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(ManagedHarnessError::Invalid);
    }
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        view.invoke_service_with_authority_scoped(
            &request.instance.plugin_id,
            bcode_harness_models::recovery_contract::INTERFACE_ID_STR,
            operation.as_str(),
            payload,
            bcode_plugin::PluginInvocationScope::session(match &request.kind {
                NativeRecoveryKind::PrepareResume { request: open } => open.session_id.clone(),
                NativeRecoveryKind::ReleaseTransport { request: control } => {
                    control.target.session_id().to_owned()
                }
            }),
            None,
        ),
    )
    .await
    .map_err(|_| ManagedHarnessError::Uncertain)?
    .map_err(|_| ManagedHarnessError::Unavailable)?;
    if response.error.is_some()
        || response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
    {
        return Err(ManagedHarnessError::Unavailable);
    }
    let response: NativeRecoveryResponse =
        bcode_harness_models::decode_response_frame(&response.payload)
            .map_err(|_| ManagedHarnessError::Invalid)?;
    validate_native_recovery_result(request, response)
}

async fn record_shutdown_transport_release(
    mut follow_up_questions: Vec<String>,
    state: &Arc<crate::ServerState>,
    owner: &HarnessOwner,
    mutation_id: String,
    response: &HarnessServiceResponse,
) -> Result<(), ManagedHarnessError> {
    if !matches!(&response.kind, bcode_harness_models::HarnessServiceResponseKind::Acknowledged { mutation_id: acknowledged }
        if acknowledged == &mutation_id)
    {
        return Err(ManagedHarnessError::Uncertain);
    }
    let store = crate::harness::CanonicalHarnessStore::new(state);
    let _hold = store.acquire(owner).await?;
    let selected = store.selected(owner).await?;
    let Some(bcode_harness_models::HarnessSessionTarget::Confirmed { session: binding }) =
        selected.target
    else {
        // Prepared-only sessions cannot be resumed and receive no fabricated native identity.
        return Ok(());
    };
    let target = bcode_harness_models::HarnessSessionTarget::Confirmed {
        session: binding.clone(),
    };
    let request = NativeRecoveryRequest {
        schema_version: 1,
        request_id: mutation_id.clone(),
        instance: selected.instance.clone(),
        kind: NativeRecoveryKind::ReleaseTransport {
            request: bcode_harness_models::HarnessControlRequest {
                target: target.clone(),
                mutation_id: mutation_id.clone(),
                expected_submission_id: None,
            },
        },
    };
    let native = native_recovery_service(
        state,
        &crate::harness::owner_configuration_view(state, owner).await?,
        &request,
    )
    .await?;
    let NativeRecoveryResult::TransportReleased {
        target: released,
        mutation_id: completed,
        reap_id,
    } = native
    else {
        return Err(ManagedHarnessError::Invalid);
    };
    if released != target || completed != mutation_id {
        return Err(ManagedHarnessError::Invalid);
    }
    follow_up_questions.extend(state.follow_ups.take(owner.session_id, owner.generation));
    // Excess questions must never prevent releasing the conversation itself.
    let mut remaining = ExternalHarnessTransportRelease::MAX_QUESTION_BYTES;
    follow_up_questions.retain(|prompt| {
        if prompt.trim().is_empty() || prompt.len() > remaining {
            return false;
        }
        remaining -= prompt.len();
        true
    });
    follow_up_questions.truncate(ExternalHarnessTransportRelease::MAX_QUESTIONS);
    let release = ExternalHarnessTransportRelease {
        follow_up_questions,
        close_request_id: mutation_id,
        instance: selected.instance,
        binding,
        lifetime: store.release_lifetime_provenance()?,
        reap_id,
    };
    let expected = release.clone();
    drop(store);
    state
        .sessions
        .release_external_harness_transport(&selected.owner, release, move |actual| {
            if actual == &expected {
                Ok(())
            } else {
                Err("physical release proof changed".into())
            }
        })
        .await
        .map_err(|_| ManagedHarnessError::Storage)
}

struct DaemonTransport(std::sync::Weak<crate::ServerState>);
impl crate::harness::ManagedHarnessTransport for DaemonTransport {
    async fn invoke_selected(
        &self,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> Result<bcode_harness_models::HarnessModelsResponse, ManagedHarnessError> {
        let state = self.0.upgrade().ok_or(ManagedHarnessError::Unavailable)?;
        HarnessPluginTransport::new(state)
            .invoke_selected(request)
            .await
    }

    async fn invoke(
        &self,
        request: &bcode_harness_models::HarnessRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let state = self.0.upgrade().ok_or(ManagedHarnessError::Unavailable)?;
        HarnessPluginTransport::new(state).invoke(request).await
    }
}

/// Marks one queued input as being sent, until this is dropped.
struct Releasing<'a> {
    all: &'a std::sync::Mutex<std::collections::BTreeSet<String>>,
    submission_id: String,
}

impl<'a> Releasing<'a> {
    /// `None` when another release sends it already.
    fn begin(
        all: &'a std::sync::Mutex<std::collections::BTreeSet<String>>,
        submission_id: &str,
    ) -> Option<Self> {
        let begun = all.lock().ok()?.insert(submission_id.to_owned());
        begun.then(|| Self {
            all,
            submission_id: submission_id.to_owned(),
        })
    }
}

impl Drop for Releasing<'_> {
    fn drop(&mut self) {
        if let Ok(mut all) = self.all.lock() {
            all.remove(&self.submission_id);
        }
    }
}

/// What became of a queued input that was released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Released {
    /// History tells what became of its delivery, and the queue follows that. The next look at
    /// the queue need not wait.
    Settled,
    /// The native agent refused it as busy. It waits under fresh identities.
    Refused,
    /// It was not sent. It waits as it was.
    Waiting,
}

struct CanonicalBackend<S, A> {
    state: std::sync::Weak<crate::ServerState>,
    runtime: ManagedHarnessRuntime<S, DaemonTransport>,
    admission: A,
    owners: tokio::sync::Mutex<std::collections::BTreeMap<SessionId, HarnessOwner>>,
    tool_queues: crate::harness::ToolQueueHost,
    watches: crate::harness::ObservationWatches,
    /// Queued inputs being sent now; their own delivery must not be held again.
    releasing: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// Sessions whose stored queue was last seen empty; any hold clears the mark. Absent
    /// sessions (including every session after a restart) are read from storage.
    empty_queues: std::sync::Mutex<std::collections::BTreeSet<SessionId>>,
    /// Sessions whose queued input did not go out, with the turn evidence of that attempt. It is
    /// not tried again before there is other evidence. Forgotten with the daemon.
    refused_at: std::sync::Mutex<std::collections::BTreeMap<SessionId, u64>>,
    /// Orders the choice between releasing and withdrawing one held input.
    queue_decisions: tokio::sync::Mutex<()>,
    /// Generations whose native transport this daemon released while it kept running. They
    /// are refused as stale, as a restarted daemon refuses them, so a client resumes the
    /// conversation instead of polling a closed transport.
    released: std::sync::Mutex<std::collections::BTreeMap<SessionId, u64>>,
    /// Sessions whose native transport is being released now. A second release of one waits, and
    /// finds it done.
    letting_go: std::sync::Mutex<
        std::collections::BTreeMap<SessionId, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
}
impl<S: ManagedHarnessStore, A: ManagedSessionAdmission> ManagedSessionBackend
    for CanonicalBackend<S, A>
{
    fn release_queued_input<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
    ) -> Task<'a, bool> {
        Box::pin(self.release_queued(caller, session_id))
    }

    fn queue_input<'a>(
        &'a self,
        session_id: SessionId,
        submission_id: &'a str,
        text: &'a str,
    ) -> Task<'a, bool> {
        Box::pin(self.queue_once(session_id, submission_id, text))
    }

    fn apply_agent_policy(&self, session_id: SessionId) -> Task<'_, bool> {
        Box::pin(self.answer_by_policy(session_id))
    }

    fn answer_due(&self, session_id: SessionId) -> Option<Duration> {
        self.runtime.native_approvals().due(session_id)
    }

    fn withdraw_queued_input<'a>(
        &'a self,
        session_id: SessionId,
        submission_id: &'a str,
    ) -> Task<'a, bool> {
        Box::pin(async move {
            // Serialized with release: an input is either withdrawn or sent, never both.
            let _decision = self.queue_decisions.lock().await;
            if self
                .releasing
                .lock()
                .map_or(true, |releasing| releasing.contains(submission_id))
            {
                return Ok(false);
            }
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            let held = state
                .sessions
                .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
                .await
                .map_err(|_| ManagedHarnessError::Storage)?;
            if !held
                .iter()
                .any(|input| input.submission_id == submission_id)
            {
                return Ok(false);
            }
            state
                .sessions
                .native_input_queue(
                    session_id,
                    bcode_session::NativeInputQueueChange::Remove(submission_id.to_owned()),
                )
                .await
                .map_err(|_| ManagedHarnessError::Storage)?;
            drop(state);
            Ok(true)
        })
    }

    fn execute_selected<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: bcode_plugin_sdk::managed_session::ManagedSelectedStartRequest,
        selection: bcode_model::execution::ResolvedExecutionModel,
    ) -> Task<'a, bcode_plugin_sdk::managed_session::ManagedSelectedStartResponse> {
        Box::pin(async move {
            request
                .validate()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            let requested =
                bcode_model::execution::ExecutionModelSelection::from(request.selection.clone());
            if selection.requested.model_id != request.selection.model_id
                || selection.target.model.model_id != request.selection.model_id
                || Some(&selection.target.route) != requested.route.as_ref()
                || selection.target.native_model_id != request.selection.model_id
            {
                return Err(ManagedHarnessError::Conflict);
            }
            if request
                .selection
                .account_reference
                .as_ref()
                .is_some_and(|account| selection.target.account_reference.as_ref() != Some(account))
                || selection.requested.route != requested.route
                || selection.requested.account_reference != requested.account_reference
            {
                return Err(ManagedHarnessError::Conflict);
            }
            let owner = self.admission.create_selected(caller, &request).await?;
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            {
                let mut owners = self.owners.lock().await;
                if state
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(ManagedHarnessError::Unavailable);
                }
                owners.insert(owner.session_id, owner.clone());
            }
            let credential_call = ManagedSessionCall {
                session_id: None,
                harness: bcode_harness_models::HarnessRequest {
                    schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                    request_id: request.open.open_id.clone(),
                    instance: request.instance.clone(),
                    kind: HarnessRequestKind::Open {
                        request: request.open.clone(),
                    },
                },
                parent_session_id: request.parent_session_id.map(|id| id.to_string()),
                assistance_destination_session_id: None,
            };
            // Used only for existing tool/credential admission, never legacy Open delivery.
            self.admit_tool_queue(&state, caller, &owner, &credential_call)
                .await?;
            drop(state);
            let native = bcode_harness_models::HarnessModelsRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: request.open.open_id.clone(),
                instance: request.instance,
                kind: bcode_harness_models::HarnessModelsRequestKind::OpenSelected {
                    open: Box::new(request.open),
                    selection: bcode_harness_models::HarnessModelSelection {
                        model_id: selection.target.native_model_id.clone(),
                    },
                },
            };
            let response = crate::harness::with_credential_admission(
                caller.clone(),
                owner.clone(),
                credential_call,
                self.runtime.open_selected(&owner, &native),
            )
            .await?;
            let mut selection = selection;
            if let bcode_harness_models::HarnessModelsResponseKind::Selected { evidence, .. } =
                &response.kind
            {
                selection
                    .target
                    .confirmed_model_id
                    .clone_from(&evidence.effective_model_id);
            }
            Ok(
                bcode_plugin_sdk::managed_session::ManagedSelectedStartResponse {
                    selection: selection.into(),
                    response,
                },
            )
        })
    }

    fn retain_recovery_owner(&self, owner: HarnessOwner) -> Task<'_, ()> {
        Box::pin(async move {
            self.runtime.verify_owner(&owner).await?;
            self.owners.lock().await.insert(owner.session_id, owner);
            Ok(())
        })
    }

    fn release_ended_transport(&self, session_id: SessionId) -> Task<'_, ()> {
        Box::pin(async move {
            let owner = self
                .owners
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .ok_or(ManagedHarnessError::Conflict)?;
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            self.close_and_release(&state, &owner).await
        })
    }

    fn release_idle_transport(&self, session_id: SessionId, generation: u64) -> Task<'_, bool> {
        Box::pin(async move {
            if !crate::harness::recovery_published() {
                return Ok(false);
            }
            let Some(owner) = self.owners.lock().await.get(&session_id).cloned() else {
                return Ok(false);
            };
            if owner.generation != generation || self.runtime.native_session_busy(session_id) {
                return Ok(false);
            }
            if !self.release_resumable(&owner).await? {
                return Ok(false);
            }
            tracing::info!(target: "bcode_server::harness", session_id = %session_id, generation, "released idle native transport with no attached client");
            Ok(true)
        })
    }

    fn end_silent_turn(&self, session_id: SessionId) -> Task<'_, bool> {
        Box::pin(self.end_silent(session_id))
    }

    fn silence_due(&self, session_id: SessionId) -> Option<Duration> {
        self.runtime.silence_due(session_id)
    }

    fn resume_recovery<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        owner: HarnessOwner,
        call: ManagedSessionCall,
    ) -> Task<'a, HarnessServiceResponse> {
        Box::pin(async move {
            if !matches!(caller, ManagedCaller::Client(_))
                || self.admission.existing(caller, &call).await? != owner
            {
                return Err(ManagedHarnessError::StaleOwner);
            }
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            self.retain_recovery_owner(owner.clone()).await?;
            let credential_call = serde_json::from_value(
                serde_json::to_value(&call).map_err(|_| ManagedHarnessError::Invalid)?,
            )
            .map_err(|_| ManagedHarnessError::Invalid)?;
            self.admit_tool_queue(&state, caller, &owner, &call).await?;
            let HarnessRequestKind::Open { request: open } = call.harness.kind else {
                return Err(ManagedHarnessError::Invalid);
            };
            crate::harness::with_credential_admission(
                caller.clone(),
                owner.clone(),
                credential_call,
                Box::pin(self.runtime.open_validated_recovery(&owner, open)),
            )
            .await
        })
    }

    fn watch_observations<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
    ) -> Task<'a, ()> {
        Box::pin(async move {
            let ManagedCaller::Client(client) = caller else {
                return Err(ManagedHarnessError::Unsupported);
            };
            // Admission and the first drain run on the caller's request so failures surface.
            self.poll_observations(caller, query, 0).await?;
            let session_id = SessionId::from(query.session_id);
            // Whoever attaches wants an agent. Of one that ended, only the conversation is left.
            if self.runtime.silence(session_id) == Silence::Gone {
                let owner = self.owners.lock().await.get(&session_id).cloned();
                if let Some(owner) = owner.filter(|owner| owner.generation == query.generation)
                    && self.release_resumable(&owner).await?
                {
                    return Err(ManagedHarnessError::StaleOwner);
                }
            }
            self.watches
                .start(self.state.clone(), *client, query.clone());
            // A watch that already runs may hold its page for long: answer what waits now.
            deliver_in_background(self.state.clone(), SessionId::from(query.session_id));
            Ok(())
        })
    }

    fn poll_observations<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
        wait_millis: u32,
    ) -> Task<'a, usize> {
        Box::pin(async move {
            let ManagedCaller::Client(client) = caller else {
                return Err(ManagedHarnessError::Unsupported);
            };
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            query.validate().map_err(|_| ManagedHarnessError::Invalid)?;
            self.refuse_released(SessionId::from(query.session_id), query.generation)?;
            let snapshot = state
                .sessions
                .session_external_harness_state(SessionId::from(query.session_id))
                .await
                .map_err(|_| ManagedHarnessError::Storage)?
                .ok_or(ManagedHarnessError::Conflict)?;
            if snapshot.owner.generation != query.generation
                || snapshot.instance.instance_id != query.instance_id
            {
                return Err(ManagedHarnessError::StaleOwner);
            }
            let call = ManagedSessionCall {
                session_id: Some(query.session_id),
                harness: bcode_harness_models::HarnessRequest {
                    schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                    request_id: format!("attachment-admission:{}", uuid::Uuid::new_v4()),
                    instance: snapshot.instance,
                    kind: HarnessRequestKind::Observe {
                        request: bcode_harness_models::HarnessObserveRequest {
                            target: snapshot.target.ok_or(ManagedHarnessError::Conflict)?,
                            // Admission shape only: the application reads the real actor cursor
                            // under its observer guard before constructing any native request.
                            retention: None,
                            after: None,
                            limit: query.limit,
                            wait_millis: 0,
                            native_verdicts: Vec::new(),
                        },
                    },
                },
                parent_session_id: None,
                assistance_destination_session_id: None,
            };
            let owner = self.admission.existing(caller, &call).await?;
            // Native observe must use the configuration view pinned for this owner, exactly as
            // the admitted execute path does; without it the transport would fall back to the
            // daemon's startup baseline, which may predate the instance's setup.
            let application = crate::harness::ManagedHarnessApplication::with_owner(
                &state,
                *client,
                &self.runtime,
                owner.clone(),
            );
            let result = Box::pin(crate::harness::with_credential_admission(
                caller.clone(),
                owner,
                call,
                application.poll_observations(query, wait_millis),
            ))
            .await;
            drop(application);
            drop(state);
            result
        })
    }

    fn delegated_binding<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: &'a bcode_plugin_sdk::managed_session::ManagedDelegationBindingRequest,
    ) -> Task<'a, bcode_plugin_sdk::managed_session::ManagedDelegationBindingResponse> {
        Box::pin(async move {
            request
                .validate()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            let child = request
                .session_id
                .parse::<SessionId>()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            if !matches!(caller, ManagedCaller::Invocation { .. }) {
                return Err(ManagedHarnessError::Unsupported);
            }
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            // An exact creation retry derives the same identity before the session exists.
            // Absence reveals nothing about other sessions and grants no authority.
            match state.sessions.session_summary(child).await {
                Err(bcode_session::SessionError::NotFound(_)) => {
                    return Ok(
                        bcode_plugin_sdk::managed_session::ManagedDelegationBindingResponse {
                            binding: None,
                        },
                    );
                }
                Err(_) => return Err(ManagedHarnessError::Storage),
                Ok(_) => {}
            }
            self.admission.delegated_read(caller, child).await?;
            let snapshot = state
                .sessions
                .session_external_harness_state(child)
                .await
                .map_err(|_| ManagedHarnessError::Storage)?
                .ok_or(ManagedHarnessError::Conflict)?;
            drop(state);
            if snapshot.owner.session_id != child {
                return Err(ManagedHarnessError::StaleOwner);
            }
            let generation = snapshot.owner.generation;
            let binding = snapshot.target.map(|target| {
                bcode_plugin_sdk::managed_session::ManagedDelegationBinding {
                    session_id: child.to_string(),
                    instance: snapshot.instance,
                    target,
                }
            });
            let response =
                bcode_plugin_sdk::managed_session::ManagedDelegationBindingResponse { binding };
            response
                .validate_for(request)
                .map_err(|_| ManagedHarnessError::Storage)?;
            if response
                .binding
                .as_ref()
                .is_some_and(|binding| binding.target.generation() != generation)
            {
                return Err(ManagedHarnessError::StaleOwner);
            }
            Ok(response)
        })
    }

    fn delegated_history<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        request: &'a bcode_plugin_sdk::managed_session::ManagedDelegationHistoryRequest,
    ) -> Task<'a, ManagedDelegationHistoryResponse> {
        Box::pin(async move {
            request
                .validate()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            let child = request
                .session_id
                .parse::<SessionId>()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            if !matches!(caller, ManagedCaller::Invocation { .. }) {
                return Err(ManagedHarnessError::Unsupported);
            }
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            self.admission.delegated_read(caller, child).await?;
            // Best-effort observation drain: a released or unavailable native transport
            // still leaves bounded canonical history readable. Never a mutation replay.
            if let Err(error) = self
                .drain_delegated(&state, caller, child, request.limit)
                .await
            {
                tracing::debug!(target: "bcode_server::harness", category = %error, "delegated observation drain unavailable");
            }
            let last = state.sessions.external_harness_last_turn(child).await;
            let last = last.unwrap_or_else(|error| {
                tracing::warn!(target: "bcode_server::harness", %child, %error, "the end of a child's turn could not be read");
                bcode_session_models::external_harness::ExternalHarnessLastTurn::default()
            });
            let shown =
                crate::child_outcome_notifications::shown_by_history(&state, child, &last).await;
            let page = crate::harness::canonical_history(
                &state,
                child,
                request.after.clone(),
                request.limit,
            )
            .await?;
            let agent = agent_place(&state, child).await;
            let ends = page.next_after.is_none() || page.next_after == request.after;
            let last_turn_over = if ends {
                if let ManagedCaller::Invocation {
                    session_id: parent,
                    plugin_id,
                    ..
                } = caller
                    && let Some(shown) = shown
                {
                    Box::pin(crate::child_outcome_notifications::harness_result_read(
                        &state, *parent, plugin_id, child, shown,
                    ))
                    .await;
                }
                last.over.filter(|_| agent != ManagedDelegationAgent::Here)
            } else {
                None
            };
            drop(state);
            request
                .validate_page(&page)
                .map_err(|_| ManagedHarnessError::Storage)?;
            Ok(ManagedDelegationHistoryResponse {
                page,
                agent,
                last_turn_over,
            })
        })
    }

    fn shutdown(&self) -> Task<'_, ()> {
        Box::pin(async move {
            self.watches.shutdown();
            let mut prompts = if let Some(state) = self.state.upgrade() {
                follow_up::capture(&state).await
            } else {
                std::collections::BTreeMap::new()
            };
            self.tool_queues.shutdown().await;
            let owners = std::mem::take(&mut *self.owners.lock().await);
            let closing = owners.into_values().map(|owner| {
                let questions = prompts
                    .remove(&(owner.session_id, owner.generation))
                    .unwrap_or_default();
                (owner, questions)
            });
            let closes = closing.map(|(owner, questions)| async move {
                let mutation_id = format!("shutdown:{}", uuid::Uuid::new_v4());
                // Under the conversation's own configuration, which carries registered
                // native installations; shutdown has no client to scope it.
                let response = crate::harness::with_owner_configuration(
                    owner.clone(),
                    self.runtime.close(&owner, mutation_id.clone()),
                )
                .await?;
                // Release evidence makes the session recoverable after restart. Its absence
                // (unsupported plugin, prepared-only target, unproven reap) never turns an
                // acknowledged Close into a shutdown failure.
                if crate::harness::recovery_published()
                    && let Some(state) = self.state.upgrade()
                    && let Err(error) =
                        record_shutdown_transport_release(questions, &state, &owner, mutation_id, &response)
                            .await
                {
                    tracing::info!(target: "bcode_server::harness", category = %error, "managed transport release evidence unavailable; session is not recoverable");
                }
                Ok::<_, ManagedHarnessError>(response)
            });
            let results = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                futures::future::join_all(closes),
            )
            .await
            .map_err(|_| ManagedHarnessError::Uncertain)?;
            for result in results {
                result?;
            }
            Ok(())
        })
    }

    fn execute<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        call: ManagedSessionCall,
    ) -> Task<'a, HarnessServiceResponse> {
        Box::pin(async move {
            call.harness
                .validate()
                .map_err(|_| ManagedHarnessError::Invalid)?;
            require_answer_of_decision(caller, &call)?;
            let supplied_target = call_target(&call);
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            // Retained mutation evidence is an authorized canonical read, not an owner
            // transfer. Do not require this daemon's live native lease merely to return an
            // identical historical outcome.
            if matches!(
                &call.harness.kind,
                HarnessRequestKind::Open { .. }
                    | HarnessRequestKind::Submit { .. }
                    | HarnessRequestKind::Respond { .. }
                    | HarnessRequestKind::Interrupt { .. }
                    | HarnessRequestKind::Close { .. }
                    | HarnessRequestKind::Configure { .. }
                    | HarnessRequestKind::Reconcile { .. }
            ) && let Some(response) = self
                .admission
                .retained_result(caller, &call)
                .await
                .inspect_err(|error| reject_stage("retained_result", *error))?
            {
                response
                    .validate_for(&call.harness)
                    .map_err(|_| ManagedHarnessError::Storage)?;
                return Ok(response);
            }
            let owner = self.admit_owner(caller, &call).await?;
            if let Some(target) = supplied_target {
                target
                    .validate_owner(&owner.session_id.to_string(), owner.generation)
                    .map_err(|_| ManagedHarnessError::StaleOwner)
                    .inspect_err(|error| reject_stage("target_owner", *error))?;
            }
            {
                let mut owners = self.owners.lock().await;
                if state
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(ManagedHarnessError::Unavailable);
                }
                owners.insert(owner.session_id, owner.clone());
            }
            let credential_call = serde_json::from_value(
                serde_json::to_value(&call).map_err(|_| ManagedHarnessError::Invalid)?,
            )
            .map_err(|_| ManagedHarnessError::Invalid)?;
            let failed_submit_scope = self.admit_tool_queue(&state, caller, &owner, &call).await?;
            let delegated_watch = delegated_watch(caller, &owner, &call);
            let mut expected = Box::pin(expect_outcome(&state, caller, &owner, &call)).await;
            let operation = call.harness.kind.operation();
            let release_mutation = match &call.harness.kind {
                HarnessRequestKind::Close { request: control } => Some(control.mutation_id.clone()),
                _ => None,
            };
            // Held until the answer is claimed, so that it is for the request that was judged.
            let _reservation = Box::pin(self.reserve_for_parent(&state, caller, &call)).await?;
            let admitted = Box::pin(self.execute_admitted(&state, caller, &owner, call));
            let result = if matches!(caller, ManagedCaller::HostDecision { .. }) {
                // Nobody's credentials: the plugin's credential resolver refuses.
                crate::harness::with_owner_configuration(owner.clone(), admitted).await
            } else {
                crate::harness::with_credential_admission(
                    caller.clone(),
                    owner.clone(),
                    credential_call,
                    admitted,
                )
                .await
            };
            if not_delivered(&result)
                && let Some(expected) = &mut expected
            {
                expected.refused();
            }
            drop(expected);
            self.record_explicit_release(&state, &owner, release_mutation, &result)
                .await;
            // What an agent does that perhaps got the message is observed too.
            if (result.is_ok() || !not_delivered(&result))
                && let Some(query) = delegated_watch
            {
                self.watches.start_delegated(Arc::downgrade(&state), query);
            }
            if let Err(error) = &result {
                log_admitted_failure(operation, *error, failed_submit_scope.is_some());
                if let Some(scope) = failed_submit_scope {
                    self.tool_queues.revoke_exact(&state, &scope).await;
                }
            }
            drop(state);
            result
        })
    }
    fn busy_native_sessions(&self) -> usize {
        self.runtime.busy_native_sessions()
    }
    fn busy_native_session_ids(&self) -> Vec<SessionId> {
        self.runtime.busy_native_session_ids()
    }
    fn native_session_lost(&self, session_id: SessionId) -> bool {
        self.runtime.is_lost(session_id)
    }
    fn native_session_busy(&self, session_id: SessionId) -> bool {
        self.runtime.native_session_busy(session_id)
    }
    fn native_session_states(
        &self,
        session_id: SessionId,
    ) -> Vec<bcode_session_models::SessionActivityState> {
        self.runtime.native_session_states(session_id)
    }
    fn native_requests(&self) -> Vec<(SessionId, Arc<bcode_harness_models::HarnessInteraction>)> {
        self.runtime.native_requests()
    }
    fn lost_answers(
        &self,
        session_id: SessionId,
    ) -> Vec<Arc<bcode_harness_models::HarnessInteraction>> {
        self.runtime.lost_answers(session_id)
    }
    fn answer_native_request<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
        interaction: &'a bcode_harness_models::HarnessInteraction,
        value: bcode_harness_models::HarnessResponseValue,
    ) -> Task<'a, bool> {
        Box::pin(async move {
            let Some(_reservation) = self
                .runtime
                .reserve_answer(session_id, &interaction.request_id)
            else {
                return Ok(false);
            };
            let response_id = format!("user-decision-{}", uuid::Uuid::new_v4());
            let response = self
                .respond_to_native(caller, session_id, interaction, response_id, value)
                .await?;
            match response.kind {
                bcode_harness_models::HarnessServiceResponseKind::Failure {
                    response: bcode_harness_models::HarnessFailure::Uncertain,
                } => Err(ManagedHarnessError::Uncertain),
                bcode_harness_models::HarnessServiceResponseKind::Failure { .. } => {
                    Err(ManagedHarnessError::Conflict)
                }
                _ => Ok(true),
            }
        })
    }
    fn revoke_tool_queue_bypass(&self, session_id: SessionId) {
        self.tool_queues.revoke_bypass(session_id);
        self.runtime.revoke_bypass_approvals(session_id);
        if let Some(state) = self.state.upgrade() {
            state.activity_changes.for_session(session_id).notify();
        }
    }
    fn has_live_tool_queue(&self, session_id: SessionId) -> bool {
        self.tool_queues.has_live_queue(session_id)
    }
    fn poll_owned_observations<'a>(
        &'a self,
        query: &'a bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
        wait_millis: u32,
    ) -> Task<'a, usize> {
        Box::pin(async move {
            let state = self
                .state
                .upgrade()
                .ok_or(ManagedHarnessError::Unavailable)?;
            query.validate().map_err(|_| ManagedHarnessError::Invalid)?;
            self.refuse_released(SessionId::from(query.session_id), query.generation)?;
            let snapshot = state
                .sessions
                .session_external_harness_state(SessionId::from(query.session_id))
                .await
                .map_err(|_| ManagedHarnessError::Storage)?
                .ok_or(ManagedHarnessError::Conflict)?;
            if snapshot.owner.generation != query.generation
                || snapshot.instance.instance_id != query.instance_id
            {
                return Err(ManagedHarnessError::StaleOwner);
            }
            let owner = crate::harness::CanonicalHarnessStore::new(&state)
                .current_owner(SessionId::from(query.session_id))
                .await?;
            let application = crate::harness::ManagedHarnessApplication::for_daemon_observation(
                &state,
                &self.runtime,
                owner.clone(),
            );
            // Outside credential admission, the plugin's credential resolver refuses.
            let result = Box::pin(crate::harness::with_owner_configuration(
                owner,
                application.poll_observations(query, wait_millis),
            ))
            .await;
            drop(application);
            drop(state);
            result
        })
    }
    fn auth_scope<'a>(
        &'a self,
        caller: &'a ManagedCaller,
        session_id: SessionId,
        instance_id: &'a str,
    ) -> Task<'a, ManagedAuthAdmission> {
        self.admission.auth_scope(caller, session_id, instance_id)
    }
}

const fn call_target(
    call: &ManagedSessionCall,
) -> Option<&bcode_harness_models::HarnessSessionTarget> {
    match &call.harness.kind {
        HarnessRequestKind::Submit { target, .. } | HarnessRequestKind::Respond { target, .. } => {
            Some(target)
        }
        HarnessRequestKind::Observe { request: value } => Some(&value.target),
        HarnessRequestKind::Interrupt { request: value }
        | HarnessRequestKind::Close { request: value } => Some(&value.target),
        HarnessRequestKind::Configure { request: value } => Some(&value.target),
        _ => None,
    }
}

/// Debug-level trace of the pre-admission stage that refused a managed call.
fn reject_stage(stage: &'static str, error: ManagedHarnessError) {
    tracing::debug!(target: "bcode_server::harness", stage, category = %error, "managed call refused before admission");
}

fn log_admitted_failure(
    operation: bcode_harness_models::HarnessOperation,
    error: ManagedHarnessError,
    revoke_submit_scope: bool,
) {
    let category = match error {
        ManagedHarnessError::Invalid => "invalid",
        ManagedHarnessError::ConfigurationRefused(_) => "configuration_refused",
        ManagedHarnessError::Storage => "storage",
        ManagedHarnessError::StaleOwner => "stale_owner",
        ManagedHarnessError::Unauthorized => "unauthorized",
        ManagedHarnessError::UserAnswers => "user_answers",
        ManagedHarnessError::SignedOut => "signed_out",
        ManagedHarnessError::Starting => "starting",
        ManagedHarnessError::Conflict => "conflict",
        ManagedHarnessError::WentOn => "went_on",
        ManagedHarnessError::Uncertain => "uncertain",
        ManagedHarnessError::Unavailable => "unavailable",
        ManagedHarnessError::Deadline => "deadline",
        ManagedHarnessError::Unsupported => "unsupported",
    };
    tracing::warn!(target: "bcode_server::harness", operation = operation.as_str(), category,
                    revoke_submit_scope, "managed admitted operation failed");
}

impl<S: ManagedHarnessStore, A: ManagedSessionAdmission> CanonicalBackend<S, A> {
    /// The turn to release `session_id`'s transport, shared by everyone releasing it now.
    fn release_turn(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, ManagedHarnessError> {
        let mut letting_go = self
            .letting_go
            .lock()
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        letting_go.retain(|_, turn| turn.strong_count() > 0);
        let turn = letting_go
            .get(&session_id)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_default();
        letting_go.insert(session_id, Arc::downgrade(&turn));
        drop(letting_go);
        Ok(turn)
    }

    /// Close `owner`'s native transport and record its release, as daemon shutdown does, so
    /// the conversation can be resumed later; this daemon then no longer owns the transport.
    async fn close_and_release(
        &self,
        state: &Arc<crate::ServerState>,
        owner: &HarnessOwner,
    ) -> Result<(), ManagedHarnessError> {
        let turn = self.release_turn(owner.session_id)?;
        let _turn = turn.lock().await;
        if self.refuse_released(owner.session_id, owner.generation)
            == Err(ManagedHarnessError::StaleOwner)
        {
            return Ok(());
        }
        let mutation_id = format!("release:{}", uuid::Uuid::new_v4());
        // No client operation scopes this close: run it under the conversation's own
        // configuration, which carries registered native installations.
        let response = crate::harness::with_owner_configuration(
            owner.clone(),
            self.runtime.close(owner, mutation_id.clone()),
        )
        .await
        .inspect_err(|error| {
                tracing::warn!(target: "bcode_server::harness", stage = "release_close", category = %error, "native transport release failed");
            })?;
        record_shutdown_transport_release(Vec::new(), state, owner, mutation_id, &response)
            .await
            .inspect_err(|error| {
                tracing::warn!(target: "bcode_server::harness", stage = "release_record", category = %error, "native transport release failed");
            })?;
        self.owners.lock().await.remove(&owner.session_id);
        if let Ok(mut released) = self.released.lock() {
            released.insert(owner.session_id, owner.generation);
        }
        Ok(())
    }

    /// Let go of `owner`'s native process if its conversation can be resumed. Whether it was.
    async fn release_resumable(&self, owner: &HarnessOwner) -> Result<bool, ManagedHarnessError> {
        if !crate::harness::recovery_published() {
            return Ok(false);
        }
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        let selected = crate::harness::CanonicalHarnessStore::new(&state)
            .selected(owner)
            .await?;
        if !matches!(
            selected.target,
            Some(bcode_harness_models::HarnessSessionTarget::Confirmed { .. })
        ) {
            return Ok(false);
        }
        self.close_and_release(&state, owner).await?;
        Ok(true)
    }

    /// Whether the agent of `owner`, which refused a message as busy, still shows nothing of a turn
    /// when it is looked at once more.
    async fn shows_no_turn(
        &self,
        owner: &HarnessOwner,
        instance: &bcode_harness_models::HarnessInstance,
    ) -> bool {
        let Some(refused_at) = self.runtime.only_refuses(owner.session_id) else {
            return false;
        };
        let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
            session_id: owner.session_id.into(),
            instance_id: instance.instance_id.clone(),
            generation: owner.generation,
            limit: DELEGATED_WATCH_PAGE_LIMIT,
        };
        // Somebody who holds a page meanwhile gets what comes, and it is recorded all the same.
        self.poll_owned_observations(&query, 0).await.is_ok()
            && self.runtime.only_refuses(owner.session_id) == Some(refused_at)
    }

    /// Whether something waits until the agent of `session_id` takes a message.
    async fn is_waited_for(&self, session_id: SessionId) -> Result<bool, ManagedHarnessError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        // The session goes on after its limit with a message.
        if state.usage_limits.waiting(session_id).is_some() {
            return Ok(true);
        }
        if self
            .empty_queues
            .lock()
            .is_ok_and(|empty| empty.contains(&session_id))
        {
            return Ok(false);
        }
        let held = state
            .sessions
            .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?;
        drop(state);
        Ok(!held.is_empty())
    }

    /// See [`ManagedSessionBackend::end_silent_turn`].
    async fn end_silent(&self, session_id: SessionId) -> Result<bool, ManagedHarnessError> {
        let silence = self.runtime.silence(session_id);
        match silence {
            Silence::Normal => return Ok(false),
            Silence::Over => return Ok(self.runtime.presume_rest(session_id)),
            Silence::Gone | Silence::Unclear => {}
        }
        if !self.is_waited_for(session_id).await? {
            return Ok(false);
        }
        let Some(owner) = self.owners.lock().await.get(&session_id).cloned() else {
            return Ok(false);
        };
        // The agent may have shown something, or another one may have taken over, meanwhile.
        if self.runtime.silence(session_id) != silence {
            return Ok(false);
        }
        if silence == Silence::Unclear {
            tracing::warn!(target: "bcode_server::harness", session_id = %session_id, "a native turn shows no end although input waits; asking the native agent to stop it");
            let mutation_id = format!("silent-turn:{}", uuid::Uuid::new_v4());
            let asked = crate::harness::with_owner_configuration(
                owner.clone(),
                self.runtime.cancel(&owner, mutation_id),
            )
            .await;
            if asked.is_ok_and(|answer| {
                matches!(
                    answer.kind,
                    bcode_harness_models::HarnessServiceResponseKind::Acknowledged { .. }
                )
            }) {
                return Ok(true);
            }
            // It may just have ended or shown something.
            if self.runtime.silence(session_id) == Silence::Normal {
                return Ok(true);
            }
        }
        let released = self.release_resumable(&owner).await?;
        if released {
            tracing::warn!(target: "bcode_server::harness", session_id = %session_id, generation = owner.generation, "let go of a native agent that takes no input, so that its conversation resumes");
        }
        Ok(released)
    }

    /// Refuse a generation whose transport this daemon released: it is stale, and the
    /// conversation continues only through recovery under a new generation.
    fn refuse_released(
        &self,
        session_id: SessionId,
        generation: u64,
    ) -> Result<(), ManagedHarnessError> {
        let stale = self
            .released
            .lock()
            .map_err(|_| ManagedHarnessError::Unavailable)?
            .get(&session_id)
            .is_some_and(|released| generation <= *released);
        if stale {
            return Err(ManagedHarnessError::StaleOwner);
        }
        Ok(())
    }

    /// Hold next-turn input while the native agent is mid-turn or its process is gone, or while
    /// earlier input still waits, so input is taken in order instead of being refused as a conflict. A held
    /// submission claims nothing yet: its later delivery claims exactly these identities.
    async fn hold_while_busy(
        &self,
        state: &Arc<crate::ServerState>,
        owner: &HarnessOwner,
        request_id: &str,
        submission: &bcode_harness_models::HarnessSubmission,
    ) -> Result<Option<HarnessServiceResponse>, ManagedHarnessError> {
        if !matches!(
            submission.placement,
            bcode_harness_models::HarnessPlacement::NextTurn
        ) || self.releasing.lock().map_or(true, |releasing| {
            releasing.contains(&submission.submission_id)
        }) {
            return Ok(None);
        }
        let held = state
            .sessions
            .native_input_queue(
                owner.session_id,
                bcode_session::NativeInputQueueChange::List,
            )
            .await
            .map_err(|_| ManagedHarnessError::Storage)?;
        if !held
            .iter()
            .any(|input| input.submission_id == submission.submission_id)
        {
            if held.is_empty() && !self.runtime.holds_input(owner.session_id) {
                return Ok(None);
            }
            let queued_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                });
            state
                .sessions
                .native_input_queue(
                    owner.session_id,
                    bcode_session::NativeInputQueueChange::Queue(
                        bcode_session_models::external_harness::QueuedNativeInput {
                            submission_id: submission.submission_id.clone(),
                            attempt_id: submission.attempt_id.clone(),
                            text: submission.text.clone(),
                            queued_at_ms,
                        },
                    ),
                )
                .await
                .map_err(|_| ManagedHarnessError::Storage)?;
            // After the write, so that a look at the queue before it cannot set the mark for good.
            if let Ok(mut empty) = self.empty_queues.lock() {
                empty.remove(&owner.session_id);
            }
            // What it waits for may never come.
            end_silent_turn_in_background(self.state.clone(), owner.session_id);
        }
        Ok(Some(queued_receipt(request_id, submission)))
    }

    /// Apply `change` to the queue of `session_id`; what is held after it.
    async fn change_queue(
        &self,
        session_id: SessionId,
        change: bcode_session::NativeInputQueueChange,
    ) -> Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, ManagedHarnessError>
    {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        let held = state.sessions.native_input_queue(session_id, change).await;
        drop(state);
        held.map_err(|_| ManagedHarnessError::Storage)
    }

    /// Hold `text` as `submission_id`, unless history tells that the agent got it, under that
    /// identity or one of a resend. Whether it waits now.
    async fn queue_once(
        &self,
        session_id: SessionId,
        submission_id: &str,
        text: &str,
    ) -> Result<bool, ManagedHarnessError> {
        use bcode_session::NativeInputQueueChange as Change;
        use bcode_session_view::external_projection::{
            next_resend_submission_id, original_submission_id,
        };
        let _ownership = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?
            .sessions
            .acquire_session_ownership(
                session_id,
                bcode_session::SessionOwnershipKind::QueuedCommand,
            )
            .await
            .map_err(|_| ManagedHarnessError::StaleOwner)?;
        // Nobody begins to send it before it is known whether it was sent.
        let _decision = self.queue_decisions.lock().await;
        let held = self.change_queue(session_id, Change::List).await?;
        let known = held
            .into_iter()
            .map(|input| input.submission_id)
            .find(|held| original_submission_id(held) == submission_id);
        let new_attempt = || uuid::Uuid::new_v4().to_string();
        let mut current = if let Some(known) = known {
            known
        } else {
            let input = bcode_session_models::external_harness::QueuedNativeInput {
                submission_id: submission_id.to_owned(),
                attempt_id: new_attempt(),
                text: text.to_owned(),
                queued_at_ms: crate::current_unix_millis(),
            };
            self.change_queue(session_id, Change::Queue(input)).await?;
            submission_id.to_owned()
        };
        let waits = loop {
            let next = next_resend_submission_id(&current);
            let change = Change::SettleRecorded {
                submission_id: current.clone(),
                new_submission_id: next.clone(),
                new_attempt_id: new_attempt(),
            };
            let held = self.change_queue(session_id, change).await?;
            if held.iter().any(|input| input.submission_id == current) {
                break true;
            }
            // Refused as busy under that identity: perhaps the agent got it under the next one.
            if !held.iter().any(|input| input.submission_id == next) {
                break false;
            }
            current = next;
        };
        if waits && let Ok(mut empty) = self.empty_queues.lock() {
            empty.remove(&session_id);
        }
        Ok(waits)
    }

    /// The submit call that delivers `next` to the session's current native target.
    async fn queued_submit_call(
        state: &Arc<crate::ServerState>,
        session_id: SessionId,
        next: &bcode_session_models::external_harness::QueuedNativeInput,
    ) -> Result<ManagedSessionCall, ManagedHarnessError> {
        let canonical = state
            .sessions
            .session_external_harness_state(session_id)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?
            .ok_or(ManagedHarnessError::StaleOwner)?;
        let target = canonical.target.ok_or(ManagedHarnessError::Unavailable)?;
        let submission = bcode_harness_models::HarnessSubmission {
            submission_id: next.submission_id.clone(),
            attempt_id: next.attempt_id.clone(),
            session_id: session_id.to_string(),
            generation: canonical.owner.generation,
            text: next.text.clone(),
            placement: bcode_harness_models::HarnessPlacement::NextTurn,
        };
        let call = ManagedSessionCall {
            session_id: Some(session_id.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: bcode_harness_models::HarnessRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: next.submission_id.clone(),
                instance: canonical.instance,
                kind: HarnessRequestKind::Submit { target, submission },
            },
        };
        Ok(call)
    }

    /// Deliver what the host decided about committed native approvals through the ordinary respond
    /// admission, whether or not a client is attached: the decision is recorded already. One that
    /// was not sent is tried again with the same response id, and the user may answer it
    /// meanwhile.
    async fn answer_by_policy(&self, session_id: SessionId) -> Result<bool, ManagedHarnessError> {
        // Whatever fails below pauses the next attempt.
        let deliveries = self.runtime.native_approvals().claim(session_id);
        let mut answered = false;
        // Each decision was made, and committed, with the page that raised the approval: deliver
        // exactly that answer and its reason.
        for delivery in deliveries {
            answered |= self.deliver_decision(session_id, delivery).await;
            if let Some(state) = self.state.upgrade() {
                state.activity_changes.for_session(session_id).notify();
            }
        }
        Ok(answered)
    }

    /// Deliver one decision of the host; whether the native agent took it.
    async fn deliver_decision(
        &self,
        session_id: SessionId,
        delivery: crate::harness::Delivery<'_>,
    ) -> bool {
        let request_id = delivery.approval.request_id.clone();
        let caller = ManagedCaller::HostDecision { session_id };
        let value = bcode_harness_models::HarnessResponseValue::Approval {
            approved: delivery.decision.approved,
            reason: delivery.decision.reason.clone(),
        };
        let respond = || {
            self.respond_to_native(
                &caller,
                session_id,
                &delivery.approval,
                delivery.response_id.clone(),
                value.clone(),
            )
        };
        let mut result = respond().await;
        if matches!(result, Err(error) if error != ManagedHarnessError::Uncertain)
            && matches!(self.awaits_answer(session_id, &request_id).await, Ok(false))
        {
            // An answer is recorded, and it may be this one if only its claim reported a failure.
            // The same response id never sends it again, but tells: then its result is uncertain.
            result = respond().await;
        }
        match result {
            Ok(response) => {
                delivery.settled();
                if let bcode_harness_models::HarnessServiceResponseKind::Failure {
                    response: failure,
                } = &response.kind
                {
                    tracing::warn!(target: "bcode_server::harness", session_id = %session_id, category = ?failure, "the native agent did not take the host's decision on an approval");
                    return false;
                }
                true
            }
            // It was sent, perhaps by an earlier attempt, and nobody knows whether it arrived.
            Err(ManagedHarnessError::Uncertain) => {
                tracing::warn!(target: "bcode_server::harness", session_id = %session_id, "the host's decision on a native approval has no certain result and is not sent again");
                delivery.settled();
                false
            }
            // An answer is claimed, which closes the request, before it is sent. A request that is
            // still open got none, so it is safe to try again.
            Err(error) => {
                if matches!(self.awaits_answer(session_id, &request_id).await, Ok(false)) {
                    tracing::debug!(target: "bcode_server::harness", session_id = %session_id, "a native approval that the host decided is answered already or gone");
                    delivery.settled();
                } else if delivery.is_revoked() {
                    tracing::debug!(target: "bcode_server::harness", session_id = %session_id, "the session left permission bypass; the user answers a native approval");
                    self.runtime
                        .native_decision_undelivered(session_id, &request_id);
                    delivery.settled();
                } else {
                    tracing::warn!(target: "bcode_server::harness", session_id = %session_id, category = %error, "the host's decision on a native approval was not delivered; trying again");
                    self.runtime
                        .native_decision_undelivered(session_id, &request_id);
                }
                false
            }
        }
    }

    /// Reserve the request that a parent's tool call approves, if the parent's turn could do now
    /// what the child's native agent asks for without asking anybody. `None` for any other call, and
    /// for an approval that is claimed already, which only tells what became of it.
    ///
    /// # Errors
    /// * `UserAnswers` when the parent would have to ask.
    /// * `Conflict` when somebody else's answer is on its way, or the request is not known yet or takes
    ///   no answer any more.
    async fn reserve_for_parent(
        &self,
        state: &Arc<crate::ServerState>,
        caller: &ManagedCaller,
        call: &ManagedSessionCall,
    ) -> Result<Option<crate::harness::Reservation<'_>>, ManagedHarnessError> {
        let Some((parent, child, request_id)) = approval_by_parent(caller, call) else {
            return Ok(None);
        };
        let Some(request) = self.open_request(child, request_id).await? else {
            // It may be recorded any moment, and nobody would have judged it then.
            let claimed = state
                .sessions
                .read_external_harness_retained_request(child, &call.harness)
                .await;
            return match claimed {
                Ok(Some(_)) => Ok(None),
                Ok(None) => Err(ManagedHarnessError::Conflict),
                Err(bcode_session::SessionError::EventSerialization(_)) => {
                    Err(ManagedHarnessError::Conflict)
                }
                Err(_) => Err(ManagedHarnessError::Storage),
            };
        };
        let reservation = self
            .runtime
            .reserve_answer(child, request_id)
            .ok_or(ManagedHarnessError::Conflict)?;
        if let Some(turn) = self.tool_queues.turn_authority(state, parent).await
            && crate::harness::native_policy::parent_may_approve(
                state,
                (parent, child),
                &turn,
                &call.harness.instance.plugin_id,
                &request,
                reservation.request(),
            )
            .await
        {
            return Ok(Some(reservation));
        }
        // It waits for the user again, also for a view that looked meanwhile.
        drop(reservation);
        state.activity_changes.for_session(child).notify();
        Err(ManagedHarnessError::UserAnswers)
    }

    /// Whether the session's current native process waits for an answer to `request_id` and none
    /// is recorded.
    async fn awaits_answer(
        &self,
        session_id: SessionId,
        request_id: &str,
    ) -> Result<bool, ManagedHarnessError> {
        self.open_request(session_id, request_id)
            .await
            .map(|request| request.is_some())
    }

    /// The request `request_id` of the session's current native process, unless an answer to it is
    /// recorded or it was withdrawn.
    async fn open_request(
        &self,
        session_id: SessionId,
        request_id: &str,
    ) -> Result<Option<bcode_harness_models::HarnessInteraction>, ManagedHarnessError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        let canonical = state
            .sessions
            .session_external_harness_state(session_id)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?
            .ok_or(ManagedHarnessError::StaleOwner)?;
        let interaction = state
            .sessions
            .external_harness_interaction(&canonical.owner, request_id)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?;
        drop(state);
        Ok(interaction.filter(|interaction| interaction.generation == canonical.owner.generation))
    }

    /// Answer `interaction` of the session's current native conversation through the ordinary
    /// respond admission.
    async fn respond_to_native(
        &self,
        caller: &ManagedCaller,
        session_id: SessionId,
        interaction: &bcode_harness_models::HarnessInteraction,
        response_id: String,
        value: bcode_harness_models::HarnessResponseValue,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        let canonical = state
            .sessions
            .session_external_harness_state(session_id)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?
            .ok_or(ManagedHarnessError::StaleOwner)?;
        drop(state);
        let call = ManagedSessionCall {
            session_id: Some(session_id.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: bcode_harness_models::HarnessRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: response_id.clone(),
                instance: canonical.instance,
                kind: HarnessRequestKind::Respond {
                    target: canonical.target.ok_or(ManagedHarnessError::StaleOwner)?,
                    response: bcode_harness_models::HarnessResponse {
                        response_id,
                        request_id: interaction.request_id.clone(),
                        session_id: session_id.to_string(),
                        generation: interaction.generation,
                        value,
                    },
                },
            },
        };
        self.execute(caller, call).await
    }

    /// Send the oldest queued input once the native agent is idle, through the same admission
    /// and canonical claim as any submit.
    ///
    /// An input that did not go out stays queued, however often that happens, and is tried again
    /// after new evidence about native turns: until then the answer would be the same. One that
    /// was refused as busy waits under fresh identities. Only a recorded delivery, refusal for
    /// another reason, or uncertain outcome ends the wait; history tells each of them, and an
    /// uncertain one is never sent again. What Bcode itself refuses for good is such a refusal.
    async fn release_queued(
        &self,
        caller: &ManagedCaller,
        session_id: SessionId,
    ) -> Result<bool, ManagedHarnessError> {
        // Read before the attempt, so that evidence which arrives meanwhile counts as new.
        let evidence = self.runtime.turn_evidence(session_id);
        if self.runtime.holds_input(session_id)
            || self
                .empty_queues
                .lock()
                .is_ok_and(|empty| empty.contains(&session_id))
            || self
                .refused_at
                .lock()
                .is_ok_and(|refused| refused.get(&session_id) == Some(&evidence))
        {
            return Ok(false);
        }
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        // It would only fail for the same reason.
        if state.usage_limits.holds_input(session_id) {
            return Ok(false);
        }
        // Marked before the look: an input that is queued after it clears the mark again.
        if let Ok(mut empty) = self.empty_queues.lock() {
            empty.insert(session_id);
        }
        let held = state
            .sessions
            .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
            .await;
        if !matches!(&held, Ok(held) if held.is_empty())
            && let Ok(mut empty) = self.empty_queues.lock()
        {
            empty.remove(&session_id);
        }
        let held = held.map_err(|_| ManagedHarnessError::Storage)?;
        let is_host = |input: &bcode_session_models::external_harness::QueuedNativeInput| {
            crate::harness_wake::is_host_message(&input.submission_id)
        };
        // What the user queued does not wait for what holds back a message of the host.
        let waits = held.iter().any(is_host) && {
            let states = self.runtime.native_session_states(session_id);
            let holds_back = crate::harness_wake::holds_back(&state, session_id, &states);
            Box::pin(holds_back).await.is_some()
        };
        let Some(next) = (held.into_iter()).find(|input| !(waits && is_host(input))) else {
            return Ok(false);
        };
        let call = Self::queued_submit_call(&state, session_id, &next).await?;
        let _releasing = {
            // Claim it for sending only if it was not withdrawn meanwhile.
            let _decision = self.queue_decisions.lock().await;
            let still_held = state
                .sessions
                .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
                .await
                .map_err(|_| ManagedHarnessError::Storage)?
                .iter()
                .any(|input| input.submission_id == next.submission_id);
            if !still_held {
                return Ok(true);
            }
            // Another release that sends it now also puts into the queue what became of it.
            let Some(releasing) = Releasing::begin(&self.releasing, &next.submission_id) else {
                return Ok(false);
            };
            releasing
        };
        drop(state);
        let request = call.harness.clone();
        let presumed = self.runtime.presumed_at_rest(session_id);
        let outcome = self.execute(caller, call).await;
        let settled = self
            .settle_released(session_id, &next, &request, &outcome)
            .await?;
        if settled == Released::Refused && presumed {
            // It neither has a turn nor takes a message.
            let owner = self.owners.lock().await.get(&session_id).cloned();
            if let Some(owner) = owner
                && self.shows_no_turn(&owner, &request.instance).await
                && self.release_resumable(&owner).await?
            {
                tracing::warn!(target: "bcode_server::harness", session_id = %session_id, generation = owner.generation, "let go of a native agent that is at rest and takes no input");
                return Ok(true);
            }
        }
        if settled == Released::Refused
            && let Ok(mut refused) = self.refused_at.lock()
        {
            refused.insert(session_id, evidence);
        }
        Ok(settled == Released::Settled)
    }

    /// Put into the queue what became of its released input `next`.
    async fn settle_released(
        &self,
        session_id: SessionId,
        next: &bcode_session_models::external_harness::QueuedNativeInput,
        request: &bcode_harness_models::HarnessRequest,
        outcome: &Result<HarnessServiceResponse, ManagedHarnessError>,
    ) -> Result<Released, ManagedHarnessError> {
        use bcode_harness_models::{HarnessFailure, HarnessServiceResponseKind as Kind};
        use bcode_session::NativeInputQueueChange as Change;
        let submission_id = next.submission_id.clone();
        // Refused identities are recorded, so another delivery needs fresh ones.
        let new_submission_id =
            bcode_session_view::external_projection::next_resend_submission_id(&submission_id);
        let new_attempt_id = uuid::Uuid::new_v4().to_string();
        match outcome {
            Ok(HarnessServiceResponse {
                kind:
                    Kind::Failure {
                        response: HarnessFailure::Conflict,
                    },
                ..
            }) => {
                let change = Change::Renew {
                    submission_id,
                    new_submission_id,
                    new_attempt_id,
                };
                if !self.drop_revoked(session_id, &next.submission_id).await? {
                    self.change_queue(session_id, change).await?;
                }
                Ok(Released::Refused)
            }
            Ok(_) | Err(ManagedHarnessError::Uncertain) => {
                self.change_queue(session_id, Change::Remove(submission_id))
                    .await?;
                Ok(Released::Settled)
            }
            // Refused before any claim. What was in the way, such as storage that did not answer,
            // need not show in the native evidence, so the next page tries again.
            Err(error) => {
                tracing::debug!(target: "bcode_server::harness", category = %error, "queued input was not admitted and stays queued");
                // Or an earlier daemon ended while it delivered this input. The conversation has a
                // new generation since, so its recorded request is another one than this. History
                // tells what is known of it: only one refused as busy may be sent again.
                let change = Change::SettleRecorded {
                    submission_id: submission_id.clone(),
                    new_submission_id: new_submission_id.clone(),
                    new_attempt_id: new_attempt_id.clone(),
                };
                if !self.change_queue(session_id, change).await?.contains(next) {
                    return Ok(Released::Settled);
                }
                if self.drop_revoked(session_id, &submission_id).await? {
                    return Ok(Released::Settled);
                }
                // These do not heal, and nothing behind this input would ever be sent. Whether a
                // caller is authorized depends on who attaches, so that one waits.
                let refusal = match error {
                    ManagedHarnessError::Invalid => HarnessFailure::InvalidRequest,
                    ManagedHarnessError::Unsupported => HarnessFailure::Unsupported,
                    _ => return Ok(Released::Waiting),
                };
                // Under its present identities a refusal that is recorded only in part would look like
                // a lost delivery. The input leaves the queue once history tells of the refusal.
                let change = Change::Renew {
                    submission_id,
                    new_submission_id: new_submission_id.clone(),
                    new_attempt_id,
                };
                self.change_queue(session_id, change).await?;
                let recorded = self.record_refusal(session_id, request, refusal).await;
                if recorded.is_err() {
                    return Ok(Released::Waiting);
                }
                self.change_queue(session_id, Change::Remove(new_submission_id))
                    .await?;
                Ok(Released::Settled)
            }
        }
    }

    /// Stop holding `submission_id`, which the agent did not get, if it was to let the session go on
    /// and somebody cancelled that while it was being sent. Whether that was so.
    async fn drop_revoked(
        &self,
        session_id: SessionId,
        submission_id: &str,
    ) -> Result<bool, ManagedHarnessError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        if !submission_id.starts_with(crate::usage_limits::ASKED_ID)
            || !state.usage_limits.was_cancelled(session_id)
        {
            return Ok(false);
        }
        self.change_queue(
            session_id,
            bcode_session::NativeInputQueueChange::Remove(submission_id.to_owned()),
        )
        .await?;
        state.usage_limits.go_on_withdrawn(session_id);
        drop(state);
        Ok(true)
    }

    /// Record that `request` was refused for good without giving it to the native agent, so that
    /// the conversation tells it.
    async fn record_refusal(
        &self,
        session_id: SessionId,
        request: &bcode_harness_models::HarnessRequest,
        refusal: bcode_harness_models::HarnessFailure,
    ) -> Result<(), ManagedHarnessError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ManagedHarnessError::Unavailable)?;
        let owner = crate::harness::CanonicalHarnessStore::new(&state)
            .current_owner(session_id)
            .await?;
        drop(state);
        self.runtime.refuse(&owner, request, refusal).await
    }

    /// Admit the delegated child's current owner exactly as an Observe call, then drain one
    /// bounded native page through the observer guard under credential admission.
    async fn drain_delegated(
        &self,
        state: &Arc<crate::ServerState>,
        caller: &ManagedCaller,
        child: SessionId,
        limit: u16,
    ) -> Result<usize, ManagedHarnessError> {
        let snapshot = state
            .sessions
            .session_external_harness_state(child)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?
            .ok_or(ManagedHarnessError::Conflict)?;
        let call = ManagedSessionCall {
            session_id: Some(child.into()),
            harness: bcode_harness_models::HarnessRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: format!("delegated-admission:{}", uuid::Uuid::new_v4()),
                instance: snapshot.instance,
                kind: HarnessRequestKind::Observe {
                    request: bcode_harness_models::HarnessObserveRequest {
                        target: snapshot.target.ok_or(ManagedHarnessError::Conflict)?,
                        // Admission shape only: the drain reads the real committed actor cursor.
                        retention: None,
                        after: None,
                        limit,
                        wait_millis: 0,
                        native_verdicts: Vec::new(),
                    },
                },
            },
            parent_session_id: None,
            assistance_destination_session_id: None,
        };
        let owner = self.admission.existing(caller, &call).await?;
        Box::pin(crate::harness::with_credential_admission(
            caller.clone(),
            owner.clone(),
            call,
            crate::harness::drain_delegated_observations(state, &self.runtime, &owner, limit),
        ))
        .await
    }

    /// Admit the owner a call creates (fresh open) or addresses (every other operation).
    async fn admit_owner(
        &self,
        caller: &ManagedCaller,
        call: &ManagedSessionCall,
    ) -> Result<HarnessOwner, ManagedHarnessError> {
        if matches!(&call.harness.kind, HarnessRequestKind::Open { request: value } if value.resume.is_none())
        {
            self.admission
                .create(caller, call)
                .await
                .inspect_err(|error| reject_stage("create", *error))
        } else {
            self.admission
                .existing(caller, call)
                .await
                .inspect_err(|error| reject_stage("existing_owner", *error))
        }
    }

    /// Interrupt only the turn the caller named, through the client application when present.
    async fn interrupt_admitted(
        &self,
        application: Option<&crate::harness::ManagedHarnessApplication<'_, S, DaemonTransport>>,
        owner: &HarnessOwner,
        control: bcode_harness_models::HarnessControlRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let expected = control.expected_submission_id;
        if let Some(app) = application {
            app.cancel_turn(owner.session_id, control.mutation_id, expected)
                .await
        } else {
            self.runtime
                .cancel_turn(owner, control.mutation_id, expected)
                .await
        }
    }

    async fn inspect_admitted(
        &self,
        application: Option<&crate::harness::ManagedHarnessApplication<'_, S, DaemonTransport>>,
        owner: &HarnessOwner,
        request_id: String,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let value = if let Some(app) = application {
            app.inspect(owner.session_id, request_id.clone()).await?
        } else {
            self.runtime.inspect(owner, request_id.clone()).await?
        };
        Ok(HarnessServiceResponse {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id,
            operation: bcode_harness_models::HarnessOperation::Inspect,
            kind: bcode_harness_models::HarnessServiceResponseKind::Inspection { response: value },
        })
    }

    /// Best-effort release evidence after an explicit Close. The Close outcome itself is
    /// already canonical; missing release evidence only means the session is not recoverable.
    async fn record_explicit_release(
        &self,
        state: &Arc<crate::ServerState>,
        owner: &HarnessOwner,
        mutation: Option<String>,
        result: &Result<HarnessServiceResponse, ManagedHarnessError>,
    ) {
        let (Some(mutation), Ok(response)) = (mutation, result) else {
            return;
        };
        if !matches!(
            &response.kind,
            bcode_harness_models::HarnessServiceResponseKind::Acknowledged { .. }
        ) {
            return;
        }
        if crate::harness::recovery_published()
            && let Err(error) =
                record_shutdown_transport_release(Vec::new(), state, owner, mutation, response)
                    .await
        {
            tracing::info!(target: "bcode_server::harness", category = %error, "managed transport release evidence unavailable; session is not recoverable");
        }
        // An acknowledged Close leaves no transport for shutdown cleanup to close again.
        self.owners.lock().await.remove(&owner.session_id);
    }

    async fn observe_admitted(
        &self,
        application: Option<&crate::harness::ManagedHarnessApplication<'_, S, DaemonTransport>>,
        owner: &HarnessOwner,
        request_id: String,
        value: bcode_harness_models::HarnessObserveRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let value = if let Some(app) = application {
            app.observe(
                owner.session_id,
                request_id.clone(),
                value.after,
                value.limit,
                value.wait_millis,
            )
            .await?
        } else {
            self.runtime
                .observe(
                    owner,
                    request_id.clone(),
                    value.after,
                    value.limit,
                    value.wait_millis,
                )
                .await?
        };
        Ok(HarnessServiceResponse {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id,
            operation: bcode_harness_models::HarnessOperation::Observe,
            kind: bcode_harness_models::HarnessServiceResponseKind::Observations {
                response: value,
            },
        })
    }

    async fn admit_tool_queue(
        &self,
        state: &Arc<crate::ServerState>,
        caller: &ManagedCaller,
        owner: &HarnessOwner,
        call: &ManagedSessionCall,
    ) -> Result<Option<bcode_harness_models::ManagedToolQueueScope>, ManagedHarnessError> {
        // Retained-result early return must precede this admission; replay never issues grants.
        if matches!(
            call.harness.kind,
            HarnessRequestKind::Interrupt { .. } | HarnessRequestKind::Close { .. }
        ) {
            self.tool_queues.revoke(state, owner.session_id).await;
            Ok(None)
        } else if matches!(call.harness.kind, HarnessRequestKind::Configure { .. }) {
            // Configuration neither issues nor revokes native tool grants.
            Ok(None)
        } else {
            self.tool_queues.install(state, caller, call).await
        }
    }

    /// Take a message by which somebody lets a session go on while another such message is queued, as
    /// by an earlier daemon. `None` when none is queued.
    ///
    /// Whoever asks again stays attached like the first, who may be gone, so that the queue goes out.
    /// Only words that are not queued yet are queued too, and they take the place of those of Bcode.
    /// When these are being sent already, or were sent, the session goes on with them, and the new ones are refused:
    /// the agent gets one or the other.
    async fn queue_another_go_on(
        &self,
        state: &Arc<crate::ServerState>,
        owner: &HarnessOwner,
        request_id: &str,
        submission: &bcode_harness_models::HarnessSubmission,
    ) -> Result<Option<HarnessServiceResponse>, ManagedHarnessError> {
        let session = owner.session_id;
        // Nothing begins to be sent while this decides.
        let decision = self.queue_decisions.lock().await;
        // Looked at before the queue: what was sent leaves the queue first.
        let sent_now = self
            .releasing
            .lock()
            .map_err(|_| ManagedHarnessError::Unavailable)?
            .clone();
        let queued = queued_go_ons(state, session).await?;
        if queued.is_empty() {
            return Ok(None);
        }
        if state.usage_limits.was_cancelled(session) {
            return Err(ManagedHarnessError::WentOn);
        }
        let says_nothing_new = says_only_go_on(&submission.text)
            || queued.iter().any(|input| input.text == submission.text);
        let words = (queued.iter()).find(|input| says_only_go_on(&input.text));
        if says_nothing_new {
            // What is queued says it.
        } else if let Some(words) = words {
            if sent_now.contains(&words.submission_id) {
                return Err(ManagedHarnessError::WentOn);
            }
            let input = bcode_session_models::external_harness::QueuedNativeInput {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
                text: submission.text.clone(),
                queued_at_ms: words.queued_at_ms,
            };
            let change = bcode_session::NativeInputQueueChange::Replace {
                submission_id: words.submission_id.clone(),
                input: input.clone(),
            };
            if !self.change_queue(session, change).await?.contains(&input) {
                // An earlier daemon delivered them, and ended before they left the queue.
                return Err(ManagedHarnessError::WentOn);
            }
            // What it waits for may never come.
            end_silent_turn_in_background(self.state.clone(), session);
        } else if self
            .hold_while_busy(state, owner, request_id, submission)
            .await?
            .is_none()
        {
            // The queue went out meanwhile.
            return Ok(None);
        }
        drop(decision);
        // The limit may have been reached again meanwhile, which would hold the queue back.
        let now = crate::current_unix_millis();
        let _ = (state.usage_limits).turn_begins(session, &submission.submission_id, now);
        // Whoever cancelled it after the look above may not have seen this one in the queue.
        if state.usage_limits.was_cancelled(session) {
            self.withdraw_queued_input(session, &submission.submission_id)
                .await?;
            return Err(ManagedHarnessError::WentOn);
        }
        Ok(Some(queued_receipt(request_id, submission)))
    }

    /// Deliver a message, or hold it while the agent is busy.
    async fn submit_admitted(
        &self,
        state: &Arc<crate::ServerState>,
        application: Option<&crate::harness::ManagedHarnessApplication<'_, S, DaemonTransport>>,
        owner: &HarnessOwner,
        request_id: &str,
        submission: bcode_harness_models::HarnessSubmission,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let goes_on = crate::usage_limits::is_go_on(&submission.submission_id);
        // One that was queued has let the session go on already.
        let was_queued = self
            .releasing
            .lock()
            .is_ok_and(|releasing| releasing.contains(&submission.submission_id));
        let asked = submission
            .submission_id
            .starts_with(crate::usage_limits::ASKED_ID);
        if asked && was_queued && state.usage_limits.was_cancelled(owner.session_id) {
            return Err(ManagedHarnessError::WentOn);
        }
        let counts_as = if was_queued {
            ""
        } else {
            &submission.submission_id
        };
        if goes_on || asked && !was_queued {
            // It took a while to get here. Somebody who was faster must not be followed by it.
            let session = owner.session_id;
            if goes_on && self.runtime.holds_input(session) {
                return Err(ManagedHarnessError::Conflict);
            }
            if asked
                && let Some(queued) = self
                    .queue_another_go_on(state, owner, request_id, &submission)
                    .await?
            {
                return Ok(queued);
            }
            if let Some(position) = state.usage_limits.position(session)
                && crate::usage_limits::moved_on(&state.sessions, session, position)
                    .await
                    .map_err(|_| ManagedHarnessError::Unavailable)?
            {
                if goes_on {
                    state
                        .usage_limits
                        .forget_claimed(session, &submission.submission_id);
                }
                return Err(ManagedHarnessError::WentOn);
            }
        }
        // The limit was reached again while somebody's message to go on was queued. That one says it
        // now, perhaps in words of its own. It is looked for before the wait ends: a cancellation
        // after that withdraws it, and nothing may be sent in its place.
        let is_said = goes_on && !queued_go_ons(state, owner.session_id).await?.is_empty();
        // Whoever sends something goes on before the usage limit is known to be reset.
        let now = crate::current_unix_millis();
        let waited = state
            .usage_limits
            .turn_begins(owner.session_id, counts_as, now)
            .map_err(|_| ManagedHarnessError::WentOn)?;
        if is_said {
            return Ok(queued_receipt(request_id, &submission));
        }
        let result = async {
            let Some(app) = application else {
                return self.runtime.submit(owner, submission).await;
            };
            // What the user queued follows the message to go on.
            let held = if goes_on {
                None
            } else {
                self.hold_while_busy(state, owner, request_id, &submission)
                    .await?
            };
            match held {
                Some(held) => Ok(held),
                None => app.submit(owner.session_id, submission).await,
            }
        }
        .await;
        if let Some(waited) = waited
            && not_delivered(&result)
        {
            let now = crate::current_unix_millis();
            state
                .usage_limits
                .turn_refused(owner.session_id, waited, now);
        }
        result
    }

    async fn execute_admitted(
        &self,
        state: &Arc<crate::ServerState>,
        caller: &ManagedCaller,
        owner: &HarnessOwner,
        call: ManagedSessionCall,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let check = |session: &str, generation: u64| {
            if session == owner.session_id.to_string() && generation == owner.generation {
                Ok(())
            } else {
                Err(ManagedHarnessError::StaleOwner)
            }
        };
        let application =
            match caller {
                ManagedCaller::Client(client) => Some(
                    crate::harness::ManagedHarnessApplication::new(state, *client, &self.runtime),
                ),
                ManagedCaller::Invocation { .. }
                | ManagedCaller::ParentDelegation { .. }
                | ManagedCaller::Decision { .. }
                | ManagedCaller::HostDecision { .. } => None,
            };
        let request_id = call.harness.request_id;
        let result = match call.harness.kind {
            HarnessRequestKind::Inspect => {
                self.inspect_admitted(application.as_ref(), owner, request_id)
                    .await
            }
            HarnessRequestKind::Open { request: value } => {
                check(&value.session_id, value.generation)?;
                if let Some(app) = &application {
                    app.open(owner, value).await
                } else {
                    self.runtime.open(owner, value).await
                }
            }
            HarnessRequestKind::Submit { submission, .. } => {
                check(&submission.session_id, submission.generation)?;
                self.submit_admitted(state, application.as_ref(), owner, &request_id, submission)
                    .await
            }
            HarnessRequestKind::Respond { response, .. } => {
                check(&response.session_id, response.generation)?;
                if let Some(app) = &application {
                    app.respond(owner.session_id, response).await
                } else {
                    self.runtime.respond(owner, response).await
                }
            }
            HarnessRequestKind::Observe { request: value } => {
                check(value.target.session_id(), value.target.generation())?;
                self.observe_admitted(application.as_ref(), owner, request_id, value)
                    .await
            }
            HarnessRequestKind::Interrupt { request: value } => {
                check(value.target.session_id(), value.target.generation())?;
                self.interrupt_admitted(application.as_ref(), owner, value)
                    .await
            }
            HarnessRequestKind::Close { request: value } => {
                check(value.target.session_id(), value.target.generation())?;
                if let Some(app) = &application {
                    app.close(owner.session_id, value.mutation_id).await
                } else {
                    self.runtime.close(owner, value.mutation_id).await
                }
            }
            HarnessRequestKind::Reconcile { request: value } => {
                check(&value.session_id, value.generation)?;
                if let Some(app) = &application {
                    app.reconcile(owner.session_id, request_id, value).await
                } else {
                    self.runtime.reconcile(owner, request_id, value).await
                }
            }
            HarnessRequestKind::Configure { request: value } => {
                check(value.target.session_id(), value.target.generation())?;
                // Mid-session configuration is an interactive client control only.
                let Some(app) = &application else {
                    return Err(ManagedHarnessError::Unsupported);
                };
                app.configure(owner.session_id, value.mutation_id, value.setting)
                    .await
            }
            // Native auth envelopes are never accepted from ordinary/model callers.
            HarnessRequestKind::AuthStatus { .. }
            | HarnessRequestKind::AuthBegin { .. }
            | HarnessRequestKind::AuthContinue { .. }
            | HarnessRequestKind::AuthCancel { .. } => Err(ManagedHarnessError::Invalid),
        };
        drop(application);
        result
    }
}

/// Whether the agent certainly did not get the input that `result` answers.
fn not_delivered(result: &Result<HarnessServiceResponse, ManagedHarnessError>) -> bool {
    use bcode_harness_models::{
        HarnessDeliveryState, HarnessFailure, HarnessServiceResponseKind as Kind,
    };
    match result {
        Ok(response) => match &response.kind {
            Kind::Failure { response } => *response != HarnessFailure::Uncertain,
            Kind::Receipt { response } => response.state == HarnessDeliveryState::Rejected,
            _ => false,
        },
        Err(ManagedHarnessError::Uncertain | ManagedHarnessError::Deadline) => false,
        Err(_) => true,
    }
}

impl crate::ServerState {
    /// Install canonical persistence and admission atomically for this daemon. There is no
    /// default/fake store. Must run during startup before admitting managed operations.
    /// # Errors
    /// Rejects installation during shutdown and replacing the runtime after installation.
    pub fn install_managed_sessions<
        S: ManagedHarnessStore + 'static,
        A: ManagedSessionAdmission + 'static,
    >(
        self: &Arc<Self>,
        store: S,
        admission: A,
    ) -> Result<(), ManagedHarnessError> {
        if self
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ManagedHarnessError::Unavailable);
        }
        let backend = CanonicalBackend {
            state: Arc::downgrade(self),
            runtime: ManagedHarnessRuntime::new(store, DaemonTransport(Arc::downgrade(self)))
                .with_usage_limits(Arc::clone(&self.usage_limits)),
            admission,
            owners: tokio::sync::Mutex::new(std::collections::BTreeMap::new()),
            tool_queues: crate::harness::ToolQueueHost::default(),
            watches: crate::harness::ObservationWatches::default(),
            releasing: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            empty_queues: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            refused_at: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            queue_decisions: tokio::sync::Mutex::new(()),
            released: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            letting_go: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        };
        self.managed_sessions
            .set(Arc::new(backend))
            .map_err(|_| ManagedHarnessError::Conflict)
    }
}

#[must_use]
pub fn failure(error: ManagedHarnessError) -> ErrorResponse {
    let code = match error {
        ManagedHarnessError::Invalid => "managed_session_invalid",
        ManagedHarnessError::ConfigurationRefused(_) => {
            crate::harness::configuration_views::REFUSED_CODE
        }
        ManagedHarnessError::Storage => "managed_session_storage_unavailable",
        ManagedHarnessError::StaleOwner => "managed_session_stale_owner",
        ManagedHarnessError::Unauthorized => "managed_session_unauthorized",
        ManagedHarnessError::UserAnswers => "managed_session_user_answers",
        ManagedHarnessError::SignedOut => "managed_session_signed_out",
        ManagedHarnessError::Starting => managed::SESSION_STARTING,
        ManagedHarnessError::Conflict => "managed_session_conflict",
        ManagedHarnessError::WentOn => "managed_session_went_on",
        ManagedHarnessError::Uncertain => "managed_session_uncertain",
        ManagedHarnessError::Unavailable => "managed_session_unavailable",
        ManagedHarnessError::Deadline => "managed_session_deadline",
        ManagedHarnessError::Unsupported => "managed_session_unsupported",
    };
    ErrorResponse::new(code, error.to_string())
}

/// The session an explicit observe reads.
fn observed_session(call: &ManagedSessionCall) -> Option<SessionId> {
    match &call.harness.kind {
        HarnessRequestKind::Observe { request: value } => value.target.session_id().parse().ok(),
        _ => None,
    }
}

/// Deliver what the host decided for `session_id`, without keeping a client waiting for a native
/// agent that is slow to take it. The backend logs a failure and keeps the decision.
fn deliver_in_background(state: std::sync::Weak<crate::ServerState>, session_id: SessionId) {
    tokio::spawn(async move {
        let backend = state
            .upgrade()
            .and_then(|state| state.managed_sessions.get().cloned());
        if let Some(backend) = backend {
            let _ = backend.apply_agent_policy(session_id).await;
        }
    });
}

/// Input began to wait for the native turn of `session_id`: see at once whether that can still end.
fn end_silent_turn_in_background(
    state: std::sync::Weak<crate::ServerState>,
    session_id: SessionId,
) {
    tokio::spawn(async move {
        let backend = state
            .upgrade()
            .and_then(|state| state.managed_sessions.get().cloned());
        if let Some(backend) = backend {
            let _ = backend.end_silent_turn(session_id).await;
        }
    });
}

/// After an explicit observe, the agent's policy answers the approvals it decides and queued
/// input goes out once the native agent is idle, so neither waits for an attached client.
async fn after_observe(
    backend: &dyn ManagedSessionBackend,
    caller: &ManagedCaller,
    session_id: Option<SessionId>,
) {
    if let Some(session_id) = session_id {
        let _ = backend.apply_agent_policy(session_id).await;
        let _ = backend.release_queued_input(caller, session_id).await;
    }
}

/// The response frame carrying endpoint `E`'s `response`.
fn respond<E: bcode_plugin_sdk::TypedServiceEndpoint>(
    response: &E::Response,
) -> Result<ManagedSessionResponse, ErrorResponse>
where
    E::Response: serde::Serialize,
{
    ManagedSessionResponse::new::<E>(response).map_err(|_| failure(ManagedHarnessError::Invalid))
}

/// Decode endpoint `E`'s request from `request`'s frame.
fn decode<E: bcode_plugin_sdk::TypedServiceEndpoint>(
    request: &ManagedSessionRequest,
) -> Result<E::Request, ErrorResponse>
where
    E::Request: serde::de::DeserializeOwned,
{
    request
        .decode::<E>()
        .map_err(|_| failure(ManagedHarnessError::Invalid))
}

/// Admit an interactive client to its own selected session.
async fn admit_client_session(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    session_id: SessionId,
) -> Result<(), ErrorResponse> {
    let ManagedCaller::Client(client) = caller else {
        return Err(failure(ManagedHarnessError::Unsupported));
    };
    crate::session_operations::require_selected_location(state, session_id)
        .await
        .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
    if state
        .active_session_namespace_mismatch(session_id, *client)
        .await
        .is_some()
    {
        return Err(failure(ManagedHarnessError::StaleOwner));
    }
    Ok(())
}

/// Read, or withdraw one of, the input held for an interactive client's own session.
async fn dispatch_queued_input(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    session_id: SessionId,
    withdraw: Option<&str>,
) -> Result<managed::ManagedQueuedInput, ErrorResponse> {
    admit_client_session(state, caller, session_id).await?;
    let withdrawn = match withdraw {
        Some(submission_id) => {
            let backend = state
                .managed_sessions
                .get()
                .ok_or_else(|| failure(ManagedHarnessError::Unavailable))?;
            backend
                .withdraw_queued_input(session_id, submission_id)
                .await
                .map_err(failure)?
        }
        None => false,
    };
    let queued = state
        .sessions
        .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
        .await
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    Ok(managed::ManagedQueuedInput {
        queued: queued.into_iter().map(Into::into).collect(),
        withdrawn,
    })
}

async fn dispatch_binding(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    session_id: SessionId,
) -> Result<Option<managed::ManagedSessionTargetSnapshot>, ErrorResponse> {
    admit_client_session(state, caller, session_id).await?;
    let look = state.opening_agents.look(session_id);
    let canonical = state
        .sessions
        .session_external_harness_state(session_id)
        .await
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    if let Some(value) = &canonical {
        if value.owner.session_id != session_id {
            return Err(failure(ManagedHarnessError::StaleOwner));
        }
        if let Some(target) = &value.target {
            target
                .validate_owner(&session_id.to_string(), value.owner.generation)
                .map_err(|_| failure(ManagedHarnessError::Storage))?;
        }
    }
    // "No agent" would have the caller give the next message to another one.
    if canonical
        .as_ref()
        .is_some_and(|value| value.target.is_none())
        && look.saw_opening()
    {
        return Err(failure(ManagedHarnessError::Starting));
    }
    let snapshot = canonical.and_then(|value| {
        value
            .target
            .map(|target| managed::ManagedSessionTargetSnapshot {
                session_id: value.owner.session_id.into(),
                instance: value.instance,
                target,
            })
    });
    if let Some(value) = &snapshot {
        value
            .validate()
            .map_err(|_| failure(ManagedHarnessError::Storage))?;
        if SessionId::from(value.session_id) != session_id {
            return Err(failure(ManagedHarnessError::StaleOwner));
        }
    }
    Ok(snapshot)
}

async fn dispatch_attachment_poll(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    query: &managed::ManagedSessionPollRequest,
) -> Result<(), ErrorResponse> {
    query
        .validate()
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let backend = state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Unavailable))?;
    backend
        .poll_observations(caller, query, 0)
        .await
        .map_err(failure)?;
    // The page may have raised approvals that the host decided.
    deliver_in_background(Arc::downgrade(state), SessionId::from(query.session_id));
    Ok(())
}

async fn dispatch_attachment_watch(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    query: &managed::ManagedSessionPollRequest,
) -> Result<(), ErrorResponse> {
    query
        .validate()
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Unavailable))?
        .watch_observations(caller, query)
        .await
        .map_err(failure)?;
    Ok(())
}

/// Reconstructed end evidence for a transport whose daemon ended without releasing it (for
/// example it was killed). Requires the exact previous owner to be another daemon whose
/// published execution lifetime is released; the lifetime is re-verified at preparation.
async fn abandoned_transport(
    state: &Arc<crate::ServerState>,
    snapshot: &bcode_session_models::external_harness::ExternalHarnessState,
) -> Result<
    (
        u64,
        bcode_session_models::external_harness::ExternalHarnessTransportRelease,
    ),
    ManagedHarnessError,
> {
    use bcode_session_models::external_harness::ABANDONED_TRANSPORT_EVIDENCE;
    let previous = &snapshot.owner;
    let location = state
        .daemon_status
        .state_location_id
        .clone()
        .ok_or(ManagedHarnessError::Conflict)?;
    if previous.daemon_id == state.daemon_status.instance_id {
        return Err(ManagedHarnessError::Conflict);
    }
    let binding = snapshot
        .binding
        .clone()
        .ok_or(ManagedHarnessError::Conflict)?;
    let artifact = bcode_daemon_lifecycle::released_execution_lifetime_artifact(
        &state.state_root,
        &previous.daemon_id,
        &location,
    )
    .ok_or(ManagedHarnessError::Conflict)?;
    let sequence = state
        .sessions
        .session_external_harness_abandonment_point(previous)
        .await
        .map_err(|_| ManagedHarnessError::Storage)?
        .ok_or(ManagedHarnessError::Conflict)?;
    Ok((
        sequence,
        bcode_session_models::external_harness::ExternalHarnessTransportRelease {
            follow_up_questions: Vec::new(),
            close_request_id: ABANDONED_TRANSPORT_EVIDENCE.into(),
            instance: snapshot.instance.clone(),
            binding,
            lifetime: bcode_session_models::external_harness::ExternalHarnessLifetime {
                daemon_instance_id: previous.daemon_id.clone(),
                artifact_id: artifact,
                state_location_id: location,
            },
            reap_id: ABANDONED_TRANSPORT_EVIDENCE.into(),
        },
    ))
}

fn recovery_intent(
    query: &bcode_plugin_sdk::managed_session::ManagedSessionRecoveryRequest,
    snapshot: bcode_session_models::external_harness::ExternalHarnessState,
    sequence: u64,
    release: bcode_session_models::external_harness::ExternalHarnessTransportRelease,
    abandoned: bool,
    directory: &std::path::Path,
) -> Result<
    (
        bcode_harness_models::HarnessRequest,
        bcode_session_models::external_harness::ExternalHarnessRecovery,
    ),
    ManagedHarnessError,
> {
    let generation = query
        .expected_generation
        .checked_add(1)
        .ok_or(ManagedHarnessError::Conflict)?;
    let mut binding = release.binding.clone();
    binding.generation = generation;
    let open = bcode_harness_models::HarnessOpenRequest {
        context: None,
        open_id: query.recovery_id.clone(),
        session_id: query.session_id.to_string(),
        generation,
        working_directory: directory
            .to_str()
            .ok_or(ManagedHarnessError::Invalid)?
            .to_owned(),
        resume: Some(binding),
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let request = bcode_harness_models::HarnessRequest {
        schema_version: 1,
        request_id: query.recovery_id.clone(),
        instance: snapshot.instance,
        kind: HarnessRequestKind::Open { request: open },
    };
    let recovery = bcode_session_models::external_harness::ExternalHarnessRecovery {
        previous_owner: snapshot.owner,
        release_event_sequence: sequence,
        release,
        abandoned,
        capabilities: snapshot.capabilities,
        resume_request:
            bcode_session_models::external_harness::ExternalHarnessRequest::from_request(&request)
                .map_err(|_| ManagedHarnessError::Invalid)?,
    };
    Ok((request, recovery))
}

async fn preflight_recovery_resume(
    state: &Arc<crate::ServerState>,
    view: &bcode_plugin::PluginServiceConfigView,
    request: bcode_harness_models::HarnessRequest,
) -> Result<(), ManagedHarnessError> {
    let HarnessRequestKind::Open { request: open } = request.kind else {
        return Err(ManagedHarnessError::Invalid);
    };
    let native = NativeRecoveryRequest {
        schema_version: 1,
        request_id: request.request_id,
        instance: request.instance,
        kind: NativeRecoveryKind::PrepareResume { request: open },
    };
    match native_recovery_service(state, view, &native).await? {
        NativeRecoveryResult::ResumeValidated { .. } => {}
        NativeRecoveryResult::TransportReleased { .. } => return Err(ManagedHarnessError::Invalid),
    }
    // A start that is known to fail is not recorded, so that the session can still be resumed once
    // the user has signed in.
    let agent = crate::harness::HarnessPluginTransport::with_view(Arc::clone(state), view.clone());
    let is_signed_out = Box::pin(agent.is_signed_out(&native.instance)).await;
    drop(agent);
    if is_signed_out {
        return Err(ManagedHarnessError::SignedOut);
    }
    Ok(())
}

async fn recovery_evidence(
    state: &Arc<crate::ServerState>,
    snapshot: &bcode_session_models::external_harness::ExternalHarnessState,
) -> Result<(u64, ExternalHarnessTransportRelease, bool), ErrorResponse> {
    let session_id = snapshot.owner.session_id;
    let mut released = state
        .sessions
        .session_external_harness_transport_release(&snapshot.owner)
        .await
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    // A native process that ended while this daemon kept running has no release yet:
    // release it now, as shutdown would have, so the conversation resumes.
    if released.is_none()
        && snapshot.owner.daemon_id == state.daemon_status.instance_id
        && let Some(backend) = state.managed_sessions.get()
    {
        if let Err(error) = backend.release_ended_transport(session_id).await {
            tracing::warn!(target: "bcode_server::harness", category = %error, "ended native transport could not be released for recovery");
            return Err(failure(error));
        }
        released = state
            .sessions
            .session_external_harness_transport_release(&snapshot.owner)
            .await
            .map_err(|_| failure(ManagedHarnessError::Storage))?;
    }
    Ok(if let Some((sequence, release)) = released {
        (sequence, release, false)
    } else {
        let (sequence, release) = abandoned_transport(state, snapshot)
            .await
            .map_err(failure)?;
        (sequence, release, true)
    })
}

async fn dispatch_recovery(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    query: bcode_plugin_sdk::managed_session::ManagedSessionRecoveryRequest,
) -> Result<HarnessServiceResponse, ErrorResponse> {
    query
        .validate()
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let session_id = SessionId::from(query.session_id);
    if !crate::harness::recovery_published() {
        return Err(failure(ManagedHarnessError::Unsupported));
    }
    let store = crate::harness::CanonicalHarnessStore::new(state);
    let admission = crate::harness::CanonicalManagedAdmission::new(store.clone());
    // Caller authorization precedes release discovery and all plugin preflight/native effects.
    admission
        .authorize_recovery_request(caller, session_id)
        .await
        .map_err(failure)?;
    let snapshot = state
        .sessions
        .session_external_harness_state(session_id)
        .await
        .map_err(|_| failure(ManagedHarnessError::Storage))?
        .ok_or_else(|| failure(ManagedHarnessError::Conflict))?;
    if snapshot.instance.instance_id != query.instance_id
        || snapshot.owner.generation != query.expected_generation
    {
        return Err(failure(ManagedHarnessError::StaleOwner));
    }
    let (sequence, release, abandoned) = recovery_evidence(state, &snapshot).await?;
    let summary = state
        .sessions
        .session_summary(session_id)
        .await
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    // From the durable intent on, history names no agent until this one is open.
    let _opening = state.opening_agents.begin(session_id);
    let prompts = release.follow_up_questions.clone();
    let mut expected = release.binding.clone();
    let (request, recovery) = recovery_intent(
        &query,
        snapshot,
        sequence,
        release,
        abandoned,
        &summary.working_directory,
    )
    .map_err(failure)?;
    let plugin_state = Arc::clone(state);
    // Resume runs under the caller's configuration, as creation does, so an installation
    // the user registered (rather than wrote into a configuration file) is found.
    let view = crate::harness::caller_configuration_view(state, caller)
        .await
        .map_err(failure)?;
    let owner = admission
        .prepare_recovery(caller, recovery, move |request| async move {
            preflight_recovery_resume(&plugin_state, &view, request).await
        })
        .await
        .map_err(failure)?;
    drop(admission);
    let backend = state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Unavailable))?;
    let call = ManagedSessionCall {
        session_id: Some(session_id.into()),
        harness: request,
        parent_session_id: None,
        assistance_destination_session_id: None,
    };
    // Canonical intent was CAS-published first. The retained claim authorizes one resume;
    // dropped acknowledgements remain uncertain and never trigger input/native replay.
    expected.generation = owner.generation;
    let result = backend
        .resume_recovery(caller, owner, call)
        .await
        .map_err(failure)?;
    if !abandoned
        && matches!(&result.kind, bcode_harness_models::HarnessServiceResponseKind::Opened { response }
        if response == &expected)
    {
        state
            .follow_ups
            .restore(session_id, expected.generation, prompts);
        state.activity_changes.for_session(session_id).notify();
    }
    Ok(result)
}

#[cfg(test)]
mod recovery_route_tests {
    use super::*;

    fn release_request() -> NativeRecoveryRequest {
        let session = SessionId::new().to_string();
        let instance = serde_json::from_value(serde_json::json!({
            "instance_id":"fixture","plugin_id":"fixture","executable":"/not-invoked","config_namespace":"fixture",
            "auth":{"provider_id":"fixture","profile":"native","credential_namespace":"fixture","custody":"native_managed"}
        })).unwrap();
        NativeRecoveryRequest {
            schema_version: 1,
            request_id: "close".into(),
            instance,
            kind: NativeRecoveryKind::ReleaseTransport {
                request: bcode_harness_models::HarnessControlRequest {
                    target: bcode_harness_models::HarnessSessionTarget::Confirmed {
                        session: bcode_harness_models::HarnessSessionBinding {
                            schema_version: 1,
                            session_id: session,
                            instance_id: "fixture".into(),
                            native_session_id: "exact-native".into(),
                            native_version: "exact-version".into(),
                            generation: 3,
                        },
                    },
                    mutation_id: "close".into(),
                    expected_submission_id: None,
                },
            },
        }
    }

    #[test]
    fn native_recovery_rejects_unknown_versions_unbounded_ids_and_nonresume_open() {
        let mut request = release_request();
        validate_native_recovery_request(&request).unwrap();
        request.schema_version = HARNESS_RECOVERY_SCHEMA_VERSION + 1;
        assert!(validate_native_recovery_request(&request).is_err());
        request.schema_version = HARNESS_RECOVERY_SCHEMA_VERSION;
        request.request_id = "x".repeat(bcode_harness_models::MAX_HARNESS_ID_BYTES + 1);
        assert!(validate_native_recovery_request(&request).is_err());
        request.request_id = "close".into();
        request.kind = NativeRecoveryKind::PrepareResume {
            request: bcode_harness_models::HarnessOpenRequest {
                context: None,
                open_id: "close".into(),
                session_id: SessionId::new().to_string(),
                generation: 1,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        };
        assert!(
            validate_native_recovery_request(&request).is_err(),
            "new native creation is not recovery"
        );
    }

    #[test]
    fn physical_release_requires_exact_target_mutation_and_nonempty_reap() {
        let request = release_request();
        let NativeRecoveryKind::ReleaseTransport { request: control } = &request.kind else {
            unreachable!()
        };
        let response = |target, mutation_id, reap_id| NativeRecoveryResponse {
            schema_version: 1,
            request_id: "close".into(),
            kind: NativeRecoveryResult::TransportReleased {
                target,
                mutation_id,
                reap_id,
            },
        };
        assert!(
            validate_native_recovery_result(
                &request,
                response(control.target.clone(), "close".into(), "reaped".into())
            )
            .is_ok()
        );
        assert!(
            validate_native_recovery_result(
                &request,
                response(control.target.clone(), "other".into(), "reaped".into())
            )
            .is_err()
        );
        assert!(
            validate_native_recovery_result(
                &request,
                response(control.target.clone(), "close".into(), String::new())
            )
            .is_err()
        );
        let mut foreign = control.target.clone();
        if let bcode_harness_models::HarnessSessionTarget::Confirmed { session: binding } =
            &mut foreign
        {
            binding.generation += 1;
        }
        assert!(
            validate_native_recovery_result(
                &request,
                response(foreign, "close".into(), "reaped".into())
            )
            .is_err()
        );
        let acknowledged = serde_json::json!({"schema_version":1,"request_id":"close","kind":{"kind":"acknowledged","mutation_id":"close"}});
        assert!(
            serde_json::from_value::<NativeRecoveryResponse>(acknowledged).is_err(),
            "Ack cannot deserialize as physical release"
        );
    }

    #[test]
    fn resume_preflight_must_preserve_exact_complete_intent() {
        let release = release_request();
        let NativeRecoveryKind::ReleaseTransport { request: control } = release.kind else {
            unreachable!()
        };
        let bcode_harness_models::HarnessSessionTarget::Confirmed { session: binding } =
            control.target
        else {
            unreachable!()
        };
        let open = bcode_harness_models::HarnessOpenRequest {
            context: None,
            open_id: "resume".into(),
            session_id: binding.session_id.clone(),
            generation: binding.generation,
            working_directory: "/workspace".into(),
            resume: Some(binding),
            parent_assistance: None,
            bridged_tools: Vec::new(),
        };
        let request = NativeRecoveryRequest {
            schema_version: 1,
            request_id: "resume".into(),
            instance: release.instance,
            kind: NativeRecoveryKind::PrepareResume {
                request: open.clone(),
            },
        };
        let response = |open| NativeRecoveryResponse {
            schema_version: 1,
            request_id: "resume".into(),
            kind: NativeRecoveryResult::ResumeValidated { request: open },
        };
        assert!(validate_native_recovery_result(&request, response(open.clone())).is_ok());
        let mut changed = open;
        changed.working_directory = "/foreign-workspace".into();
        assert!(validate_native_recovery_result(&request, response(changed)).is_err());
    }

    #[tokio::test]
    async fn unauthorized_recovery_route_has_no_effects() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let query = bcode_plugin_sdk::managed_session::ManagedSessionRecoveryRequest {
            session_id: SessionId::new().into(),
            instance_id: "fixture".into(),
            expected_generation: 1,
            recovery_id: "explicit".into(),
        };
        let session_id = SessionId::from(query.session_id);
        assert!(
            dispatch_recovery(
                &state,
                &ManagedCaller::Client(crate::ClientId::new()),
                query
            )
            .await
            .is_err()
        );
        assert!(state.sessions.session_summary(session_id).await.is_err());
        drop(state);
    }
}

async fn dispatch_registration_request(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    request: &ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    let ManagedCaller::Client(client_id) = caller else {
        return Err(failure(ManagedHarnessError::Unsupported));
    };
    match request.operation.as_str() {
        operation if operation == contract::OP_COMMIT_REGISTRATION.as_str() => {
            let query = decode::<client::CommitRegistrationEndpoint>(request)?.request;
            respond::<client::CommitRegistrationEndpoint>(
                &crate::harness::commit_registration(state, *client_id, query)
                    .await
                    .map_err(failure)?,
            )
        }
        operation if operation == contract::OP_REGISTRATION_SNAPSHOT.as_str() => {
            decode::<client::RegistrationSnapshotEndpoint>(request)?;
            let view =
                crate::harness::configuration_views::declarative_for_client(state, *client_id)
                    .await
                    .map_err(failure)?;
            respond::<client::RegistrationSnapshotEndpoint>(
                &crate::harness::registration_snapshot(&view)
                    .await
                    .map_err(failure)?,
            )
        }
        operation if operation == contract::OP_REGISTRATION_RESOLUTION.as_str() => {
            decode::<client::RegistrationResolutionEndpoint>(request)?;
            let view =
                crate::harness::configuration_views::declarative_for_client(state, *client_id)
                    .await
                    .map_err(failure)?;
            respond::<client::RegistrationResolutionEndpoint>(
                &crate::harness::registration_resolution(&view)
                    .await
                    .map_err(failure)?,
            )
        }
        _ => Err(failure(ManagedHarnessError::Invalid)),
    }
}

async fn dispatch_execution_catalog_request(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    request: &ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    let operation = request.operation.as_str();
    if operation == contract::OP_PREPARE_CANDIDATE.as_str() {
        let ManagedCaller::Client(client_id) = caller else {
            return Err(failure(ManagedHarnessError::Unsupported));
        };
        if state.client_runtime_context(*client_id).await.is_none() {
            return Err(failure(ManagedHarnessError::StaleOwner));
        }
        let query = decode::<client::PrepareCandidateEndpoint>(request)?.request;
        let response = HarnessPluginTransport::with_view(
            Arc::clone(state),
            crate::harness::configuration_views::for_client(state, *client_id)
                .await
                .map_err(failure)?,
        )
        .prepare_candidate(&query)
        .await
        .map_err(failure)?;
        return respond::<client::PrepareCandidateEndpoint>(&response);
    }
    if operation == contract::OP_DISCOVER_CANDIDATES.as_str() {
        let query = decode::<client::DiscoverCandidatesEndpoint>(request)?.request;
        let response = crate::harness::execution_catalog::discover_candidates(state, caller, query)
            .await
            .map_err(failure)?;
        return respond::<client::DiscoverCandidatesEndpoint>(&response);
    }
    if operation == contract::OP_EXECUTION_CATALOG.as_str() {
        let query = decode::<client::ExecutionCatalogEndpoint>(request)?.request;
        query
            .validate()
            .map_err(|_| failure(ManagedHarnessError::Invalid))?;
        let catalog = crate::harness::execution_catalog::discover(state, caller, query)
            .await
            .map_err(failure)?;
        return respond::<client::ExecutionCatalogEndpoint>(&catalog);
    }
    if operation == contract::OP_START_SELECTED.as_str() {
        let query = decode::<client::StartSelectedEndpoint>(request)?.request;
        query
            .validate()
            .map_err(|_| failure(ManagedHarnessError::Invalid))?;
        let _opening =
            (query.open.session_id.parse().ok()).map(|session| state.opening_agents.begin(session));
        let response = crate::harness::execution_catalog::start_selected(state, caller, query)
            .await
            .map_err(|error| {
                if error == ManagedHarnessError::Unsupported {
                    ErrorResponse::new(
                        "managed_selected_start_persistence_required",
                        "selected start requires canonical model/open correlation; no native mutation was attempted",
                    )
                } else {
                    failure(error)
                }
            })?;
        return respond::<client::StartSelectedEndpoint>(&response);
    }
    dispatch_registration_request(state, caller, request).await
}

pub(crate) async fn dispatch(
    state: &Arc<crate::ServerState>,
    caller: ManagedCaller,
    request: ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    let binding = request.operation == contract::OP_BINDING.as_str();
    let result = Box::pin(dispatch_request(state, caller, &request)).await;
    if let Err(error) = &result {
        let operation = request.operation.as_str();
        if binding {
            // A refused binding lookup makes a client open a managed session as an ordinary
            // one, so it is worth a trace in an ordinary log.
            tracing::info!(target: "bcode_server::harness", operation, code = %error.code, "managed session binding lookup refused");
        } else {
            tracing::debug!(target: "bcode_server::harness", operation, code = %error.code, "managed session request refused");
        }
    }
    result
}

/// The operations served by the execution catalog and registration routes.
fn execution_catalog_operation(operation: &str) -> bool {
    [
        contract::OP_COMMIT_REGISTRATION,
        contract::OP_REGISTRATION_SNAPSHOT,
        contract::OP_REGISTRATION_RESOLUTION,
        contract::OP_PREPARE_CANDIDATE,
        contract::OP_DISCOVER_CANDIDATES,
        contract::OP_EXECUTION_CATALOG,
        contract::OP_START_SELECTED,
    ]
    .iter()
    .any(|candidate| candidate.as_str() == operation)
}

async fn dispatch_request(
    state: &Arc<crate::ServerState>,
    caller: ManagedCaller,
    request: &ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    if request.frame.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(ErrorResponse::new(
            "managed_session_invalid",
            "managed session request exceeds bound",
        ));
    }
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(failure(ManagedHarnessError::Unavailable));
    }
    let operation = request.operation.as_str();
    if let Some(operation) = CallOperation::from_operation(operation) {
        return dispatch_call(state, &caller, operation, request).await;
    }
    if execution_catalog_operation(operation) {
        return dispatch_execution_catalog_request(state, &caller, request).await;
    }
    if managed::is_auth_operation(operation) {
        return Box::pin(dispatch_auth_operation(state, caller, request)).await;
    }
    match operation {
        operation if operation == contract::OP_RECOVER.as_str() => {
            let query = decode::<client::RecoverEndpoint>(request)?.request;
            let response = dispatch_recovery(state, &caller, query).await?;
            respond::<client::RecoverEndpoint>(&response)
        }
        operation if operation == contract::OP_POLL.as_str() => {
            let query = decode::<client::PollEndpoint>(request)?.request;
            dispatch_attachment_poll(state, &caller, &query).await?;
            respond::<client::PollEndpoint>(&())
        }
        operation if operation == contract::OP_WATCH.as_str() => {
            let query = decode::<client::WatchEndpoint>(request)?.request;
            dispatch_attachment_watch(state, &caller, &query).await?;
            respond::<client::WatchEndpoint>(&())
        }
        operation if operation == contract::OP_BINDING.as_str() => {
            let query = decode::<client::BindingEndpoint>(request)?.request;
            let snapshot = dispatch_binding(state, &caller, query.session_id.into()).await?;
            respond::<client::BindingEndpoint>(&snapshot)
        }
        operation if operation == contract::OP_QUEUED_INPUT.as_str() => {
            let query = decode::<client::QueuedInputEndpoint>(request)?.request;
            let queued =
                dispatch_queued_input(state, &caller, query.session_id.into(), None).await?;
            respond::<client::QueuedInputEndpoint>(&queued)
        }
        operation if operation == contract::OP_WITHDRAW_QUEUED_INPUT.as_str() => {
            let query = decode::<client::WithdrawQueuedInputEndpoint>(request)?.request;
            query
                .validate()
                .map_err(|_| failure(ManagedHarnessError::Invalid))?;
            let queued = dispatch_queued_input(
                state,
                &caller,
                query.session_id.into(),
                Some(&query.submission_id),
            )
            .await?;
            respond::<client::WithdrawQueuedInputEndpoint>(&queued)
        }
        operation if operation == contract::OP_LIMIT_WAITS.as_str() => {
            let query = decode::<client::LimitWaitsEndpoint>(request)?.request;
            respond::<client::LimitWaitsEndpoint>(&dispatch_limit_waits(state, &caller, &query)?)
        }
        operation if operation == contract::OP_END_LIMIT_WAIT.as_str() => {
            let query = decode::<client::EndLimitWaitEndpoint>(request)?.request;
            let session_id = SessionId::from(query.session_id);
            admit_client_session(state, &caller, session_id).await?;
            let ended = match query.action {
                managed::ManagedLimitAction::GoOn => {
                    let now = crate::current_unix_millis();
                    let start = state.usage_limits.next_start(session_id, now);
                    managed::ManagedEndLimitWait {
                        waited: start.is_some(),
                        starts_in_ms: start.map(|at| at - now),
                        cancelled: start.is_none() && state.usage_limits.was_cancelled(session_id),
                    }
                }
                managed::ManagedLimitAction::Cancel => managed::ManagedEndLimitWait {
                    waited: cancel_limit_wait(state, session_id).await?,
                    starts_in_ms: None,
                    cancelled: state.usage_limits.was_cancelled(session_id),
                },
            };
            respond::<client::EndLimitWaitEndpoint>(&ended)
        }
        operation if operation == contract::OP_HISTORY.as_str() => {
            let query = decode::<client::HistoryEndpoint>(request)?.request;
            let page = dispatch_history(state, &caller, query).await?;
            respond::<client::HistoryEndpoint>(&page)
        }
        _ => Err(failure(ManagedHarnessError::Invalid)),
    }
}

/// The answer to a `submission` that is delivered later.
fn queued_receipt(
    request_id: &str,
    submission: &bcode_harness_models::HarnessSubmission,
) -> HarnessServiceResponse {
    HarnessServiceResponse {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: request_id.to_owned(),
        operation: bcode_harness_models::HarnessOperation::Submit,
        kind: bcode_harness_models::HarnessServiceResponseKind::Receipt {
            response: bcode_harness_models::HarnessReceipt {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
                session_id: submission.session_id.clone(),
                generation: submission.generation,
                state: bcode_harness_models::HarnessDeliveryState::Accepted,
                native_request_id: None,
            },
        },
    }
}

/// The messages in the queue of `session_id` by which somebody let it go on after a limit.
async fn queued_go_ons(
    state: &crate::ServerState,
    session_id: SessionId,
) -> Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, ManagedHarnessError> {
    let queued = state
        .sessions
        .native_input_queue(session_id, bcode_session::NativeInputQueueChange::List)
        .await
        .map_err(|_| ManagedHarnessError::Storage)?;
    Ok((queued.into_iter())
        .filter(|input| {
            input
                .submission_id
                .starts_with(crate::usage_limits::ASKED_ID)
        })
        .collect())
}

/// Whether `text` tells the agent to go on in the words of Bcode, and nothing else.
fn says_only_go_on(text: &str) -> bool {
    let (_, words) = bcode_session_models::external_harness::split_agent_block(text);
    words.trim() == crate::usage_limits::GO_ON
}

/// Neither wait for a usage limit any longer nor go on, also when the message for that is queued
/// behind other work. Whether there was something to end. What the user queued stays.
///
/// # Errors
/// Fails when the queued input cannot be read or withdrawn. The wait itself has ended then.
pub async fn cancel_limit_wait(
    state: &Arc<crate::ServerState>,
    session_id: SessionId,
) -> Result<bool, ErrorResponse> {
    let mut ended = state.usage_limits.cancel(session_id);
    for input in queued_go_ons(state, session_id).await.map_err(failure)? {
        let backend = state
            .managed_sessions
            .get()
            .ok_or_else(|| failure(ManagedHarnessError::Unavailable))?;
        // One that is being sent now is past this, and its turn has to be stopped.
        if backend
            .withdraw_queued_input(session_id, &input.submission_id)
            .await
            .map_err(failure)?
        {
            state.usage_limits.go_on_withdrawn(session_id);
            ended = true;
        } else {
            // If the agent refuses it, it does not get it again.
            state.usage_limits.go_on_revoked(session_id);
        }
    }
    Ok(ended)
}

/// The waits for a usage limit that a client asks for. They name sessions and times only.
fn dispatch_limit_waits(
    state: &crate::ServerState,
    caller: &ManagedCaller,
    query: &managed::ManagedLimitWaitsRequest,
) -> Result<managed::ManagedLimitWaits, ErrorResponse> {
    if !matches!(caller, ManagedCaller::Client(_)) {
        return Err(failure(ManagedHarnessError::Unsupported));
    }
    let listed = |waits: Vec<crate::usage_limits::LimitWait>| {
        let wanted = query.session_id.map(SessionId::from);
        waits
            .into_iter()
            .filter(|wait| wanted.is_none_or(|session| session == wait.session_id))
            .map(|wait| managed::ManagedLimitWait {
                session_id: wait.session_id.into(),
                resets_at_ms: wait.resets_at_ms,
                continues_at_ms: wait.continues_at_ms,
                window: wait.window,
                gave_up: wait.gave_up,
            })
            .collect()
    };
    Ok(managed::ManagedLimitWaits {
        waits: listed(state.usage_limits.all_waiting()),
        stopped: listed(state.usage_limits.all_stopped()),
    })
}

async fn dispatch_history(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    query: managed::ManagedSessionHistoryRequest,
) -> Result<bcode_harness_models::HarnessObservationPage, ErrorResponse> {
    query
        .validate()
        .map_err(|message| ErrorResponse::new("managed_session_invalid", message))?;
    let session_id = SessionId::from(query.session_id);
    match caller {
        ManagedCaller::Client(client) => {
            crate::session_operations::require_selected_location(state, session_id)
                .await
                .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
            if state
                .active_session_namespace_mismatch(session_id, *client)
                .await
                .is_some()
            {
                return Err(failure(ManagedHarnessError::StaleOwner));
            }
        }
        ManagedCaller::Invocation {
            session_id: invocation,
            ..
        } if *invocation == session_id => {}
        ManagedCaller::Invocation { .. }
        | ManagedCaller::ParentDelegation { .. }
        | ManagedCaller::Decision { .. }
        | ManagedCaller::HostDecision { .. } => {
            return Err(failure(ManagedHarnessError::StaleOwner));
        }
    }
    crate::harness::canonical_history(state, session_id, query.after, query.limit)
        .await
        .map_err(failure)
}

/// The authority of a client that answers a native request itself, by the harness's own ids: the
/// same as for an answer by the listed id, so it does not depend on the client's directory.
fn decision_caller(caller: &ManagedCaller, call: &ManagedSessionCall) -> Option<ManagedCaller> {
    match (caller, &call.harness.kind) {
        (ManagedCaller::Client(client), HarnessRequestKind::Respond { response, .. }) => {
            Some(ManagedCaller::Decision {
                client: *client,
                session_id: response.session_id.parse().ok()?,
            })
        }
        _ => None,
    }
}

/// Remember to tell the parent whose tool call submits to its child how that ends.
async fn expect_outcome(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    owner: &HarnessOwner,
    call: &ManagedSessionCall,
) -> Option<crate::child_outcome_notifications::Expected> {
    let ManagedCaller::Invocation {
        session_id: parent,
        plugin_id,
        ..
    } = caller
    else {
        return None;
    };
    let HarnessRequestKind::Submit { submission, .. } = &call.harness.kind else {
        return None;
    };
    crate::child_outcome_notifications::submission_begins(
        state,
        *parent,
        plugin_id,
        owner.session_id,
        &submission.submission_id,
    )
    .await
}

/// What to watch when a parent's tool call submits to its child: the child runs in the background,
/// so the daemon observes it once the submission is accepted.
fn delegated_watch(
    caller: &ManagedCaller,
    owner: &HarnessOwner,
    call: &ManagedSessionCall,
) -> Option<bcode_plugin_sdk::managed_session::ManagedSessionPollRequest> {
    let ManagedCaller::Invocation {
        session_id: parent, ..
    } = caller
    else {
        return None;
    };
    (*parent != owner.session_id && matches!(call.harness.kind, HarnessRequestKind::Submit { .. }))
        .then(
            || bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
                session_id: owner.session_id.into(),
                instance_id: call.harness.instance.instance_id.clone(),
                generation: owner.generation,
                limit: DELEGATED_WATCH_PAGE_LIMIT,
            },
        )
}

/// Where the native agent of `child` is, or for Bcode's own agent the session.
///
/// It is gone only when the daemon that ran it has certainly ended: that one holds the child's lease
/// only while it works on the child, not between two looks at its agent. Nobody else may have taken
/// the child over either. Whatever cannot be told counts as another daemon that has it.
pub(crate) async fn agent_place(
    state: &crate::ServerState,
    child: SessionId,
) -> ManagedDelegationAgent {
    let own = &state.daemon_status.instance_id;
    let ran_by = match state.sessions.session_external_harness_state(child).await {
        Ok(Some(native)) if native.owner.daemon_id != *own => Some(native.owner.daemon_id),
        Ok(None) => None,
        _ => return ManagedDelegationAgent::Here,
    };
    let state_root = state.state_root.clone();
    let location = state.daemon_status.state_location_id.clone();
    let store = state.sessions.session_store_root();
    let own = own.clone();
    let place = tokio::task::spawn_blocking(move || {
        let ended = ran_by.as_ref().is_none_or(|ran_by| {
            location.is_some_and(|location| {
                bcode_daemon_lifecycle::released_execution_lifetime_artifact(
                    &state_root,
                    ran_by,
                    &location,
                )
                .is_some()
            })
        });
        let free = store.is_some_and(|store| {
            bcode_session::lease::certain_session_owner(&store, child).is_ok_and(|owner| {
                owner.is_none_or(|owner| owner.daemon_instance_id.as_ref() == Some(&own))
            })
        });
        match ran_by {
            _ if !(ended && free) => ManagedDelegationAgent::Elsewhere,
            Some(_) => ManagedDelegationAgent::Gone,
            None => ManagedDelegationAgent::Here,
        }
    });
    place.await.unwrap_or(ManagedDelegationAgent::Elsewhere)
}

/// The parent, its child and the request, when a parent's tool call approves what the child's
/// native agent asks for.
fn approval_by_parent<'a>(
    caller: &ManagedCaller,
    call: &'a ManagedSessionCall,
) -> Option<(SessionId, SessionId, &'a str)> {
    let (
        ManagedCaller::Invocation {
            session_id: parent, ..
        },
        HarnessRequestKind::Respond { response, .. },
    ) = (caller, &call.harness.kind)
    else {
        return None;
    };
    let bcode_harness_models::HarnessResponseValue::Approval { approved: true, .. } =
        response.value
    else {
        return None;
    };
    // An identity that cannot be read is refused by the call itself.
    let child = response.session_id.parse().ok()?;
    Some((*parent, child, &response.request_id))
}

/// Hold a decision to the one operation it authorizes.
const fn require_answer_of_decision(
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
) -> Result<(), ManagedHarnessError> {
    let admitted = match (caller, &call.harness.kind) {
        (ManagedCaller::Decision { .. }, kind) => {
            matches!(kind, HarnessRequestKind::Respond { .. })
        }
        (ManagedCaller::HostDecision { .. }, HarnessRequestKind::Respond { response, .. }) => {
            matches!(
                response.value,
                bcode_harness_models::HarnessResponseValue::Approval { .. }
            )
        }
        (ManagedCaller::HostDecision { .. }, _) => false,
        _ => true,
    };
    if admitted {
        Ok(())
    } else {
        Err(ManagedHarnessError::Unsupported)
    }
}

async fn dispatch_call(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    operation: CallOperation,
    request: &ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    let call = operation
        .decode_frame(&request.frame)
        .map_err(|message| ErrorResponse::new("managed_session_invalid", message))?;
    // Configuration is an interactive client control; others never reach a claim.
    if operation == CallOperation::Configure && !matches!(caller, ManagedCaller::Client(_)) {
        return Err(failure(ManagedHarnessError::Unsupported));
    }
    let backend = state.managed_sessions.get().ok_or_else(|| {
        ErrorResponse::new(
            "managed_session_storage_unavailable",
            "canonical managed-session admission/store bridge is not installed",
        )
    })?;
    let observed_session = observed_session(&call);
    let _opening = (operation == CallOperation::Start)
        .then_some(call.session_id)
        .flatten()
        .map(|session| state.opening_agents.begin(session.into()));
    let response = match decision_caller(caller, &call) {
        Some(decision) => backend.execute(&decision, call).await,
        None => backend.execute(caller, call).await,
    }
    .map_err(failure)?;
    after_observe(backend.as_ref(), caller, observed_session).await;
    respond::<client::StartEndpoint>(&response)
}

/// Public service clients reach the host-reserved managed-session interface with the same
/// checked frames; it never resolves a vendor plugin through service discovery. Authentication
/// requires the dedicated sensitive transport.
pub(crate) async fn service(
    state: &Arc<crate::ServerState>,
    client_id: ClientId,
    operation: String,
    payload: Vec<u8>,
) -> Result<bcode_ipc::PluginServiceResponse, ErrorResponse> {
    if payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(failure(ManagedHarnessError::Invalid));
    }
    if managed::is_auth_operation(&operation) {
        return Err(ErrorResponse::new(
            "managed_session_sensitive_transport_required",
            "managed authentication requires typed managed-session IPC",
        ));
    }
    let request = ManagedSessionRequest {
        operation,
        frame: payload,
    };
    let mut response = dispatch(state, ManagedCaller::Client(client_id), request).await?;
    Ok(bcode_ipc::PluginServiceResponse {
        payload: std::mem::take(&mut response.frame),
        error: None,
    })
}

/// The call operations a plugin's invocation may perform.
const INVOCATION_OPERATIONS: [CallOperation; 5] = [
    CallOperation::Start,
    CallOperation::Inspect,
    CallOperation::Followup,
    CallOperation::Respond,
    CallOperation::Interrupt,
];

const NO_BACKEND: (&str, &str) = (
    "managed_session_storage_unavailable",
    "canonical managed-session admission/store bridge is not installed",
);

fn refused(error: ManagedHarnessError) -> ServiceOutcome {
    let error = failure(error);
    ServiceOutcome::failed(error.code, error.message)
}

/// Answer a `managed-session/v1` call of `caller`, an invocation the host is serving.
pub(crate) async fn invocation(
    state: &crate::ServerState,
    caller: ManagedCaller,
    call: &NestedCall,
) -> ServiceOutcome {
    let ManagedCaller::Invocation {
        session_id,
        plugin_id,
        ..
    } = &caller
    else {
        return ServiceOutcome::Unsupported;
    };
    if plugin_id.is_empty()
        || !state.plugins.registry().manifests().contains_key(plugin_id)
        || crate::session_operations::require_selected_location(state, *session_id)
            .await
            .is_err()
    {
        return ServiceOutcome::failed(
            "managed_session_scope_mismatch",
            "managed session requires the current authenticated plugin/session scope",
        );
    }
    if call.names::<client::DelegatedBindingEndpoint>()
        || call.names::<client::DelegatedHistoryEndpoint>()
    {
        return delegated_read_invocation(state, &caller, call).await;
    }
    let Some(operation) = CallOperation::from_operation(&call.operation)
        .filter(|operation| INVOCATION_OPERATIONS.contains(operation))
    else {
        return ServiceOutcome::Unsupported;
    };
    let Ok(request) = operation.decode_frame(&call.request) else {
        return ServiceOutcome::failed(
            "managed_session_invalid",
            "invalid managed session contract",
        );
    };
    let Some(backend) = state.managed_sessions.get() else {
        return ServiceOutcome::failed(NO_BACKEND.0, NO_BACKEND.1);
    };
    // Every call operation answers the same response record.
    backend
        .execute(&caller, request)
        .await
        .map_or_else(refused, |response| {
            bounded_answer::<client::StartEndpoint>(&response)
        })
}

/// The answer `response`, within the wire bound.
fn bounded_answer<E>(response: &E::Response) -> ServiceOutcome
where
    E: bcode_plugin_sdk::TypedServiceEndpoint<Response: serde::Serialize>,
{
    let bounded = serde_json::to_vec(response)
        .is_ok_and(|bytes| bytes.len() <= bcode_harness_models::MAX_HARNESS_WIRE_BYTES);
    if bounded {
        ServiceOutcome::answer::<E>(response)
    } else {
        ServiceOutcome::failed(
            "managed_session_invalid",
            "invalid managed session response",
        )
    }
}

/// Invocation-scoped delegated reads. Responses are typed, bounded and carry no authority.
async fn delegated_read_invocation(
    state: &crate::ServerState,
    caller: &ManagedCaller,
    call: &NestedCall,
) -> ServiceOutcome {
    let Some(backend) = state.managed_sessions.get() else {
        return ServiceOutcome::failed(NO_BACKEND.0, NO_BACKEND.1);
    };
    if let Some(client::DelegatedBindingRequest { request }) =
        call.read::<client::DelegatedBindingEndpoint>()
    {
        backend
            .delegated_binding(caller, &request)
            .await
            .map_or_else(refused, |binding| {
                bounded_answer::<client::DelegatedBindingEndpoint>(&binding)
            })
    } else if let Some(client::DelegatedHistoryRequest { request }) =
        call.read::<client::DelegatedHistoryEndpoint>()
    {
        backend
            .delegated_history(caller, &request)
            .await
            .map_or_else(refused, |history| {
                bounded_answer::<client::DelegatedHistoryEndpoint>(&history)
            })
    } else {
        refused(ManagedHarnessError::Invalid)
    }
}

async fn selected_handoff_plan(
    state: &Arc<crate::ServerState>,
    session_id: SessionId,
    instance: &bcode_harness_models::HarnessInstance,
    interface_id: &str,
    namespace: &bcode_provider_auth_models::managed::AuthNamespace,
) -> Result<bcode_harness_models::HarnessLoginPlan, ErrorResponse> {
    type Endpoint = bcode_harness_models::terminal_auth_contract::client::PrepareLoginEndpoint;
    let interface = bcode_harness_models::terminal_auth_contract::INTERFACE_ID_STR;
    let declared = interface_id == interface
        && state
            .plugins
            .registry()
            .manifests()
            .get(&instance.plugin_id)
            .is_some_and(|manifest| {
                manifest
                    .services
                    .iter()
                    .any(|service| service.interface_id == interface)
            });
    if !declared {
        return Err(failure(ManagedHarnessError::Unsupported));
    }
    // Only the selected enabled plugin can prepare this read-only extension. There is no
    // daemon subprocess launch, arbitrary method forwarding, or inferred vendor argument list.
    let request = bcode_harness_models::HarnessLoginRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: format!("handoff:{}", uuid::Uuid::new_v4()),
        instance: instance.clone(),
    };
    let service_request = bcode_plugin_sdk::endpoint_request::<Endpoint>(
        &bcode_harness_models::terminal_auth_contract::client::PrepareLoginRequest {
            request: request.clone(),
        },
    )
    .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let view = crate::harness::configuration_views::for_session(state, session_id)
        .await
        .map_err(failure)?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        view.invoke_service_with_authority_scoped(
            &instance.plugin_id,
            &service_request.interface_id,
            &service_request.operation,
            service_request.payload,
            bcode_plugin::PluginInvocationScope::Global,
            None,
        ),
    )
    .await
    .map_err(|_| failure(ManagedHarnessError::Deadline))?
    .map_err(|_| failure(ManagedHarnessError::Unavailable))?;
    drop(view);
    if response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(failure(ManagedHarnessError::Invalid));
    }
    let reply = bcode_plugin_sdk::decode_endpoint_response::<Endpoint>(&response)
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    reply
        .validate_for(&request)
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    if reply.plan.namespace != *namespace || reply.plan.executable != instance.executable {
        return Err(failure(ManagedHarnessError::Conflict));
    }
    Ok(reply.plan)
}

fn terminal_fence_path(
    state: &crate::ServerState,
    namespace: &bcode_provider_auth_models::managed::AuthNamespace,
) -> Result<std::path::PathBuf, ErrorResponse> {
    use sha2::{Digest as _, Sha256};
    let bytes = serde_json::to_vec(namespace).map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let key = hex::encode(Sha256::digest(bytes));
    Ok(state
        .state_root
        .join("managed-auth-terminal-claims")
        .join(key))
}

fn require_unissued_terminal(
    state: &crate::ServerState,
    namespace: &bcode_provider_auth_models::managed::AuthNamespace,
) -> Result<(), ErrorResponse> {
    match std::fs::symlink_metadata(terminal_fence_path(state, namespace)?) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(failure(ManagedHarnessError::Uncertain)),
        Err(_) => Err(failure(ManagedHarnessError::Storage)),
    }
}

fn issue_terminal_fence(
    state: &crate::ServerState,
    namespace: &bcode_provider_auth_models::managed::AuthNamespace,
    claim: &bcode_provider_auth::managed::ClientTerminalClaim,
) -> Result<(), ErrorResponse> {
    use std::io::Write as _;
    let path = terminal_fence_path(state, namespace)?;
    let directory = path
        .parent()
        .ok_or_else(|| failure(ManagedHarnessError::Storage))?;
    std::fs::create_dir_all(directory).map_err(|_| failure(ManagedHarnessError::Storage))?;
    std::fs::File::open(&state.state_root)
        .and_then(|file| file.sync_all())
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
    file.write_all(claim.claim_id.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    std::fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|_| failure(ManagedHarnessError::Storage))?;
    Ok(())
}

fn retire_terminal_fence(
    state: &crate::ServerState,
    namespace: &bcode_provider_auth_models::managed::AuthNamespace,
    claim: &bcode_provider_auth::managed::ClientTerminalClaim,
) -> Result<(), ErrorResponse> {
    let path = terminal_fence_path(state, namespace)?;
    let retained =
        std::fs::read_to_string(&path).map_err(|_| failure(ManagedHarnessError::Storage))?;
    if retained != claim.claim_id {
        return Err(failure(ManagedHarnessError::Conflict));
    }
    std::fs::remove_file(&path).map_err(|_| failure(ManagedHarnessError::Storage))?;
    std::fs::File::open(
        path.parent()
            .ok_or_else(|| failure(ManagedHarnessError::Storage))?,
    )
    .and_then(|file| file.sync_all())
    .map_err(|_| failure(ManagedHarnessError::Storage))?;
    Ok(())
}

async fn terminal_admission(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    session_id: SessionId,
    instance_id: &str,
    interface_id: &str,
) -> Result<
    (
        ManagedAuthAdmission,
        bcode_harness_models::HarnessLoginMethod,
        bcode_harness_models::HarnessLoginPlan,
    ),
    ErrorResponse,
> {
    if interface_id.is_empty() || interface_id.len() > 256 {
        return Err(failure(ManagedHarnessError::Invalid));
    }
    let backend = state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Storage))?;
    let initial = backend
        .auth_scope(caller, session_id, instance_id)
        .await
        .map_err(failure)?;
    let plan = selected_handoff_plan(
        state,
        session_id,
        &initial.instance,
        interface_id,
        &initial.scope.namespace,
    )
    .await?;
    // Plugin preparation awaits external I/O; reauthorize without recursively holding a lease.
    let previous_instance = initial.instance.clone();
    let previous_namespace = initial.scope.namespace.clone();
    let previous_waiter = initial.scope.waiter.clone();
    let previous_custody = initial.scope.custody;
    drop(initial);
    let mut current = backend
        .auth_scope(caller, session_id, instance_id)
        .await
        .map_err(failure)?;
    if previous_instance != current.instance
        || previous_namespace != current.scope.namespace
        || previous_waiter != current.scope.waiter
        || previous_custody != current.scope.custody
    {
        return Err(failure(ManagedHarnessError::StaleOwner));
    }
    let method = plan.method.clone();
    crate::harness::CanonicalManagedAdmission::bind_client_terminal_preparation(
        &mut current,
        &method,
    )
    .map_err(failure)?;
    Ok((current, method, plan))
}

async fn prepare_client_terminal(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    input: &managed::ManagedTerminalPrepareRequest,
) -> Result<bcode_provider_auth::managed::ManagedFlowSnapshot, ErrorResponse> {
    let ManagedCaller::Client(client) = caller else {
        return Err(failure(ManagedHarnessError::Unsupported));
    };
    input
        .validate()
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let session_id = SessionId::from(input.session_id);
    let (admission, method, _plan) = terminal_admission(
        state,
        caller,
        session_id,
        &input.instance_id,
        &input.interface_id,
    )
    .await?;
    require_unissued_terminal(state, &admission.scope.namespace)?;
    let authority = AuthAuthority {
        scope: crate::harness_auth::VerifiedHarnessAuthScope {
            waiter: admission.scope.waiter.clone(),
            namespace: admission.scope.namespace.clone(),
            custody: admission.scope.custody,
            method: admission.scope.method.clone(),
        },
        caller_id: client.to_string(),
        instance_id: input.instance_id.clone(),
    };
    let auth = auth_coordinator(state).await?;
    let joined = auth
        .begin_client_terminal(
            &authority,
            &authority.caller_id,
            &session_id.to_string(),
            &input.instance_id,
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
    let Some(command) = joined.command else {
        return Ok(joined.snapshot);
    };
    let ticket = command.ticket.clone();
    let (outgoing, invocation) =
        crate::harness::SensitiveHarnessAuthRequest::from_client_terminal_invocation(
            command,
            admission.instance.clone(),
            &method,
        )
        .map_err(failure)?;
    let response = crate::harness::HarnessPluginTransport::new(state.clone())
        .invoke_sensitive_auth(&admission, outgoing)
        .await;
    let Ok(response) = response else {
        let _ = auth.delivery_uncertain(&ticket).await;
        return Err(failure(ManagedHarnessError::Uncertain));
    };
    let (snapshot, pending) = auth
        .accept_harness_response(&admission.instance.plugin_id, &invocation, response)
        .await
        .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
    if let Some(command) = pending {
        let _ = auth.delivery_uncertain(&command.ticket).await;
        return Err(failure(ManagedHarnessError::Uncertain));
    }
    Ok(snapshot)
}

async fn acknowledge_terminal_reap(
    state: &crate::ServerState,
    auth: &crate::harness_auth::HarnessAuthService,
    authority: &AuthAuthority,
    input: &managed::ManagedTerminalRequest,
) -> Result<(), ErrorResponse> {
    auth.status(
        authority,
        &authority.caller_id,
        &input.session_id.to_string(),
        &input.instance_id,
        &input.handle,
    )
    .await
    .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
    let claim = auth
        .client_terminal_claim(&input.handle)
        .await
        .map_err(|_| failure(ManagedHarnessError::StaleOwner))?
        .ok_or_else(|| failure(ManagedHarnessError::Conflict))?;
    auth.client_terminal_reaped(&authority.caller_id, &claim)
        .await
        .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
    retire_terminal_fence(state, &authority.scope.namespace, &claim)
}

async fn issue_terminal_plan(
    state: &crate::ServerState,
    auth: &crate::harness_auth::HarnessAuthService,
    authority: &AuthAuthority,
    input: &managed::ManagedTerminalRequest,
    handoff: bcode_harness_models::HarnessLoginPlan,
) -> Result<bcode_harness_models::HarnessLoginPlan, ErrorResponse> {
    let interaction = auth
        .sensitive_interaction(
            authority,
            &authority.caller_id,
            &input.session_id.to_string(),
            &input.instance_id,
            &input.handle,
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
    if !matches!(interaction, Some((_, bcode_provider_auth_models::managed::SensitiveAuthInteraction::NativeHandoff { ref request_id })) if request_id == &input.interaction_id)
    {
        return Err(failure(ManagedHarnessError::Conflict));
    }
    let claim = auth
        .claim_client_terminal(
            authority,
            &authority.caller_id,
            &input.session_id.to_string(),
            &input.instance_id,
            crate::harness_auth::ClientTerminalClaimRequest {
                handle: &input.handle,
                interaction_id: &input.interaction_id,
                claim_id: uuid::Uuid::new_v4().to_string(),
            },
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
    issue_terminal_fence(state, &authority.scope.namespace, &claim)?;
    // The client's explicit action launches this exact plan. Result is not credential readiness;
    // client must continue the same live auth flow after native exit and let the plugin inspect.
    Ok(handoff)
}

async fn continue_terminal_auth(
    state: &Arc<crate::ServerState>,
    auth: &crate::harness_auth::HarnessAuthService,
    authority: &AuthAuthority,
    input: &managed::ManagedTerminalRequest,
    instance: bcode_harness_models::HarnessInstance,
) -> Result<bcode_provider_auth::managed::ManagedFlowSnapshot, ErrorResponse> {
    let command = auth
        .continue_flow(
            authority,
            &authority.caller_id,
            &input.session_id.to_string(),
            &input.instance_id,
            &input.handle,
            None,
        )
        .await
        .map_err(|_| {
            ErrorResponse::new(
                "managed_session_continue_issue_uncertain",
                "The retained auth flow cannot issue this continuation; reconcile without replay.",
            )
        })?;
    deliver_auth(state, input.session_id.into(), auth, instance, command).await.map_err(|error| {
        if error.code == "managed_session_uncertain" {
            ErrorResponse::new("managed_session_continue_delivery_uncertain",
                "Auth continuation delivery or response acceptance is uncertain; do not replay.")
        } else { error }
    })
}

fn terminal_ack_failure(cause: bcode_provider_auth::managed::CoordinationError) -> ErrorResponse {
    use bcode_provider_auth::managed::CoordinationError as E;
    let code = match cause {
        E::Invalid => "managed_session_ack_invalid",
        E::NotFound => "managed_session_ack_not_found",
        E::Stale => "managed_session_ack_stale",
        E::Conflict => "managed_session_ack_conflict",
        E::Capacity => "managed_session_ack_capacity",
        E::Busy => "managed_session_ack_not_settled",
        E::Terminal => "managed_session_ack_terminal",
    };
    ErrorResponse::new(
        code,
        "Terminal authentication acknowledgment was rejected; readiness and replay authority are unchanged.",
    )
}

/// One step of a client-terminal login flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalStep {
    Handoff,
    Interaction,
    Continue,
    Reaped,
    Acknowledge,
}

/// A terminal step's admitted authority, retaining the canonical ownership guard.
struct TerminalAdmission {
    authority: AuthAuthority,
    instance: bcode_harness_models::HarnessInstance,
    plan: bcode_harness_models::HarnessLoginPlan,
    _ownership_hold: Box<dyn Send + Sync>,
}

async fn admit_terminal_step(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    input: &managed::ManagedTerminalRequest,
    step: TerminalStep,
) -> Result<TerminalAdmission, ErrorResponse> {
    let ManagedCaller::Client(client) = caller else {
        return Err(failure(ManagedHarnessError::Unsupported));
    };
    input
        .validate(step == TerminalStep::Interaction)
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    let session_id = SessionId::from(input.session_id);
    let (admission, _method, plan) = terminal_admission(
        state,
        caller,
        session_id,
        &input.instance_id,
        &input.interface_id,
    )
    .await?;
    let ManagedAuthAdmission {
        scope,
        instance,
        ownership_hold,
        ..
    } = admission;
    if instance.instance_id != input.instance_id
        || scope.waiter.session_id != session_id.to_string()
        || scope.namespace.plugin_id != instance.plugin_id
        || scope.namespace.credential_namespace != instance.auth.credential_namespace
        || scope.custody != instance.auth.custody
    {
        return Err(failure(ManagedHarnessError::StaleOwner));
    }
    Ok(TerminalAdmission {
        authority: AuthAuthority {
            scope,
            caller_id: client.to_string(),
            instance_id: input.instance_id.clone(),
        },
        instance,
        plan,
        _ownership_hold: ownership_hold,
    })
}

fn live_auth(
    state: &crate::ServerState,
) -> Result<&crate::harness_auth::HarnessAuthService, ErrorResponse> {
    state
        .managed_auth
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::StaleOwner))
}

struct AuthAuthority {
    scope: crate::harness_auth::VerifiedHarnessAuthScope,
    caller_id: String,
    instance_id: String,
}
impl crate::harness_auth::HarnessAuthAuthority for AuthAuthority {
    fn resolve(
        &self,
        caller: &str,
        session_id: &str,
        instance_id: &str,
    ) -> Result<
        crate::harness_auth::VerifiedHarnessAuthScope,
        bcode_provider_auth::managed::CoordinationError,
    > {
        // The enclosing route has just resolved this scope for one authenticated connection;
        // none of these caller/lease facts came from the portable auth payload.
        if caller != self.caller_id
            || session_id != self.scope.waiter.session_id
            || instance_id != self.instance_id
        {
            return Err(bcode_provider_auth::managed::CoordinationError::Stale);
        }
        Ok(crate::harness_auth::VerifiedHarnessAuthScope {
            waiter: self.scope.waiter.clone(),
            namespace: self.scope.namespace.clone(),
            custody: self.scope.custody,
            method: self.scope.method.clone(),
        })
    }
}

/// The pending sensitive interaction of a live flow, at the flow's revision.
fn interaction_response(
    (revision, interaction): (
        u64,
        bcode_provider_auth_models::managed::SensitiveAuthInteraction,
    ),
) -> managed::ManagedAuthInteraction {
    managed::ManagedAuthInteraction {
        revision,
        interaction,
    }
}

async fn dispatch_readonly_auth_status(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    input: &managed::ManagedAuthRequest,
) -> Result<bcode_provider_auth_models::managed::ManagedAuthStatus, ErrorResponse> {
    state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Storage))?;
    let admission = crate::harness::CanonicalManagedAdmission::new(
        crate::harness::CanonicalHarnessStore::new(state),
    );
    let inspected = Box::pin(admission.authorize_auth_status(
        caller,
        input.session_id.into(),
        &input.instance_id,
    ))
    .await
    .inspect_err(|error| reject_stage("readonly_auth_status", *error))
    .map_err(failure)?;
    drop(admission);
    Ok(inspected.status)
}

async fn auth_coordinator(
    state: &crate::ServerState,
) -> Result<&crate::harness_auth::HarnessAuthService, ErrorResponse> {
    use bcode_provider_auth::managed::ManagedAuthCoordinator;
    if state.execution_lifetime.get().is_none() {
        return Err(failure(ManagedHarnessError::Unavailable));
    }
    state
        .managed_auth
        .get_or_try_init(|| async {
            ManagedAuthCoordinator::new(
                state.daemon_status.instance_id.clone(),
                64,
                128,
                std::time::Duration::from_secs(600),
            )
            .map(crate::harness_auth::HarnessAuthService::new)
        })
        .await
        .map_err(|_| failure(ManagedHarnessError::Unavailable))
}

/// An auth operation's admitted authority, retaining the canonical ownership guard.
struct AuthFlowAdmission<'a> {
    auth: &'a crate::harness_auth::HarnessAuthService,
    authority: AuthAuthority,
    instance: bcode_harness_models::HarnessInstance,
    session: String,
    fresh_begin_authorized: bool,
    _ownership_hold: Box<dyn Send + Sync>,
}

async fn admit_auth_flow<'a>(
    state: &'a Arc<crate::ServerState>,
    caller: &ManagedCaller,
    session_id: SessionId,
    instance_id: &str,
) -> Result<AuthFlowAdmission<'a>, ErrorResponse> {
    let ManagedCaller::Client(client_id) = caller else {
        return Err(failure(ManagedHarnessError::Unsupported));
    };
    let backend = state
        .managed_sessions
        .get()
        .ok_or_else(|| failure(ManagedHarnessError::Storage))?;
    let ManagedAuthAdmission {
        scope,
        instance,
        ownership_hold,
        fresh_begin_authorized,
    } = backend
        .auth_scope(caller, session_id, instance_id)
        .await
        .inspect_err(|error| reject_stage("auth_scope", *error))
        .map_err(failure)?;
    if instance.instance_id != instance_id
        || scope.waiter.session_id != session_id.to_string()
        || instance.plugin_id != scope.namespace.plugin_id
        || instance.auth.credential_namespace != scope.namespace.credential_namespace
        || instance.auth.custody != scope.custody
        || instance.validate().is_err()
        || !scope.namespace.is_valid()
    {
        return Err(failure(ManagedHarnessError::StaleOwner));
    }
    let auth = auth_coordinator(state).await?;
    Ok(AuthFlowAdmission {
        auth,
        authority: AuthAuthority {
            scope,
            caller_id: client_id.to_string(),
            instance_id: instance_id.to_owned(),
        },
        instance,
        session: session_id.to_string(),
        fresh_begin_authorized,
        _ownership_hold: ownership_hold,
    })
}

async fn begin_auth(
    state: &Arc<crate::ServerState>,
    flow: AuthFlowAdmission<'_>,
    session_id: SessionId,
) -> Result<bcode_provider_auth::managed::ManagedFlowSnapshot, ErrorResponse> {
    require_unissued_terminal(state, &flow.authority.scope.namespace)?;
    if !flow.fresh_begin_authorized {
        return Err(failure(ManagedHarnessError::Uncertain));
    }
    let joined = flow
        .auth
        .begin(
            &flow.authority,
            &flow.authority.caller_id,
            &flow.authority.scope.waiter.session_id,
            &flow.authority.instance_id,
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    if let Some(command) = joined.command {
        deliver_auth(state, session_id, flow.auth, flow.instance, command).await
    } else {
        Ok(joined.snapshot)
    }
}

async fn acknowledge_auth(
    state: &Arc<crate::ServerState>,
    flow: &AuthFlowAdmission<'_>,
    handle: &bcode_provider_auth_models::managed::ManagedAuthHandle,
) -> Result<(), ErrorResponse> {
    flow.auth
        .acknowledge_terminal(
            &flow.authority,
            &flow.authority.caller_id,
            &flow.session,
            &flow.authority.instance_id,
            handle,
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::Invalid))?;
    // Other waiters retain their terminal state. Retirement succeeds only when the
    // domain confirms all terminal waiters acknowledged or expired.
    let _ = flow.auth.retire(handle).await;
    state
        .managed_auth_handoffs
        .lock()
        .await
        .remove(&handle.flow_id);
    Ok(())
}

async fn cancel_auth(
    state: &Arc<crate::ServerState>,
    flow: AuthFlowAdmission<'_>,
    session_id: SessionId,
    handle: &bcode_provider_auth_models::managed::ManagedAuthHandle,
) -> Result<managed::ManagedAuthCancellation, ErrorResponse> {
    let command = flow
        .auth
        .cancel(
            &flow.authority,
            &flow.authority.caller_id,
            &flow.session,
            &flow.authority.instance_id,
            handle,
        )
        .await
        .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
    let Some(command) = command else {
        return Ok(managed::ManagedAuthCancellation::Detached);
    };
    let snapshot = deliver_auth(state, session_id, flow.auth, flow.instance, command).await?;
    Ok(managed::ManagedAuthCancellation::Cancelled { snapshot })
}

/// Serve one authentication operation for an interactive client on the dedicated sensitive
/// transport. Every request is admitted against the caller's current canonical lease.
#[allow(clippy::too_many_lines)] // One arm per authentication operation of the contract.
async fn dispatch_auth_operation(
    state: &Arc<crate::ServerState>,
    caller: ManagedCaller,
    request: &ManagedSessionRequest,
) -> Result<ManagedSessionResponse, ErrorResponse> {
    if !matches!(caller, ManagedCaller::Client(_)) {
        return Err(failure(ManagedHarnessError::Unsupported));
    }
    let invalid = |_: &str| failure(ManagedHarnessError::Invalid);
    let rejected = |_| failure(ManagedHarnessError::Invalid);
    let operation = request.operation.as_str();
    if operation == contract::OP_TERMINAL_PREPARE.as_str() {
        let input = decode::<client::TerminalPrepareEndpoint>(request)?.request;
        let snapshot = prepare_client_terminal(state, &caller, &input).await?;
        return respond::<client::TerminalPrepareEndpoint>(&snapshot);
    }
    if operation == contract::OP_TERMINAL_HANDOFF.as_str() {
        let input = decode::<client::TerminalHandoffEndpoint>(request)?.request;
        let admitted = admit_terminal_step(state, &caller, &input, TerminalStep::Handoff).await?;
        let plan = issue_terminal_plan(
            state,
            live_auth(state)?,
            &admitted.authority,
            &input,
            admitted.plan.clone(),
        )
        .await?;
        return respond::<client::TerminalHandoffEndpoint>(&plan);
    }
    if operation == contract::OP_TERMINAL_INTERACTION.as_str() {
        let input = decode::<client::TerminalInteractionEndpoint>(request)?.request;
        let admitted =
            admit_terminal_step(state, &caller, &input, TerminalStep::Interaction).await?;
        let interaction = live_auth(state)?
            .sensitive_interaction(
                &admitted.authority,
                &admitted.authority.caller_id,
                &input.session_id.to_string(),
                &input.instance_id,
                &input.handle,
            )
            .await
            .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
        return respond::<client::TerminalInteractionEndpoint>(
            &interaction.map(interaction_response),
        );
    }
    if operation == contract::OP_TERMINAL_CONTINUE.as_str() {
        let input = decode::<client::TerminalContinueEndpoint>(request)?.request;
        let admitted = admit_terminal_step(state, &caller, &input, TerminalStep::Continue).await?;
        let snapshot = continue_terminal_auth(
            state,
            live_auth(state)?,
            &admitted.authority,
            &input,
            admitted.instance.clone(),
        )
        .await?;
        return respond::<client::TerminalContinueEndpoint>(&snapshot);
    }
    if operation == contract::OP_TERMINAL_REAPED.as_str() {
        let input = decode::<client::TerminalReapedEndpoint>(request)?.request;
        let admitted = admit_terminal_step(state, &caller, &input, TerminalStep::Reaped).await?;
        acknowledge_terminal_reap(state, live_auth(state)?, &admitted.authority, &input).await?;
        return respond::<client::TerminalReapedEndpoint>(&());
    }
    if operation == contract::OP_TERMINAL_ACKNOWLEDGE.as_str() {
        let input = decode::<client::TerminalAcknowledgeEndpoint>(request)?.request;
        let admitted =
            admit_terminal_step(state, &caller, &input, TerminalStep::Acknowledge).await?;
        live_auth(state)?
            .acknowledge_terminal(
                &admitted.authority,
                &admitted.authority.caller_id,
                &input.session_id.to_string(),
                &input.instance_id,
                &input.handle,
            )
            .await
            .map_err(terminal_ack_failure)?;
        return respond::<client::TerminalAcknowledgeEndpoint>(&());
    }
    if operation == contract::OP_AUTH_STATUS.as_str() {
        let input = decode::<client::AuthStatusEndpoint>(request)?.request;
        input.validate().map_err(invalid)?;
        let status = Box::pin(dispatch_readonly_auth_status(state, &caller, &input)).await?;
        return respond::<client::AuthStatusEndpoint>(&status);
    }
    if operation == contract::OP_AUTH_BEGIN.as_str() {
        let input = decode::<client::AuthBeginEndpoint>(request)?.request;
        input.validate().map_err(invalid)?;
        let session_id = SessionId::from(input.session_id);
        let flow = admit_auth_flow(state, &caller, session_id, &input.instance_id).await?;
        let snapshot = begin_auth(state, flow, session_id).await?;
        return respond::<client::AuthBeginEndpoint>(&snapshot);
    }
    if operation == contract::OP_AUTH_CONTINUE.as_str() {
        let input = decode::<client::AuthContinueEndpoint>(request)?.request;
        input.validate().map_err(invalid)?;
        let session_id = SessionId::from(input.session_id);
        let flow = admit_auth_flow(state, &caller, session_id, &input.instance_id).await?;
        let command = flow
            .auth
            .continue_flow(
                &flow.authority,
                &flow.authority.caller_id,
                &flow.session,
                &input.instance_id,
                &input.handle,
                input.input,
            )
            .await
            .map_err(|_| failure(ManagedHarnessError::StaleOwner))?;
        let snapshot = deliver_auth(state, session_id, flow.auth, flow.instance, command).await?;
        return respond::<client::AuthContinueEndpoint>(&snapshot);
    }
    let endpoint_input = if operation == contract::OP_AUTH_FLOW_STATUS.as_str() {
        decode::<client::AuthFlowStatusEndpoint>(request)?.request
    } else if operation == contract::OP_AUTH_INTERACTION.as_str() {
        decode::<client::AuthInteractionEndpoint>(request)?.request
    } else if operation == contract::OP_AUTH_CANCEL.as_str() {
        decode::<client::AuthCancelEndpoint>(request)?.request
    } else if operation == contract::OP_AUTH_ACKNOWLEDGE.as_str() {
        decode::<client::AuthAcknowledgeEndpoint>(request)?.request
    } else {
        return Err(failure(ManagedHarnessError::Invalid));
    };
    endpoint_input.validate().map_err(invalid)?;
    let session_id = SessionId::from(endpoint_input.session_id);
    let flow = admit_auth_flow(state, &caller, session_id, &endpoint_input.instance_id).await?;
    let handle = &endpoint_input.handle;
    if operation == contract::OP_AUTH_FLOW_STATUS.as_str() {
        let snapshot = flow
            .auth
            .status(
                &flow.authority,
                &flow.authority.caller_id,
                &flow.session,
                &endpoint_input.instance_id,
                handle,
            )
            .await
            .map_err(rejected)?;
        respond::<client::AuthFlowStatusEndpoint>(&snapshot)
    } else if operation == contract::OP_AUTH_INTERACTION.as_str() {
        let interaction = flow
            .auth
            .sensitive_interaction(
                &flow.authority,
                &flow.authority.caller_id,
                &flow.session,
                &endpoint_input.instance_id,
                handle,
            )
            .await
            .map_err(rejected)?;
        respond::<client::AuthInteractionEndpoint>(&interaction.map(interaction_response))
    } else if operation == contract::OP_AUTH_CANCEL.as_str() {
        let cancellation = cancel_auth(state, flow, session_id, handle).await?;
        respond::<client::AuthCancelEndpoint>(&cancellation)
    } else {
        acknowledge_auth(state, &flow, handle).await?;
        respond::<client::AuthAcknowledgeEndpoint>(&())
    }
}

/// Auth-only selected-plugin channel. Inputs are daemon-issued and ephemeral; no ordinary
/// runtime store, observation broadcast, raw plugin errors, or model callback sees them.
async fn invoke_sensitive_auth(
    state: &Arc<crate::ServerState>,
    session_id: SessionId,
    request: &bcode_harness_models::HarnessRequest,
) -> Result<HarnessServiceResponse, ManagedHarnessError> {
    if !matches!(
        request.kind,
        HarnessRequestKind::AuthStatus { .. }
            | HarnessRequestKind::AuthBegin { .. }
            | HarnessRequestKind::AuthContinue { .. }
            | HarnessRequestKind::AuthCancel { .. }
    ) {
        return Err(ManagedHarnessError::Invalid);
    }
    request
        .validate()
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let manifest = state
        .plugins
        .registry()
        .manifests()
        .get(&request.instance.plugin_id)
        .ok_or(ManagedHarnessError::Unavailable)?;
    bcode_plugin::harness::harness_contribution(manifest)
        .map_err(|_| ManagedHarnessError::Unavailable)?;
    let bytes = bcode_harness_models::encode_harness_request(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    if bytes.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(ManagedHarnessError::Invalid);
    }
    let view = crate::harness::configuration_views::for_session(state, session_id).await?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        view.invoke_service_with_authority_scoped(
            &request.instance.plugin_id,
            bcode_harness_models::contract::INTERFACE_ID_STR,
            request.kind.operation().as_str(),
            bytes,
            bcode_plugin::PluginInvocationScope::Global,
            None,
        ),
    )
    .await
    .map_err(|_| ManagedHarnessError::Deadline)?
    .map_err(|_| ManagedHarnessError::Unavailable)?;
    drop(view);
    if response.error.is_some()
        || response.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES
    {
        return Err(ManagedHarnessError::Invalid);
    }
    let decoded: HarnessServiceResponse =
        bcode_harness_models::decode_response_frame(&response.payload)
            .map_err(|_| ManagedHarnessError::Invalid)?;
    decoded
        .validate_for(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    Ok(decoded)
}

async fn deliver_auth(
    state: &Arc<crate::ServerState>,
    session_id: SessionId,
    auth: &crate::harness_auth::HarnessAuthService,
    instance: bcode_harness_models::HarnessInstance,
    command: bcode_provider_auth::managed::ManagedAuthCommand,
) -> Result<bcode_provider_auth::managed::ManagedFlowSnapshot, ErrorResponse> {
    let ticket = command.ticket.clone();
    let plugin_id = instance.plugin_id.clone();
    let Ok(mut invocation) =
        crate::harness_auth::HarnessAuthInvocation::prepare(command, instance.clone())
    else {
        let _ = auth.delivery_uncertain(&ticket).await;
        return Err(failure(ManagedHarnessError::Uncertain));
    };
    let outgoing = invocation
        .take_request()
        .ok_or_else(|| failure(ManagedHarnessError::Conflict))?;
    let Ok(response) = invoke_sensitive_auth(state, session_id, &outgoing).await else {
        let _ = auth.delivery_uncertain(&ticket).await;
        return Err(failure(ManagedHarnessError::Uncertain));
    };
    let (snapshot, cancellation) = auth
        .accept_harness_response(&plugin_id, &invocation, response)
        .await
        .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
    if let Some(command) = cancellation {
        // Bounded follow-up is issued by the coordinator, never reconstructed from client data.
        let next_ticket = command.ticket.clone();
        let Ok(mut cancel) = crate::harness_auth::HarnessAuthInvocation::prepare(command, instance)
        else {
            let _ = auth.delivery_uncertain(&next_ticket).await;
            return Err(failure(ManagedHarnessError::Uncertain));
        };
        let outgoing = cancel
            .take_request()
            .ok_or_else(|| failure(ManagedHarnessError::Conflict))?;
        let Ok(response) = invoke_sensitive_auth(state, session_id, &outgoing).await else {
            let _ = auth.delivery_uncertain(&next_ticket).await;
            return Err(failure(ManagedHarnessError::Uncertain));
        };
        let (snapshot, pending) = auth
            .accept_harness_response(&plugin_id, &cancel, response)
            .await
            .map_err(|_| failure(ManagedHarnessError::Uncertain))?;
        if let Some(pending) = pending {
            let _ = auth.delivery_uncertain(&pending.ticket).await;
        }
        return Ok(snapshot);
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{
        HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthCustody, HarnessInstance,
        HarnessRequest,
    };

    fn inspect_call() -> ManagedSessionCall {
        ManagedSessionCall {
            session_id: Some(SessionId::new().into()),
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "inspection".into(),
                instance: HarnessInstance {
                    instance_id: "instance".into(),
                    plugin_id: "native".into(),
                    executable: "/explicit/native".into(),
                    config_namespace: "/explicit/config".into(),
                    auth: HarnessAuthBinding {
                        provider_id: "auth".into(),
                        profile: "native".into(),
                        credential_namespace: "credentials".into(),
                        custody: HarnessAuthCustody::NativeManaged,
                    },
                },
                kind: HarnessRequestKind::Inspect,
            },
            parent_session_id: None,
            assistance_destination_session_id: None,
        }
    }

    /// The inspect call sent to `operation`, whether or not that operation carries it.
    fn request(operation: CallOperation) -> ManagedSessionRequest {
        ManagedSessionRequest::call(operation, &inspect_call()).unwrap()
    }

    fn auth_flow_request() -> client::AuthFlowStatusRequest {
        client::AuthFlowStatusRequest {
            request: managed::ManagedAuthFlowRequest {
                session_id: SessionId::new().into(),
                instance_id: "instance".into(),
                handle: bcode_provider_auth_models::managed::ManagedAuthHandle {
                    daemon_epoch: "credentials".into(),
                    flow_id: 1,
                },
            },
        }
    }

    #[tokio::test]
    async fn prior_terminal_issue_is_fenced_independently_of_daemon_memory() {
        let root = tempfile::tempdir().unwrap();
        let mut state = crate::tests::test_server_state(bcode_session::SessionManager::default());
        state.state_root = root.path().to_path_buf();
        let namespace = bcode_provider_auth_models::managed::AuthNamespace {
            plugin_id: "native".into(),
            credential_namespace: "/explicit/config".into(),
        };
        assert!(require_unissued_terminal(&state, &namespace).is_ok());
        let path = terminal_fence_path(&state, &namespace).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Even a partially written prior issue must not become another launch permit.
        std::fs::write(&path, []).unwrap();
        assert_eq!(
            require_unissued_terminal(&state, &namespace)
                .unwrap_err()
                .code,
            "managed_session_uncertain"
        );
        assert!(path.exists());
        drop(state);
    }

    #[tokio::test]
    async fn missing_canonical_bridge_fails_closed_without_native_dispatch() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let result = dispatch(
            &state,
            ManagedCaller::Client(ClientId::new()),
            request(CallOperation::Inspect),
        )
        .await;
        assert_eq!(
            result.unwrap_err().code,
            "managed_session_storage_unavailable"
        );
        assert!(state.managed_sessions.get().is_none());
        drop(state);
    }

    #[tokio::test]
    async fn generic_service_route_never_returns_sensitive_interaction_material() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let request = client::AuthInteractionRequest {
            request: auth_flow_request().request,
        };
        let error = service(
            &state,
            ClientId::new(),
            contract::OP_AUTH_INTERACTION.as_str().into(),
            managed::request_frame::<client::AuthInteractionEndpoint>(&request).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "managed_session_sensitive_transport_required");
        assert!(state.managed_auth.get().is_none());
        drop(state);
    }

    #[tokio::test]
    async fn auth_only_channel_rejects_non_auth_before_plugin_dispatch() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let request = inspect_call();
        let error = invoke_sensitive_auth(&state, SessionId::new(), &request.harness)
            .await
            .unwrap_err();
        drop(state);
        assert_eq!(error, ManagedHarnessError::Invalid);
    }

    #[tokio::test]
    async fn operation_mismatch_rejects_before_admission() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let result = dispatch(
            &state,
            ManagedCaller::Client(ClientId::new()),
            request(CallOperation::Respond),
        )
        .await;
        assert_eq!(result.unwrap_err().code, "managed_session_invalid");
        assert!(state.managed_sessions.get().is_none());
        drop(state);
    }

    #[tokio::test]
    async fn model_invocations_cannot_enter_sensitive_auth_route() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let result = dispatch(
            &state,
            ManagedCaller::Invocation {
                session_id: SessionId::new(),
                plugin_id: "native".into(),
                invocation_id: "invocation".into(),
            },
            ManagedSessionRequest::new::<client::AuthBeginEndpoint>(&client::AuthBeginRequest {
                request: managed::ManagedAuthRequest {
                    session_id: SessionId::new().into(),
                    instance_id: "instance".into(),
                },
            })
            .unwrap(),
        )
        .await;
        assert_eq!(result.unwrap_err().code, "managed_session_unsupported");
        assert!(state.managed_auth.get().is_none());
        drop(state);
    }

    #[test]
    fn fresh_start_or_callback_material_is_not_ordinary_runtime_authority() {
        let value =
            ManagedSessionRequest::new::<client::AuthFlowStatusEndpoint>(&auth_flow_request())
                .unwrap();
        assert!(CallOperation::Inspect.decode_frame(&value.frame).is_err());
        assert!(value.decode::<client::AuthBeginEndpoint>().is_err());
        assert!(!format!("{value:?}").contains("credentials"));
    }

    #[tokio::test]
    async fn history_cannot_inherit_cross_session_authority_from_parentage() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        let query = bcode_plugin_sdk::managed_session::ManagedSessionHistoryRequest {
            session_id: SessionId::new().into(),
            after: None,
            limit: 1,
        };
        let result = dispatch(
            &state,
            ManagedCaller::Invocation {
                session_id: SessionId::new(),
                plugin_id: "native".into(),
                invocation_id: "invocation".into(),
            },
            ManagedSessionRequest::new::<client::HistoryEndpoint>(&client::HistoryRequest {
                request: query,
            })
            .unwrap(),
        )
        .await;
        drop(state);
        assert_eq!(result.unwrap_err().code, "managed_session_stale_owner");
    }

    #[tokio::test]
    async fn auth_coordinator_requires_a_published_execution_lifetime() {
        let state = Arc::new(crate::tests::test_server_state(
            bcode_session::SessionManager::default(),
        ));
        assert_ne!(state.daemon_status.instance_id, "");
        let error = auth_coordinator(&state).await.unwrap_err();
        assert_eq!(error.code, "managed_session_unavailable");
        assert!(state.managed_auth.get().is_none());
        drop(state);
    }
}
