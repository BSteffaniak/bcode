//! Caller-bound daemon application facade. No IPC caller chooses ownership identity.

use super::{
    HarnessOwner, HarnessPluginTransport, ManagedHarnessError, ManagedHarnessRuntime,
    ManagedHarnessStore, ManagedHarnessTransport, canonical_history,
};
use bcode_harness_models::{
    HarnessObservationPage, HarnessOpenRequest, HarnessReconcileRequest, HarnessResponse,
    HarnessServiceResponse, HarnessSubmission,
};
use bcode_session_models::{ClientId, SessionId};
use std::{sync::Arc, sync::atomic::Ordering};

/// How long a page that is not to wait itself queues behind another one of its session. The other can
/// be held until the native agent writes something, and records whatever that is.
const QUEUES_FOR: std::time::Duration = std::time::Duration::from_secs(1);

type OwnerGuards = std::collections::BTreeMap<
    (SessionId, u64, String, String),
    std::sync::Weak<tokio::sync::Mutex<()>>,
>;

pub(super) fn observation_guard(
    owner: &HarnessOwner,
) -> Result<Arc<tokio::sync::Mutex<()>>, ManagedHarnessError> {
    static GUARDS: std::sync::OnceLock<std::sync::Mutex<OwnerGuards>> = std::sync::OnceLock::new();
    owner_guard(owner, &GUARDS)
}

// Keep explicit switches ordered with restore-and-submit, independently of long polls.
pub(super) fn model_guard(
    owner: &HarnessOwner,
) -> Result<Arc<tokio::sync::Mutex<()>>, ManagedHarnessError> {
    static GUARDS: std::sync::OnceLock<std::sync::Mutex<OwnerGuards>> = std::sync::OnceLock::new();
    owner_guard(owner, &GUARDS)
}

fn owner_guard(
    owner: &HarnessOwner,
    guards: &std::sync::OnceLock<std::sync::Mutex<OwnerGuards>>,
) -> Result<Arc<tokio::sync::Mutex<()>>, ManagedHarnessError> {
    let mut guards = guards
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| ManagedHarnessError::Unavailable)?;
    guards.retain(|_, guard| guard.strong_count() > 0);
    let key = (
        owner.session_id,
        owner.generation,
        owner.artifact_id.clone(),
        owner.daemon_id.clone(),
    );
    if let Some(guard) = guards.get(&key).and_then(std::sync::Weak::upgrade) {
        return Ok(guard);
    }
    if guards.len() >= 1024 {
        return Err(ManagedHarnessError::Unavailable);
    }
    let guard = Arc::new(tokio::sync::Mutex::new(()));
    guards.insert(key, Arc::downgrade(&guard));
    drop(guards);
    Ok(guard)
}

/// Drain one bounded native observation page for a delegated child under its full owner.
///
/// The caller must already have been admitted for `owner` (delegated invocation control).
/// Uses exactly the atomically committed actor cursor, serializes with attachment pollers
/// through the same observer guard, and commits before returning. This is observation only:
/// it never submits, responds, interrupts or replays a native mutation.
/// # Errors
/// Rejects stale owners, missing targets, unavailable native transports and failed commits.
pub async fn drain_delegated_observations<S: ManagedHarnessStore, T: ManagedHarnessTransport>(
    state: &Arc<crate::ServerState>,
    runtime: &ManagedHarnessRuntime<S, T>,
    owner: &HarnessOwner,
    limit: u16,
) -> Result<usize, ManagedHarnessError> {
    if state.shutdown_requested.load(Ordering::SeqCst) {
        return Err(ManagedHarnessError::Unavailable);
    }
    let guard = observation_guard(owner)?;
    let observer = guard.lock().await;
    runtime.verify_owner(owner).await?;
    let canonical = super::CanonicalHarnessStore::new(state);
    let durable = canonical.durable(owner)?;
    let ownership = canonical.acquire(owner).await?;
    let current = state
        .sessions
        .external_harness_state(&durable)
        .await
        .map_err(|_| ManagedHarnessError::Storage)?;
    if current.owner.generation != owner.generation || current.target.is_none() {
        return Err(ManagedHarnessError::StaleOwner);
    }
    let page = Box::pin(runtime.observe(
        owner,
        format!("delegated-poll:{}", uuid::Uuid::new_v4()),
        current.observation_after,
        limit,
        0,
    ))
    .await?;
    tracing::debug!(target: "bcode_server::harness", observations = page.observations.len(),
        hydration = page.hydration_requests.len(), retained = page.retention.is_some(),
        cursor_present = page.next_after.is_some(), "delegated observation page committed");
    drop(ownership);
    drop(canonical);
    drop(observer);
    Ok(page.observations.len() + page.hydration_requests.len() + page.live.len())
}

/// Application access bound to a caller already authenticated by the daemon.
///
/// Construction is not portable authorization. The daemon request dispatcher must supply its
/// registered client ID, never deserialize one from a harness request.
pub struct ManagedHarnessApplication<'a, S, T = HarnessPluginTransport> {
    state: &'a Arc<crate::ServerState>,
    /// The admitted client; `None` for the daemon's own observation of a session it owns.
    client_id: Option<ClientId>,
    runtime: &'a ManagedHarnessRuntime<S, T>,
    admitted_owner: Option<HarnessOwner>,
}

impl<'a, S: ManagedHarnessStore, T: ManagedHarnessTransport> ManagedHarnessApplication<'a, S, T> {
    /// Bind the host-authenticated client to the daemon-owned runtime.
    #[must_use]
    pub const fn new(
        state: &'a Arc<crate::ServerState>,
        client_id: ClientId,
        runtime: &'a ManagedHarnessRuntime<S, T>,
    ) -> Self {
        Self {
            state,
            client_id: Some(client_id),
            runtime,
            admitted_owner: None,
        }
    }

    /// The daemon's own access for observing a session it owns after its last attached client
    /// left while native work was still running. No client is involved, so there is no client
    /// namespace to compare; the full canonical owner is still revalidated before every page.
    /// Use only for observation (see `docs/daemon-dormancy.md`).
    #[must_use]
    pub const fn for_daemon_observation(
        state: &'a Arc<crate::ServerState>,
        runtime: &'a ManagedHarnessRuntime<S, T>,
        owner: HarnessOwner,
    ) -> Self {
        Self {
            state,
            client_id: None,
            runtime,
            admitted_owner: Some(owner),
        }
    }

    /// Retain lane-11 canonical admission, including prepared transports without native identity.
    /// Runtime independently revalidates this full owner in the canonical writer before effects.
    #[must_use]
    pub const fn with_owner(
        state: &'a Arc<crate::ServerState>,
        client_id: ClientId,
        runtime: &'a ManagedHarnessRuntime<S, T>,
        owner: HarnessOwner,
    ) -> Self {
        Self {
            state,
            client_id: Some(client_id),
            runtime,
            admitted_owner: Some(owner),
        }
    }

    async fn scope(&self, session_id: SessionId) -> Result<(), ManagedHarnessError> {
        if self.state.shutdown_requested.load(Ordering::SeqCst) {
            return Err(ManagedHarnessError::Unavailable);
        }
        crate::session_operations::require_selected_location(self.state, session_id)
            .await
            .map_err(|_| ManagedHarnessError::StaleOwner)?;
        if let Some(client_id) = self.client_id
            && self
                .state
                .active_session_namespace_mismatch(session_id, client_id)
                .await
                .is_some()
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        Ok(())
    }

    /// Drive one bounded native page using actor-owned cursor evidence. Concurrent attachment
    /// pollers serialize by full owner; controls never acquire this observer-only guard.
    ///
    /// `wait_millis` lets an adapter hold the page until native output arrives. Returns the
    /// committed page's progress: observations, hydration requests the host must answer and
    /// transient live updates. Live-only streaming pages are progress, so the daemon watch
    /// asks for the next page immediately instead of backing off mid-stream. Without a wait it
    /// leaves the page to another poller that holds one for long.
    /// # Errors
    /// Rejects stale caller/instance/generation, unavailable state and failed canonical commits.
    pub async fn poll_observations(
        &self,
        query: &bcode_plugin_sdk::managed_session::ManagedSessionPollRequest,
        wait_millis: u32,
    ) -> Result<usize, ManagedHarnessError> {
        query.validate().map_err(|_| ManagedHarnessError::Invalid)?;
        let initial = self.owner(query.session_id.into()).await?;
        if initial.generation != query.generation {
            return Err(ManagedHarnessError::StaleOwner);
        }
        let guard = observation_guard(&initial)?;
        let observer = if wait_millis == 0 {
            match tokio::time::timeout(QUEUES_FOR, guard.lock()).await {
                Ok(observer) => observer,
                Err(_) => return Ok(0),
            }
        } else {
            guard.lock().await
        };
        let owner = self.owner(query.session_id.into()).await?;
        if owner != initial {
            return Err(ManagedHarnessError::StaleOwner);
        }
        let canonical = super::CanonicalHarnessStore::new(self.state);
        let durable = canonical.durable(&owner)?;
        let ownership = canonical.acquire(&owner).await?;
        let current = self
            .state
            .sessions
            .external_harness_state(&durable)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?;
        if current.instance.instance_id != query.instance_id
            || current.owner.generation != query.generation
            || current.target.is_none()
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        // Native ack uses exactly the atomically committed actor cursor, including empty pages.
        // The runtime selects the latest target, obtains retention and commits before returning.
        let page = Box::pin(self.runtime.observe(
            &owner,
            format!("attachment-poll:{}", uuid::Uuid::new_v4()),
            current.observation_after,
            query.limit,
            wait_millis,
        ))
        .await?;
        drop(ownership);
        drop(canonical);
        drop(observer);
        // Native calls wait for the next request, which carries their verdicts.
        Ok(page.observations.len()
            + page.hydration_requests.len()
            + page.live.len()
            + page.native_calls.len())
    }

    /// Resolve the full durable managed owner, whether pre-open, prepared or confirmed.
    /// This is not transfer or dispatch authority: runtime store acquire/claim must compare the
    /// durable full owner and retain its lease. Parentage and supplied generations are not used.
    /// # Errors
    /// Rejects missing managed state, wrong locations, namespace conflicts and unavailable projections.
    pub async fn owner(&self, session_id: SessionId) -> Result<HarnessOwner, ManagedHarnessError> {
        self.scope(session_id).await?;
        if let Some(owner) = &self.admitted_owner {
            if owner.session_id != session_id {
                return Err(ManagedHarnessError::StaleOwner);
            }
            self.runtime.verify_owner(owner).await?;
            return Ok(owner.clone());
        }
        let owner = super::CanonicalHarnessStore::new(self.state)
            .current_owner(session_id)
            .await?;
        self.runtime.verify_owner(&owner).await?;
        Ok(owner)
    }

    /// Inspect native provenance/capabilities for an already bound managed session.
    /// # Errors
    /// Rejects wrong namespace, unavailable plugins and stale canonical ownership.
    pub async fn inspect(
        &self,
        session_id: SessionId,
        request_id: String,
    ) -> Result<bcode_harness_models::HarnessInspection, ManagedHarnessError> {
        self.runtime
            .inspect(&self.owner(session_id).await?, request_id)
            .await
    }

    /// Submit against canonical ownership; input generation must match rather than being rewritten.
    /// # Errors
    /// Returns normalized scope, ownership, contract, storage or native-delivery uncertainty errors.
    pub async fn submit(
        &self,
        session_id: SessionId,
        submission: HarnessSubmission,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        let owner = self.owner(session_id).await?;
        // The message does not name the agent whose rules bind the native one, so a restart in the
        // middle of the turn must find it stored.
        if let Err(error) = self.state.sessions.save_current_agent(session_id).await {
            tracing::warn!(target: "bcode_server::harness", %session_id, %error, "the chosen agent of a managed session could not be stored");
        }
        self.runtime.submit(&owner, submission).await
    }

    /// Answer the exact outstanding native interaction after ordinary application caller admission.
    /// # Errors
    /// Rejects wrong request, stale generation, scope conflict and uncertain previous delivery.
    pub async fn respond(
        &self,
        session_id: SessionId,
        response: HarnessResponse,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.runtime
            .respond(&self.owner(session_id).await?, response)
            .await
    }

    /// Poll one bounded native page under canonical current ownership.
    /// # Errors
    /// Rejects invalid pages, unavailable native execution or unverifiable ownership.
    pub async fn observe(
        &self,
        session_id: SessionId,
        request_id: String,
        after: Option<String>,
        limit: u16,
        wait_millis: u32,
    ) -> Result<HarnessObservationPage, ManagedHarnessError> {
        let owner = self.owner(session_id).await.inspect_err(|error| {
            tracing::warn!(target: "bcode_server::harness", stage = "observe_owner", category = %error, "managed observation admission failed");
        })?;
        let guard = observation_guard(&owner)?;
        let _observer = guard.lock().await;
        self.owner(session_id).await?;
        self.runtime
            .observe(&owner, request_id, after, limit, wait_millis)
            .await
    }

    /// Request interruption, never infer settlement from acknowledgment.
    /// # Errors
    /// Rejects scope conflicts, unsupported interruption or ambiguous previous delivery.
    pub async fn cancel(
        &self,
        session_id: SessionId,
        mutation_id: String,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.cancel_turn(session_id, mutation_id, None).await
    }

    /// Request interruption of the turn of `expected_submission_id` only (see
    /// the runtime's `cancel_turn`).
    /// # Errors
    /// Rejects scope conflicts, unsupported interruption or ambiguous previous delivery.
    pub async fn cancel_turn(
        &self,
        session_id: SessionId,
        mutation_id: String,
        expected_submission_id: Option<String>,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.runtime
            .cancel_turn(
                &self.owner(session_id).await?,
                mutation_id,
                expected_submission_id,
            )
            .await
    }

    /// Request a mid-session native setting change under canonical current ownership.
    /// # Errors
    /// Rejects scope conflicts, undeclared capabilities or ambiguous previous delivery.
    pub async fn configure(
        &self,
        session_id: SessionId,
        mutation_id: String,
        setting: bcode_harness_models::HarnessSessionSetting,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.runtime
            .configure(&self.owner(session_id).await?, mutation_id, setting)
            .await
    }

    /// Close native transport without cancelling descendants or claiming assignment completion.
    /// # Errors
    /// Rejects stale ownership and ambiguous previous delivery.
    pub async fn close(
        &self,
        session_id: SessionId,
        mutation_id: String,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.runtime
            .close(&self.owner(session_id).await?, mutation_id)
            .await
    }

    /// Reconcile exact retained native identities without mutation replay.
    /// # Errors
    /// Rejects foreign identities and unavailable/unverifiable evidence.
    pub async fn reconcile(
        &self,
        session_id: SessionId,
        request_id: String,
        request: HarnessReconcileRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.runtime
            .reconcile(&self.owner(session_id).await?, request_id, request)
            .await
    }

    /// Open an already-created ordinary Bcode session using a host-prepared canonical owner.
    /// The owner must come from durable pre-open admission, not IPC. Serving identity and client
    /// scope are checked here; runtime store acquisition verifies that admission before delivery.
    /// This method does not manufacture generation one or adopt an unrelated native session.
    /// # Errors
    /// Rejects foreign daemon/artifact identity, namespace conflicts and uncertain native delivery.
    pub async fn open(
        &self,
        owner: &HarnessOwner,
        request: HarnessOpenRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        self.scope(owner.session_id).await?;
        let artifact = self
            .state
            .daemon_status
            .artifact_id
            .as_ref()
            .ok_or(ManagedHarnessError::StaleOwner)?
            .to_string();
        if owner.artifact_id != artifact || owner.daemon_id != self.state.daemon_status.instance_id
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        self.runtime.open(owner, request).await
    }

    /// Resume only a canonically bound session. Initial creation requires a durable pre-open claim;
    /// never fabricate a binding/native ID to make initial open pass this boundary.
    /// # Errors
    /// Rejects unbound sessions, mismatched resume binding and uncertain native delivery.
    pub async fn resume(
        &self,
        session_id: SessionId,
        request: HarnessOpenRequest,
    ) -> Result<HarnessServiceResponse, ManagedHarnessError> {
        if request.resume.is_none() {
            return Err(ManagedHarnessError::Invalid);
        }
        self.runtime
            .open(&self.owner(session_id).await?, request)
            .await
    }

    /// Read bounded canonical history even with native plugin disabled or uninstalled.
    /// # Errors
    /// Rejects invalid bounds, wrong locations or degraded canonical storage.
    pub async fn history(
        &self,
        session_id: SessionId,
        after: Option<String>,
        limit: u16,
    ) -> Result<HarnessObservationPage, ManagedHarnessError> {
        self.scope(session_id).await?;
        canonical_history(self.state, session_id, after, limit).await
    }
}
