//! Native approvals the host decided, kept until their answer is recorded.
//!
//! The page that raises an approval records the host's decision. The native agent waits until it
//! gets that answer, so a decision leaves this list only when its answer is recorded, when the
//! interaction is no longer open, or when the native transport is closed. A failed delivery is
//! tried again with the same response id. Canonical storage claims an interaction once, so a
//! delivery whose result is uncertain is never sent twice, and neither is one that the user
//! answered meanwhile.
//!
//! An approval that rests on permission bypass is given only while the session has not stepped out
//! of bypass since it was decided. After that the user answers.

use bcode_harness_models::{
    HarnessInteraction, HarnessInteractionKind, HarnessObservation, HarnessObservationKind,
};
use bcode_session_models::SessionId;
use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Delay before the first retry of a failed delivery; doubled for each further failure.
pub const MIN_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(30);

/// Host decisions awaiting delivery, per session and native request, process-local.
#[derive(Debug, Default)]
pub struct NativeApprovals {
    pending: Mutex<BTreeMap<SessionId, BTreeMap<String, Pending>>>,
    /// How often each session's bypass was revoked. Locked after `pending`.
    revocations: Mutex<BTreeMap<SessionId, u64>>,
}

#[derive(Debug)]
struct Pending {
    approval: HarnessInteraction,
    decision: HostApprovalDecision,
    /// The identity of the answer, the same for every attempt.
    response_id: String,
    /// The decision rests on a bypass that is revoked, so it must not be sent any more.
    revoked: bool,
    /// Whether an attempt is running now.
    delivering: bool,
    failures: u32,
    /// When the next attempt may start, after a failed one.
    paused_until: Option<Instant>,
}

impl Pending {
    fn new(approval: &HarnessInteraction, decision: &HostApprovalDecision, revoked: bool) -> Self {
        Self {
            revoked,
            approval: approval.clone(),
            decision: decision.clone(),
            response_id: format!(
                "{}{}",
                bcode_session_view::external_projection::HOST_DECISION_RESPONSE_PREFIX,
                uuid::Uuid::new_v4()
            ),
            delivering: false,
            failures: 0,
            paused_until: None,
        }
    }

    /// End an attempt, and pause before the next one.
    fn failed(&mut self) {
        self.delivering = false;
        let pause = MIN_RETRY
            .saturating_mul(1 << self.failures.min(16))
            .min(MAX_RETRY);
        self.failures = self.failures.saturating_add(1);
        self.paused_until = Some(Instant::now() + pause);
    }

    fn due(&self, now: Instant) -> Duration {
        if self.delivering {
            return MIN_RETRY;
        }
        self.paused_until
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }
}

/// Whether only permission bypass allowed it.
fn by_bypass(decision: &HostApprovalDecision) -> bool {
    decision.decided_by == HostApprovalAuthority::PermissionBypass
}

/// The approvals `observations` raise, each with the host's decision when it made one.
fn approvals<'a>(
    observations: &'a [HarnessObservation],
    decisions: &'a [HostApprovalDecision],
) -> impl Iterator<Item = (&'a HarnessInteraction, Option<&'a HostApprovalDecision>)> {
    observations.iter().filter_map(|observation| {
        let HarnessObservationKind::Interaction { interaction } = &observation.kind else {
            return None;
        };
        (interaction.kind == HarnessInteractionKind::Approval).then(|| {
            let decision = decisions
                .iter()
                .find(|decision| decision.request_id == interaction.request_id);
            (interaction, decision)
        })
    })
}

impl NativeApprovals {
    /// No approvals awaiting delivery.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: Mutex::new(BTreeMap::new()),
            revocations: Mutex::new(BTreeMap::new()),
        }
    }

    // Every change below leaves the map consistent, so a panic elsewhere must not lose answers.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, BTreeMap<String, Pending>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Track the approvals the host decided in one page that is recorded with these decisions, and
    /// drop those withdrawn. A decision must not be given here before it is recorded: storage
    /// refuses a repeated page that decides otherwise, so what is tracked is what the record says.
    /// `revocations` is what [`Self::revocations`] gave before the decisions were made.
    pub fn recorded(
        &self,
        session: SessionId,
        observations: &[HarnessObservation],
        decisions: &[HostApprovalDecision],
        revocations: u64,
    ) {
        let mut pending = self.lock();
        let revoked = self.revocations(session) != revocations;
        let entries = pending.entry(session).or_default();
        for (approval, decision) in approvals(observations, decisions) {
            if let Some(decision) = decision {
                entries
                    .entry(approval.request_id.clone())
                    .or_insert_with(|| {
                        Pending::new(approval, decision, revoked && by_bypass(decision))
                    });
            }
        }
        for observation in observations {
            if let HarnessObservationKind::InteractionWithdrawn { request_id } = &observation.kind {
                entries.remove(request_id);
            }
        }
        pending.retain(|_, entries| !entries.is_empty());
    }

    /// How often the session's bypass was revoked. Read it before making decisions, so that one
    /// recorded after a revocation is not sent.
    pub fn revocations(&self, session: SessionId) -> u64 {
        self.revocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session)
            .copied()
            .unwrap_or_default()
    }

    /// The session stepped out of bypass: nothing that was approved by it is sent from now on.
    /// Returns the requests that the user answers instead.
    pub fn revoke_bypass(&self, session: SessionId) -> Vec<String> {
        let mut pending = self.lock();
        *self
            .revocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(session)
            .or_default() += 1;
        let mut revoked = Vec::new();
        for (request_id, entry) in pending.get_mut(&session).into_iter().flatten() {
            if by_bypass(&entry.decision) {
                entry.revoked = true;
                // The next attempt only gives the decision up.
                entry.paused_until = None;
                revoked.push(request_id.clone());
            }
        }
        drop(pending);
        revoked
    }

    /// Whether the answer `response_id` to `request_id` is a decision that must not be sent any
    /// more.
    pub fn is_revoked(&self, session: SessionId, request_id: &str, response_id: &str) -> bool {
        self.lock()
            .get(&session)
            .and_then(|entries| entries.get(request_id))
            .is_some_and(|entry| entry.response_id == response_id && entry.revoked)
    }

    /// Drop the session's decisions: its native transport is closed, and with it every request
    /// that waited for an answer.
    pub fn closed(&self, session: SessionId) {
        self.lock().remove(&session);
    }

    /// How long until a decision of `session` should be delivered, or `None` when none waits.
    pub fn due(&self, session: SessionId) -> Option<Duration> {
        let now = Instant::now();
        self.lock()
            .get(&session)?
            .values()
            .map(|entry| entry.due(now))
            .min()
    }

    /// Claim every decision of `session` that is due. Nobody else can claim one of them until its
    /// [`Delivery`] is dropped.
    pub fn claim(&self, session: SessionId) -> Vec<Delivery<'_>> {
        let now = Instant::now();
        let mut pending = self.lock();
        let Some(entries) = pending.get_mut(&session) else {
            return Vec::new();
        };
        let claimed = entries
            .values_mut()
            .filter(|entry| !entry.delivering && entry.due(now).is_zero())
            .map(|entry| {
                entry.delivering = true;
                Delivery {
                    approvals: self,
                    session,
                    approval: entry.approval.clone(),
                    decision: entry.decision.clone(),
                    response_id: entry.response_id.clone(),
                    settled: false,
                }
            })
            .collect();
        drop(pending);
        claimed
    }
}

/// One attempt to deliver a decision. Dropping it without [`Self::settled`], including when the
/// attempt is cancelled, keeps the decision for a later attempt.
#[derive(Debug)]
pub struct Delivery<'a> {
    approvals: &'a NativeApprovals,
    session: SessionId,
    /// The native request to answer.
    pub approval: HarnessInteraction,
    /// The host's recorded decision.
    pub decision: HostApprovalDecision,
    /// The identity of the answer, the same for every attempt.
    pub response_id: String,
    settled: bool,
}

impl Delivery<'_> {
    /// Whether the decision must not be sent any more, because the session left bypass.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.approvals
            .is_revoked(self.session, &self.approval.request_id, &self.response_id)
    }

    /// The answer is recorded, or nothing waits for it any more.
    pub fn settled(mut self) {
        self.settled = true;
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        let mut pending = self.approvals.lock();
        let Some(entries) = pending.get_mut(&self.session) else {
            return;
        };
        // The entry may have been withdrawn meanwhile, or replaced after that.
        let Some(entry) = entries
            .get_mut(&self.approval.request_id)
            .filter(|entry| entry.response_id == self.response_id)
        else {
            return;
        };
        entry.failed();
        if self.settled {
            entries.remove(&self.approval.request_id);
            pending.retain(|_, entries| !entries.is_empty());
        }
        drop(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessCompleteness;

    fn observed(kind: HarnessObservationKind) -> HarnessObservation {
        HarnessObservation {
            observation_id: "o".into(),
            session_id: "s".into(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind,
        }
    }

    fn approval(request_id: &str) -> HarnessObservation {
        observed(HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: request_id.into(),
                session_id: "s".into(),
                generation: 1,
                kind: HarnessInteractionKind::Approval,
                prompt: String::new(),
                scope: String::new(),
                choices: Vec::new(),
                tool_name: Some("Bash".into()),
                input_preview: None,
            },
        })
    }

    fn decision(request_id: &str, approved: bool) -> HostApprovalDecision {
        HostApprovalDecision {
            request_id: request_id.into(),
            approved,
            decided_by: HostApprovalAuthority::AgentPolicy,
            reason: None,
        }
    }

    /// End every pause.
    fn wake(approvals: &NativeApprovals, session: SessionId) {
        for entry in approvals.lock().get_mut(&session).unwrap().values_mut() {
            entry.paused_until = None;
        }
    }

    #[test]
    fn a_failed_delivery_pauses_and_keeps_its_identity() {
        let approvals = NativeApprovals::new();
        let session = SessionId::new();
        approvals.recorded(session, &[approval("a")], &[decision("a", true)], 0);
        assert_eq!(approvals.due(session), Some(Duration::ZERO));
        let first = approvals.claim(session).pop().unwrap();
        let id = first.response_id.clone();
        // One attempt at a time.
        assert_eq!(approvals.claim(session).len(), 0);
        assert_eq!(approvals.due(session), Some(MIN_RETRY));
        drop(first);
        assert!(!approvals.due(session).unwrap().is_zero());
        assert_eq!(approvals.claim(session).len(), 0);
        wake(&approvals, session);
        let second = approvals.claim(session).pop().unwrap();
        assert_eq!(second.response_id, id);
        assert!(second.decision.approved);
        second.settled();
        assert_eq!(approvals.due(session), None);
        assert!(approvals.lock().is_empty());
    }

    #[test]
    fn withdrawal_and_close_forget_decisions() {
        let approvals = NativeApprovals::new();
        let session = SessionId::new();
        let page = [approval("a"), approval("b"), approval("user")];
        approvals.recorded(
            session,
            &page,
            &[decision("a", true), decision("b", false)],
            0,
        );
        approvals.recorded(
            session,
            &[observed(HarnessObservationKind::InteractionWithdrawn {
                request_id: "a".into(),
            })],
            &[],
            0,
        );
        let left = approvals.claim(session);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].approval.request_id, "b");
        approvals.closed(session);
        drop(left);
        assert_eq!(approvals.due(session), None);
    }

    #[test]
    fn a_page_recorded_again_keeps_the_answer_and_its_identity() {
        let approvals = NativeApprovals::new();
        let session = SessionId::new();
        let page = [approval("a")];
        approvals.recorded(session, &page, &[decision("a", true)], 0);
        let first = approvals.claim(session).pop().unwrap();
        let id = first.response_id.clone();
        approvals.recorded(session, &page, &[decision("a", true)], 0);
        assert_eq!(approvals.claim(session).len(), 0);
        drop(first);
        wake(&approvals, session);
        assert_eq!(approvals.claim(session).pop().unwrap().response_id, id);
    }

    #[test]
    fn leaving_bypass_stops_only_what_bypass_approved() {
        let approvals = NativeApprovals::new();
        let session = SessionId::new();
        let bypassed = |request_id| HostApprovalDecision {
            decided_by: HostApprovalAuthority::PermissionBypass,
            ..decision(request_id, true)
        };
        let page = [approval("a"), approval("policy")];
        let decided = [bypassed("a"), decision("policy", true)];
        approvals.recorded(session, &page, &decided, approvals.revocations(session));
        // An attempt that runs already learns of it, too.
        let running = approvals.claim(session);
        let before = approvals.revocations(session);
        assert_eq!(
            approvals.revoke_bypass(SessionId::new()),
            Vec::<String>::new()
        );
        assert!(running.iter().all(|delivery| !delivery.is_revoked()));
        assert_eq!(approvals.revoke_bypass(session), ["a"]);
        for delivery in &running {
            assert_eq!(delivery.is_revoked(), delivery.approval.request_id == "a");
        }
        // So does a page that was decided before and is recorded after.
        let late = [approval("late"), approval("again")];
        approvals.recorded(session, &late[..1], &[bypassed("late")], before);
        approvals.recorded(session, &late[1..], &[bypassed("again")], before + 1);
        for delivery in approvals.claim(session) {
            assert_eq!(
                delivery.is_revoked(),
                delivery.approval.request_id == "late"
            );
        }
    }
}
