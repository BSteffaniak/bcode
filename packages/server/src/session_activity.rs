//! Bounded disposable observations of committed session lifecycle facts.

use bcode_session_models::{
    RuntimeWorkStatus, SessionActivityState, SessionEvent, SessionEventKind, SessionId,
};
use std::collections::{BTreeMap, BTreeSet};

// Only equality matters for lifecycle identities. Fixed-width keys keep both the
// 64-entry reorder window and the live sets independent of payload size.
type ActivityId = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityFact {
    Created,
    Permission(ActivityId, bool),
    Exchange(ActivityId, bool),
    Submission(ActivityId, bool),
    TurnStarted(ActivityId),
    TurnFinished(ActivityId),
    WorkStarted(ActivityId),
    WorkFinished(ActivityId, RuntimeWorkStatus),
    Other,
}

impl ActivityFact {
    fn project(kind: &SessionEventKind) -> Option<Self> {
        use sha2::Digest as _;
        let key = |id: &str| -> Option<ActivityId> {
            (id.len() <= 1024).then(|| sha2::Sha256::digest(id.as_bytes()).into())
        };
        Some(match kind {
            SessionEventKind::SessionCreated { .. } => Self::Created,
            SessionEventKind::PermissionRequested { permission_id, .. } => {
                Self::Permission(key(permission_id)?, true)
            }
            SessionEventKind::PermissionResolved { permission_id, .. } => {
                Self::Permission(key(permission_id)?, false)
            }
            SessionEventKind::ToolExchangeRequested { request } => {
                Self::Exchange(key(&request.exchange_id)?, true)
            }
            SessionEventKind::ToolExchangeResolved { event } => {
                Self::Exchange(key(&event.exchange_id)?, false)
            }
            SessionEventKind::SubmissionAccepted { submission } => {
                Self::Submission(key(&submission.id.0)?, true)
            }
            SessionEventKind::SubmissionActivated { submission_id, .. }
            | SessionEventKind::SubmissionCancelled { submission_id } => {
                Self::Submission(key(&submission_id.0)?, false)
            }
            SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            } => {
                use bcode_session_models::WorkSubmissionChange as Change;
                let pending = match change.as_ref() {
                    Change::Accepted { .. } => true,
                    Change::Started | Change::Cancelled | Change::PendingCancelled { .. } => false,
                    Change::Finished { .. }
                    | Change::RecoveryAuthorized { .. }
                    | Change::ContextObserved { .. } => return None,
                };
                Self::Submission(key(&submission_id.0)?, pending)
            }
            SessionEventKind::ModelTurnStarted { turn_id } => Self::TurnStarted(key(turn_id)?),
            SessionEventKind::ModelTurnFinished { turn_id, .. } => {
                Self::TurnFinished(key(turn_id)?)
            }
            SessionEventKind::RuntimeWorkStarted { work_id, .. } => {
                Self::WorkStarted(key(&work_id.0)?)
            }
            SessionEventKind::RuntimeWorkFinished {
                work_id, status, ..
            } if status.is_inactive() => Self::WorkFinished(key(&work_id.0)?, *status),
            _ => Self::Other,
        })
    }
}

#[derive(Debug, Default)]
struct ActivityEvidence {
    sequence: Option<u64>,
    complete: bool,
    poisoned: bool,
    permissions: BTreeSet<ActivityId>,
    exchanges: BTreeSet<ActivityId>,
    submissions: BTreeSet<ActivityId>,
    turns: BTreeSet<ActivityId>,
    work: BTreeSet<ActivityId>,
    outcome: Option<RuntimeWorkStatus>,
    latest_work: Option<ActivityId>,
}

impl ActivityEvidence {
    fn observe(&mut self, sequence: u64, fact: ActivityFact) {
        if self.sequence.is_none() {
            self.complete = !self.poisoned && sequence == 0 && fact == ActivityFact::Created;
        }
        self.sequence = Some(sequence);
        match fact {
            ActivityFact::Permission(id, open) => Self::update(&mut self.permissions, id, open),
            ActivityFact::Exchange(id, open) => Self::update(&mut self.exchanges, id, open),
            ActivityFact::Submission(id, open) => Self::update(&mut self.submissions, id, open),
            ActivityFact::TurnStarted(id) => {
                self.turns.insert(id);
                self.outcome = None;
                self.latest_work = None;
            }
            ActivityFact::TurnFinished(id) => {
                self.turns.remove(&id);
            }
            ActivityFact::WorkStarted(id) => {
                self.work.insert(id);
                self.outcome = None;
                self.latest_work = Some(id);
            }
            ActivityFact::WorkFinished(id, status) => {
                self.work.remove(&id);
                if self.latest_work.is_none_or(|latest| latest == id) {
                    self.outcome = Some(status);
                }
            }
            ActivityFact::Created | ActivityFact::Other => {}
        }
        // Overflow permanently degrades this disposable observation. It must never manufacture idle.
        for ids in [
            &mut self.permissions,
            &mut self.exchanges,
            &mut self.submissions,
            &mut self.turns,
            &mut self.work,
        ] {
            if ids.len() > 128 {
                ids.clear();
                self.complete = false;
            }
        }
    }

    fn update(ids: &mut BTreeSet<ActivityId>, id: ActivityId, open: bool) {
        if open {
            ids.insert(id);
        } else {
            ids.remove(&id);
        }
    }

    fn states(&self) -> (Vec<SessionActivityState>, bool) {
        use SessionActivityState as State;
        let mut states = Vec::new();
        if !self.permissions.is_empty() {
            states.push(State::PermissionWait);
        }
        if !self.exchanges.is_empty() {
            states.push(State::InputWait);
        }
        if !self.submissions.is_empty() {
            states.push(State::Queued);
        }
        if states.is_empty() {
            match self.outcome {
                Some(RuntimeWorkStatus::Failed | RuntimeWorkStatus::TimedOut) => {
                    states.push(State::Failed);
                }
                Some(RuntimeWorkStatus::Cancelled) => states.push(State::Interrupted),
                _ => {}
            }
        }
        (states, self.complete)
    }
}

#[derive(Debug, Default)]
pub struct ActivityObservations {
    sessions: BTreeMap<SessionId, ActivityEvidence>,
    receiver: Option<tokio::sync::broadcast::Receiver<bcode_session::SessionMutationCommitted>>,
    buffered: BTreeMap<SessionId, BTreeMap<u64, ActivityFact>>,
    pending: bool,
    changes: Option<super::activity_changes::ActivityChanges>,
}

impl ActivityObservations {
    /// Subscribe before the server exposes any session creation operation.
    #[must_use]
    pub fn new(
        receiver: tokio::sync::broadcast::Receiver<bcode_session::SessionMutationCommitted>,
    ) -> Self {
        Self {
            receiver: Some(receiver),
            pending: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub(super) fn with_changes(
        mut self,
        changes: super::activity_changes::ActivityChanges,
    ) -> Self {
        self.changes = Some(changes);
        self
    }

    fn degrade_all(&mut self) {
        let changed = self
            .sessions
            .values()
            .any(|facts| facts.complete || !facts.poisoned);
        for facts in self.sessions.values_mut() {
            facts.complete = false;
            facts.poisoned = true;
        }
        if changed && let Some(changes) = &self.changes {
            changes.notify();
        }
    }

    /// Drain bounded newly committed mutations; gaps await contiguous publication.
    /// Lag or closure permanently degrades all existing baselines. No replay occurs.
    #[cfg(test)]
    pub fn drain(&mut self, budget: usize) {
        self.drain_with(budget, |_| {});
    }

    /// Forward identity-verified canonical mutations to another bounded observation registry.
    /// Delivery may be reordered or duplicated; the callback must deduplicate by sequence.
    /// Events are borrowed only for this call and are not retained in another payload queue.
    pub fn drain_with(&mut self, budget: usize, mut observe: impl FnMut(&SessionEvent)) {
        if self.receiver.is_none() {
            return;
        }
        self.pending = true;
        for _ in 0..budget {
            let result = self.receiver.as_mut().expect("receiver exists").try_recv();
            match result {
                Ok(mutation) => {
                    if mutation.session_id == mutation.event.session_id
                        && mutation.summary.id == mutation.session_id
                    {
                        // Fresh children commit SessionCreated and ChildSessionCreated in
                        // staging, outside this feed. The immutable parent on the committed
                        // summary proves that fixed, activity-free prefix. Never skip a
                        // subsequent event: even sequence 3 might follow a queued prompt.
                        let child_prefix = mutation
                            .summary
                            .parent_id
                            .is_some_and(|parent| parent != mutation.session_id)
                            && mutation.event.sequence == 2;
                        self.observe_canonical(&mutation.event, child_prefix);
                        observe(&mutation.event);
                    } else {
                        self.degrade_all();
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    self.degrade_all();
                    self.buffered.clear();
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    self.degrade_all();
                    return;
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    self.pending = false;
                    return;
                }
            }
        }
        if self
            .receiver
            .as_ref()
            .is_some_and(tokio::sync::broadcast::Receiver::is_empty)
        {
            self.pending = false;
        } else if let Some(changes) = &self.changes {
            // Continue bounded catch-up on a change wake, never wait for an unrelated query.
            changes.notify();
        }
    }

    /// Drop transient state after idle lease release. Keep the contiguous checkpoint,
    /// terminal outcome and unresolved waits; dropping a gap cannot prove coverage.
    pub(super) fn reclaim_idle(&mut self, id: SessionId) {
        let gap = self
            .buffered
            .remove(&id)
            .is_some_and(|buffer| !buffer.is_empty());
        if let Some(facts) = self.sessions.get_mut(&id) {
            if gap {
                facts.complete = false;
                facts.poisoned = true;
            }
            facts.turns.clear();
            facts.work.clear();
        }
    }

    /// Release disposable evidence when runtime observation ownership ends.
    pub fn release(&mut self, id: SessionId) {
        let removed = self.sessions.remove(&id).is_some();
        self.buffered.remove(&id);
        if removed && let Some(changes) = &self.changes {
            changes.for_session(id).notify();
        }
    }

    /// Legacy synthetic observer; manual frontend publication is ignored when subscribed.
    pub fn observe(&mut self, event: &SessionEvent) {
        if self.receiver.is_none() {
            self.observe_canonical(event, false);
        }
    }

    fn observe_canonical(&mut self, event: &SessionEvent, child_prefix: bool) {
        if !self.sessions.contains_key(&event.session_id)
            && self.sessions.len() >= 128
            && let Some((id, _)) = self.sessions.pop_first()
        {
            self.buffered.remove(&id);
            if let Some(changes) = &self.changes {
                changes.for_session(id).notify();
            }
        }
        let facts = self.sessions.entry(event.session_id).or_default();
        if facts
            .sequence
            .is_some_and(|sequence| event.sequence <= sequence)
        {
            return;
        }
        let buffer = self.buffered.entry(event.session_id).or_default();
        if child_prefix
            && facts.sequence.is_none()
            && !facts.poisoned
            && buffer.range(..2).next().is_none()
        {
            facts.sequence = Some(1);
            facts.complete = true;
        }
        let Some(fact) = ActivityFact::project(&event.kind) else {
            facts.complete = false;
            facts.poisoned = true;
            buffer.clear();
            return;
        };
        if let Some(previous) = buffer.get(&event.sequence) {
            if previous != &fact {
                facts.complete = false;
                facts.poisoned = true;
            }
            return;
        }
        // Consume the missing predecessor directly even when the window is full.
        if event.sequence != facts.sequence.map_or(0, |seq| seq.saturating_add(1)) {
            if buffer.len() >= 64 {
                facts.complete = false;
                facts.poisoned = true;
                buffer.clear();
            } else {
                buffer.insert(event.sequence, fact);
            }
            return;
        }
        facts.observe(event.sequence, fact);
        while let Some(next) = facts.sequence.and_then(|seq| seq.checked_add(1))
            && let Some(fact) = buffer.remove(&next)
        {
            facts.observe(next, fact);
        }
    }

    fn covered(&self, id: SessionId) -> bool {
        !self.pending && self.buffered.get(&id).is_none_or(BTreeMap::is_empty)
    }

    pub fn evidence(&self, id: SessionId) -> bcode_session_models::SessionActivityEvidence {
        let observed = self.sessions.get(&id);
        bcode_session_models::SessionActivityEvidence {
            // A model turn and its runtime work can describe the same operation.
            // An incomplete stream may have missed the matching terminal event.
            running: observed
                .filter(|facts| facts.complete && self.covered(id))
                .map_or(0, |facts| {
                    u32::try_from(facts.turns.len().max(facts.work.len())).unwrap_or(u32::MAX)
                }),
            queued: observed.map_or(0, |facts| {
                u32::try_from(facts.submissions.len()).unwrap_or(u32::MAX)
            }),
            permission_waits: observed.map_or(0, |facts| {
                u32::try_from(facts.permissions.len()).unwrap_or(u32::MAX)
            }),
            input_waits: observed.map_or(0, |facts| {
                u32::try_from(facts.exchanges.len()).unwrap_or(u32::MAX)
            }),
            counts_complete: observed.is_some_and(|facts| facts.complete) && self.covered(id),
            observed_event_sequence: observed.and_then(|facts| facts.sequence),
            // Raw tool names/arguments and arbitrary labels are not normalized public operation labels.
            current_operation: None,
        }
    }

    pub fn states(&self, id: SessionId) -> (Vec<SessionActivityState>, bool) {
        let (states, complete) = self
            .sessions
            .get(&id)
            .map_or_else(|| (Vec::new(), false), ActivityEvidence::states);
        (states, complete && self.covered(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: SessionId, sequence: u64, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            session_id: id,
            sequence,
            kind,
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            timestamp_ms: 0,
            provenance: None,
        }
    }

    fn accepted() -> SessionEventKind {
        use bcode_session_models::{
            ClientId, PromptSubmission, SubmissionId, SubmissionPlacement, SubmissionTarget,
            TurnAdmissionMetadata, TurnId,
        };
        SessionEventKind::SubmissionAccepted {
            submission: PromptSubmission {
                id: SubmissionId("queued".into()),
                client_id: ClientId::new(),
                text: "input".into(),
                admission: TurnAdmissionMetadata::default(),
                requested_placement: SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: TurnId("turn".into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        }
    }

    #[tokio::test]
    async fn manager_committed_non_lifecycle_events_preserve_ordered_complete_evidence() {
        let manager = bcode_session::SessionManager::default();
        let mut observations = ActivityObservations::new(manager.subscribe_mutations());
        let summary = manager
            .create_session(None, std::path::PathBuf::from("/"))
            .await
            .unwrap();

        for sequence in 1..=11 {
            let committed = manager
                .append_context_compacted(summary.id, "context".into(), 0)
                .await
                .unwrap();
            assert_eq!(committed.sequence, sequence);
            // A reordered independent publisher must not move this canonical observer.
            observations.observe(&event(summary.id, sequence + 100, accepted()));
        }
        observations.drain(3);
        assert!(!observations.evidence(summary.id).counts_complete);
        let mut delivered = Vec::new();
        observations.drain_with(32, |event| delivered.push(event.sequence));
        assert_eq!(delivered, (3..=11).collect::<Vec<_>>());
        assert!(observations.evidence(summary.id).counts_complete);
        assert_eq!(
            observations.evidence(summary.id).observed_event_sequence,
            Some(11)
        );
        assert_eq!(observations.states(summary.id), (Vec::new(), true));
    }

    #[tokio::test]
    async fn receiver_lag_never_recovers_completeness() {
        let manager = bcode_session::SessionManager::default();
        let summary = manager
            .create_session(None, std::path::PathBuf::from("/"))
            .await
            .unwrap();
        let id = summary.id;
        let seed = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        );
        let mutation = |event: SessionEvent| bcode_session::SessionMutationCommitted {
            session_id: id,
            event,
            summary: summary.clone(),
        };
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        let mut observations = ActivityObservations::new(receiver);
        sender.send(mutation(seed)).unwrap();
        observations.drain(32);
        sender.send(mutation(event(id, 1, accepted()))).unwrap();
        sender.send(mutation(event(id, 2, accepted()))).unwrap();
        observations.drain(32);
        observations.drain(32);
        assert!(!observations.evidence(id).counts_complete);
        assert!(!observations.states(id).1);
    }

    #[tokio::test]
    async fn child_prefix_never_bridges_a_missing_post_creation_mutation() {
        let manager = bcode_session::SessionManager::default();
        let mut summary = manager
            .create_session(None, std::path::PathBuf::from("/"))
            .await
            .unwrap();
        summary.parent_id = Some(SessionId::new());
        let id = summary.id;
        let (sender, receiver) = tokio::sync::broadcast::channel(4);
        let mut observations = ActivityObservations::new(receiver);
        for sequence in [3, 2] {
            sender
                .send(bcode_session::SessionMutationCommitted {
                    session_id: id,
                    event: event(id, sequence, accepted()),
                    summary: summary.clone(),
                })
                .unwrap();
            observations.drain(4);
            assert_eq!(observations.evidence(id).counts_complete, sequence == 2);
        }
        assert_eq!(
            observations.states(id),
            (vec![SessionActivityState::Queued], true)
        );
        assert_eq!(observations.evidence(id).observed_event_sequence, Some(3));
    }

    #[tokio::test]
    async fn reordered_mutations_remain_unknown_until_contiguous() {
        let manager = bcode_session::SessionManager::default();
        let summary = manager
            .create_session(None, std::path::PathBuf::from("/"))
            .await
            .unwrap();
        let id = summary.id;
        let mutation = |event: SessionEvent| bcode_session::SessionMutationCommitted {
            session_id: id,
            event,
            summary: summary.clone(),
        };
        let (sender, receiver) = tokio::sync::broadcast::channel(16);
        let mut observations = ActivityObservations::new(receiver);
        let creation = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        );
        sender.send(mutation(creation)).unwrap();
        observations.drain(100);
        assert!(observations.evidence(id).counts_complete);
        sender.send(mutation(event(id, 2, accepted()))).unwrap();
        observations.drain(100);
        assert!(!observations.evidence(id).counts_complete);
        assert_eq!(observations.evidence(id).observed_event_sequence, Some(0));
        sender.send(mutation(event(id, 1, accepted()))).unwrap();
        observations.drain(100);
        assert!(observations.evidence(id).counts_complete);
        assert_eq!(observations.evidence(id).observed_event_sequence, Some(2));
        observations.release(id);
        assert!(!observations.evidence(id).counts_complete);
    }

    #[test]
    fn reorder_retains_fixed_size_facts_and_idle_drops_gaps_without_claiming_coverage() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        let mut large = accepted();
        if let SessionEventKind::SubmissionAccepted { submission } = &mut large {
            submission.text = "x".repeat(1 << 20);
        }
        observations.observe(&event(id, 2, large));
        let fact = &observations.buffered[&id][&2];
        assert!(std::mem::size_of_val(fact) <= 40);
        assert_eq!(Some(fact), ActivityFact::project(&accepted()).as_ref());
        observations.reclaim_idle(id);
        assert!(!observations.buffered.contains_key(&id));
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: "/".into(),
            },
        ));
        assert!(!observations.evidence(id).counts_complete);
    }

    #[test]
    fn full_reorder_window_accepts_the_missing_predecessor() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        for sequence in 1..=64 {
            observations.observe(&event(id, sequence, accepted()));
        }
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: "/".into(),
            },
        ));
        observations.reclaim_idle(id);
        assert_eq!(
            observations.states(id),
            (vec![SessionActivityState::Queued], true)
        );
        assert_eq!(observations.evidence(id).observed_event_sequence, Some(64));
    }

    #[test]
    fn oversized_lifecycle_identity_degrades_without_retaining_it() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: "/".into(),
            },
        ));
        observations.observe(&event(
            id,
            1,
            SessionEventKind::ModelTurnStarted {
                turn_id: "x".repeat(1025),
            },
        ));
        assert!(!observations.evidence(id).counts_complete);
        assert!(observations.sessions[&id].turns.is_empty());
        assert!(observations.buffered[&id].is_empty());
    }

    #[test]
    fn canonical_zero_creation_and_submission_lifecycle_has_complete_empty_evidence() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        ));
        assert_eq!(observations.states(id), (Vec::new(), true));
        observations.observe(&event(id, 1, accepted()));
        assert_eq!(
            observations.states(id),
            (vec![SessionActivityState::Queued], true)
        );
        observations.observe(&event(
            id,
            2,
            SessionEventKind::SubmissionActivated {
                submission_id: bcode_session_models::SubmissionId("queued".into()),
                turn_id: bcode_session_models::TurnId("turn".into()),
                client_id: bcode_session_models::ClientId::new(),
                text: "input".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ));
        observations.observe(&event(
            id,
            3,
            SessionEventKind::RuntimeWorkFinished {
                work_id: bcode_session_models::WorkId::new("turn"),
                status: RuntimeWorkStatus::Completed,
                finished_at_ms: None,
                message: None,
            },
        ));
        // Empty complete evidence is not completion/acceptance; only an admitted idle
        // scheduler may adapt it to Idle at the application boundary.
        assert_eq!(observations.states(id), (Vec::new(), true));
    }

    #[test]
    fn permission_wait_and_normal_submission_queue_are_concurrent_facts() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        ));
        observations.observe(&event(id, 1, accepted()));
        observations.observe(&event(
            id,
            2,
            SessionEventKind::PermissionRequested {
                permission_id: "permission".into(),
                tool_call_id: "tool".into(),
                producer_plugin_id: None,
                tool_name: "test".into(),
                arguments_json: "{}".into(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: None,
            },
        ));
        assert_eq!(
            observations.states(id),
            (
                vec![
                    SessionActivityState::PermissionWait,
                    SessionActivityState::Queued
                ],
                true
            )
        );
        observations.observe(&event(
            id,
            4,
            SessionEventKind::PermissionResolved {
                permission_id: "permission".into(),
                approved: true,
            },
        ));
        assert!(!observations.states(id).1);
    }

    #[test]
    fn stale_terminal_delivery_cannot_replace_newer_observation() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        let failed = |sequence| {
            event(
                id,
                sequence,
                SessionEventKind::RuntimeWorkFinished {
                    work_id: bcode_session_models::WorkId::new("work"),
                    status: RuntimeWorkStatus::Failed,
                    finished_at_ms: None,
                    message: None,
                },
            )
        };
        observations.observe(&failed(4));
        observations.observe(&event(
            id,
            5,
            SessionEventKind::SubmissionCancelled {
                submission_id: bcode_session_models::SubmissionId("submission".into()),
            },
        ));
        observations.observe(&event(
            id,
            6,
            SessionEventKind::RuntimeWorkFinished {
                work_id: bcode_session_models::WorkId::new("new-work"),
                status: RuntimeWorkStatus::Completed,
                finished_at_ms: None,
                message: None,
            },
        ));
        observations.observe(&failed(4));
        assert_eq!(observations.states(id), (Vec::new(), false));
    }

    #[test]
    fn later_commit_from_old_work_cannot_replace_new_work_outcome() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        ));
        observations.observe(&event(
            id,
            1,
            SessionEventKind::RuntimeWorkStarted {
                work_id: bcode_session_models::WorkId::new("new"),
                kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
                label: "new turn".into(),
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
                parent_work_id: None,
                started_at_ms: None,
                cancellable: false,
            },
        ));
        observations.observe(&event(
            id,
            2,
            SessionEventKind::RuntimeWorkFinished {
                work_id: bcode_session_models::WorkId::new("old"),
                status: RuntimeWorkStatus::Failed,
                finished_at_ms: None,
                message: None,
            },
        ));
        assert_eq!(observations.states(id), (Vec::new(), true));
        assert_eq!(observations.evidence(id).running, 1);
        observations.observe(&event(
            id,
            3,
            SessionEventKind::RuntimeWorkFinished {
                work_id: bcode_session_models::WorkId::new("new"),
                status: RuntimeWorkStatus::Suspended,
                finished_at_ms: None,
                message: None,
            },
        ));
        assert_eq!(observations.evidence(id).running, 0);
    }

    #[test]
    fn permission_queue_evidence_counts_are_own_and_checkpointed() {
        let id = SessionId::new();
        let mut observations = ActivityObservations::default();
        observations.observe(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("/"),
            },
        ));
        observations.observe(&event(id, 1, accepted()));
        let evidence = observations.evidence(id);
        assert_eq!(evidence.queued, 1);
        assert_eq!(evidence.observed_event_sequence, Some(1));
        assert!(evidence.counts_complete);
        assert!(!observations.evidence(SessionId::new()).counts_complete);
        assert!(evidence.current_operation.is_none());
    }

    #[test]
    fn cache_eviction_and_gaps_remain_unknown() {
        let mut observations = ActivityObservations::default();
        for _ in 0..256 {
            let id = SessionId::new();
            observations.observe(&event(
                id,
                7,
                SessionEventKind::SubmissionCancelled {
                    submission_id: bcode_session_models::SubmissionId("submission".into()),
                },
            ));
            assert!(!observations.states(id).1);
        }
        assert_eq!(observations.sessions.len(), 128);
        assert!(!observations.states(SessionId::new()).1);
    }
}
