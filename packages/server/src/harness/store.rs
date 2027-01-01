//! Required canonical writer operations. Implementations must use the session actor, not a journal.

use super::ManagedHarnessError;
use bcode_harness_models::{
    HarnessCapabilities, HarnessInstance, HarnessInteraction, HarnessNativeCall,
    HarnessNativeVerdict, HarnessObservationPage, HarnessReceipt, HarnessRequest,
    HarnessServiceResponse, HarnessSessionBinding,
};
use bcode_session_models::SessionId;
use std::future::Future;

/// Host identity is supplied by the owning daemon, never from a portable client payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessOwner {
    /// Canonical Bcode session identity.
    pub session_id: SessionId,
    /// Durable native ownership generation, distinct from model context generation.
    pub generation: u64,
    /// Artifact holding the session lease.
    pub artifact_id: String,
    /// Exact daemon instance holding the lease.
    pub daemon_id: String,
}

/// What canonical storage recorded for one observed native page.
#[derive(Debug, Default)]
pub struct CommittedPage {
    /// The approvals in the page the host answers for the user, decided before the page was
    /// committed and committed with it.
    pub host_decisions: Vec<bcode_session_models::external_harness::HostApprovalDecision>,
    /// The page as recorded, when an observation storage permanently refuses was replaced by
    /// a notice; `None` when the page was recorded as offered.
    pub replaced: Option<Box<HarnessObservationPage>>,
}

/// Bounded exact-session state, read from freshness-checked canonical projections.
#[derive(Debug, Clone)]
pub struct ManagedSession {
    /// Last acknowledged explicit choice still to be applied to a resumed transport.
    pub resume_model: Option<String>,
    /// Canonical sequence authorizing another attempt after a temporary refusal.
    pub restore_retry_after: Option<u64>,
    /// Selected enabled plugin/config/credential namespace.
    pub instance: HarnessInstance,
    /// Native binding, absent before native creation is acknowledged.
    pub binding: Option<HarnessSessionBinding>,
    /// Current canonical routing target, including a live prepared-but-unconfirmed transport.
    pub target: Option<bcode_harness_models::HarnessSessionTarget>,
    /// Previously inspected capabilities, never guessed from vendor identity.
    pub capabilities: HarnessCapabilities,
}

/// Canonical selected-open claim; legacy Open claims cannot authorize this extension.
pub enum SelectedDeliveryClaim {
    /// Exactly one selected native mutation is authorized.
    New,
    /// Identical canonical completion; return it without native I/O.
    Recorded(Box<bcode_harness_models::HarnessModelsResponse>),
    /// Prior delivery may have happened. Never replay.
    Uncertain,
}

/// Result of an atomic exact-request comparison and delivery claim.
pub enum DeliveryClaim {
    /// Only this result authorizes one native call, and only for the supplied owner.
    New,
    /// Identical retry with an already committed response: return it without native delivery.
    Recorded(Box<HarnessServiceResponse>),
    /// Delivery may have occurred, including a prior process loss. Reconcile; never resend.
    Uncertain,
}

/// Canonical host persistence contract used by the production runtime.
///
/// All writes compare the complete owner inside the serialized writer operation. A process-local
/// mutex or a lease checked before the write is insufficient. Implementations retain the lease
/// for the entire native call and commit. Reads are indexed exact-key/bounded-page operations.
/// No operation scans/replays history, invents a new session location, or dispatches native work.
pub trait ManagedHarnessStore: Send + Sync {
    /// A live canonical session lease and durable execution ownership hold. Dropping it must
    /// release only this hold; it must not terminalize native work or erase uncertainty.
    type OwnershipGuard: Send + Sync;

    /// Acquire verified ownership before any native I/O and hold it until the method returns.
    /// Transfers require positive proof of prior release, not a daemon heartbeat timeout alone.
    ///
    /// # Errors
    /// Fails when the owner is stale or foreign, or ownership cannot be verified.
    fn acquire(
        &self,
        owner: &HarnessOwner,
    ) -> impl Future<Output = Result<Self::OwnershipGuard, ManagedHarnessError>> + Send;

    /// Lease/namespace and durable generation verification; parentage does not pass this check.
    ///
    /// # Errors
    /// Fails for a stale or foreign owner and for unavailable canonical state.
    fn load(
        &self,
        owner: &HarnessOwner,
    ) -> impl Future<Output = Result<ManagedSession, ManagedHarnessError>> + Send;

    /// Hold explicit parent-assistance consent and both canonical owners through native delivery.
    /// Implementations without such admission must reject supplied grants and assistance responses.
    /// Controls revoke admission before their native side effect, even if the control later fails.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`] for an Open with parent
    /// assistance or an assistance response. Implementations fail when consent or ownership
    /// cannot be verified.
    fn assistance_guard(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> impl Future<Output = Result<Box<dyn Send + Sync>, ManagedHarnessError>> + Send {
        let _ = owner;
        async move {
            if matches!(&request.kind, bcode_harness_models::HarnessRequestKind::Open { request: open } if open.parent_assistance.is_some())
                || matches!(&request.kind, bcode_harness_models::HarnessRequestKind::Respond { response, .. }
                    if matches!(&response.value, bcode_harness_models::HarnessResponseValue::Assistance { .. }))
            {
                return Err(ManagedHarnessError::Unsupported);
            }
            Ok(Box::new(()) as Box<dyn Send + Sync>)
        }
    }

    /// Claim the exact selected envelope, independently of legacy Open.
    /// Stores without selected-launch persistence must fail before native effects.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// claim cannot be admitted or recorded.
    fn claim_selected(
        &self,
        owner: &HarnessOwner,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> impl Future<Output = Result<SelectedDeliveryClaim, ManagedHarnessError>> + Send {
        let _ = (owner, request);
        async { Err(ManagedHarnessError::Unsupported) }
    }

    /// Commit selected target and requested/effective model evidence under the exact claim.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// evidence cannot be committed under the claim.
    fn commit_selected(
        &self,
        owner: &HarnessOwner,
        request: &bcode_harness_models::HarnessModelsRequest,
        response: &bcode_harness_models::HarnessModelsResponse,
    ) -> impl Future<Output = Result<(), ManagedHarnessError>> + Send {
        let _ = (owner, request, response);
        async { Err(ManagedHarnessError::Unsupported) }
    }

    /// Preserve uncertainty without authorizing another selected delivery.
    ///
    /// # Errors
    /// The default returns [`ManagedHarnessError::Unsupported`]. Implementations fail when the
    /// marker cannot be committed.
    fn uncertain_selected(
        &self,
        owner: &HarnessOwner,
        request: &bcode_harness_models::HarnessModelsRequest,
    ) -> impl Future<Output = Result<(), ManagedHarnessError>> + Send {
        let _ = (owner, request);
        async { Err(ManagedHarnessError::Unsupported) }
    }

    /// Atomically accept the exact bounded request and mark delivery attempted before returning
    /// `New`. Retain canonical request identity/content for conflict detection. If any prior claim
    /// exists, return its committed response or `Uncertain`, never `New`.
    /// Auth requests are forbidden here; sensitive payloads must never enter this store.
    ///
    /// # Errors
    /// Fails for a stale owner, a rejected or conflicting request, and unavailable storage.
    fn claim(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> impl Future<Output = Result<DeliveryClaim, ManagedHarnessError>> + Send;

    /// Persist validated native evidence using an exact retained claim identity. Response commit
    /// must atomically update binding/receipt/interaction projections and reject terminal reopening.
    ///
    /// # Errors
    /// Fails when the evidence is rejected for this owner and claim or cannot be committed.
    fn commit(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
        response: &HarnessServiceResponse,
    ) -> impl Future<Output = Result<(), ManagedHarnessError>> + Send;

    /// Preserve delivery uncertainty after a failed native call. Failure to commit this marker
    /// must still leave the earlier delivery-attempt marker non-replayable.
    ///
    /// # Errors
    /// Fails when the marker cannot be committed under this owner.
    fn uncertain(
        &self,
        owner: &HarnessOwner,
        request: &HarnessRequest,
    ) -> impl Future<Output = Result<(), ManagedHarnessError>> + Send;

    /// Resolve exactly one outstanding interaction under the current generation. The native
    /// response claim must consume this interaction atomically; identical retries return evidence.
    ///
    /// # Errors
    /// Returns [`ManagedHarnessError::Conflict`] when the interaction is not outstanding (the
    /// runtime then looks for an earlier claim of the response), and other errors for a stale
    /// owner or unavailable storage.
    fn interaction(
        &self,
        owner: &HarnessOwner,
        request_id: &str,
    ) -> impl Future<Output = Result<HarnessInteraction, ManagedHarnessError>> + Send;

    /// Exact accepted submission receipt lookup. No history replay.
    ///
    /// # Errors
    /// Fails for a stale owner or unavailable storage; a missing receipt is `None`.
    fn receipt(
        &self,
        owner: &HarnessOwner,
        submission_id: &str,
        attempt_id: &str,
    ) -> impl Future<Output = Result<Option<HarnessReceipt>, ManagedHarnessError>> + Send;

    /// What the session does may change at `when` without any evidence: the turn that was waited
    /// for until then did not come. Implementations tell whoever watches it.
    fn activity_changes_at(&self, owner: &HarnessOwner, when: std::time::Instant) {
        let _ = (owner, when);
    }

    /// Build exact post-commit retention evidence for the current native connection.
    /// Implementations without canonical retention support must not assert acknowledgment.
    ///
    /// # Errors
    /// The default never fails. Implementations fail when retention state cannot be verified.
    fn retention_context(
        &self,
        owner: &HarnessOwner,
        target: &bcode_harness_models::HarnessSessionTarget,
        after: Option<&str>,
    ) -> impl Future<
        Output = Result<Option<bcode_harness_models::HarnessRetentionContext>, ManagedHarnessError>,
    > + Send {
        let _ = (owner, target, after);
        async { Ok(None) }
    }

    /// Canonical append/dedup by stable observation identity. Conflicting duplicate content is an
    /// error. Persist page and cursor atomically, then broadcast committed observations. Tool and
    /// subagent observations remain inert external evidence. This never marks assignment complete.
    ///
    /// # Errors
    /// Fails for a stale owner, conflicting duplicate content or a page that cannot be committed.
    fn observations(
        &self,
        owner: &HarnessOwner,
        page: &HarnessObservationPage,
    ) -> impl Future<Output = Result<(), ManagedHarnessError>> + Send;

    /// Commit a bounded native page with the exact acknowledged input cursor. Keeping cursor
    /// provenance with the page lets canonical storage reject skipped/reordered poll responses.
    /// Existing implementations may delegate to `observations` when their storage derives the
    /// predecessor from immutable page identity; production adapters should override this method.
    ///
    /// An observation storage refuses on its own evidence is refused on every retry, so it must
    /// not hold every later one back: record a notice in its place and return that page.
    ///
    /// An implementation that decides approvals tells `approvals` about each committed page, even
    /// when the caller stops waiting for the commit, so that every recorded decision is delivered.
    ///
    /// # Errors
    /// Fails when the page cannot be committed; the default fails as `observations` does.
    fn observation_page(
        &self,
        owner: &HarnessOwner,
        after: Option<&str>,
        page: &HarnessObservationPage,
        approvals: &std::sync::Arc<super::native_approvals::NativeApprovals>,
    ) -> impl Future<Output = Result<CommittedPage, ManagedHarnessError>> + Send {
        let _ = (after, approvals);
        let committed = self.observations(owner, page);
        async move { committed.await.map(|()| CommittedPage::default()) }
    }

    /// Judge native tool calls that wait for the host's deny rules. Nothing about them is
    /// recorded. The default, for stores without rules, has the native agent ask for each.
    fn judge_native_calls(
        &self,
        owner: &HarnessOwner,
        calls: &[HarnessNativeCall],
    ) -> impl Future<Output = Vec<HarnessNativeVerdict>> + Send {
        let _ = owner;
        std::future::ready(super::native_policy::ask_for_calls(calls))
    }

    /// Publish a committed page's transient live sidecar as session live events.
    ///
    /// Called only after the same page's canonical commit. Live text is presentation only:
    /// it is never persisted and failures never affect the committed page. Stores without a
    /// live event channel ignore it.
    fn publish_live(
        &self,
        owner: &HarnessOwner,
        page: &HarnessObservationPage,
    ) -> impl Future<Output = ()> + Send {
        let _ = (owner, page);
        async {}
    }

    /// Whether the session itself waits when a usage limit ended its turn. A child does not: its
    /// parent is told that the turn failed, and decides.
    fn waits_for_limits(&self, owner: &HarnessOwner) -> impl Future<Output = bool> + Send {
        let _ = owner;
        async { true }
    }

    /// Where the session's history is now, if that can be told.
    fn history_position(&self, owner: &HarnessOwner) -> impl Future<Output = Option<u64>> + Send {
        let _ = owner;
        async { None }
    }

    /// Indexed bounded canonical history remains available when plugins are disabled/offline.
    ///
    /// # Errors
    /// Fails for rejected bounds or cursors and for unavailable canonical storage.
    fn history(
        &self,
        session_id: SessionId,
        after: Option<String>,
        limit: u16,
    ) -> impl Future<Output = Result<HarnessObservationPage, ManagedHarnessError>> + Send;
}
