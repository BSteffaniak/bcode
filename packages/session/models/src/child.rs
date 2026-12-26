//! Portable recursive session relationship and activity contracts.

use crate::{SessionId, SessionSummary};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Idempotent creation of a fresh ordinary child in the parent's verified state location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildCreateRequest {
    /// Caller-retained identity; retries must use the same immutable request.
    pub child_id: SessionId,
    /// Immutable direct parent; unrelated to workflow provenance or derivation.
    pub parent_id: SessionId,
    /// Initial explicit title, not the subsequently editable title.
    pub name: Option<String>,
    /// Authorized working directory; no parent context is implicitly copied.
    pub working_directory: PathBuf,
}

/// Bounded ID-ordered candidate query for direct children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildQuery {
    /// Direct parent to select.
    pub parent_id: SessionId,
    /// Exclusive candidate cursor, including candidates that were not children.
    pub after: Option<SessionId>,
    /// Candidate work budget, between one and 128.
    pub limit: usize,
}

/// Direct children observed within one bounded candidate window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildPage {
    /// Verified children; a sparse window may contain none.
    pub children: Vec<SessionSummary>,
    /// Last examined candidate when additional candidates remain.
    pub next_after: Option<SessionId>,
    /// Whether catalog discovery is trustworthy, independently of pagination.
    /// False does not prove that an unobserved child does not exist.
    pub complete: bool,
    /// Reasons discovery or individual candidates could not be verified.
    pub issues: Vec<String>,
}

/// Unverified direct-child ids read from the parent's relationship index only.
///
/// No child metadata is opened, so ids are relationship receipts rather than verified
/// summaries. Used for bounded counting; use [`SessionChildPage`] for verified children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildIdPage {
    /// Indexed children in id order.
    pub child_ids: Vec<SessionId>,
    /// Last returned id when further candidates remain.
    pub next_after: Option<SessionId>,
    /// Whether the parent index is trustworthy, independently of pagination.
    pub complete: bool,
    /// Reasons the index could not be trusted.
    pub issues: Vec<String>,
}

/// Relationship scope requested for activity observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityScope {
    /// Only the queried session.
    Own,
    /// Only its immediate children, in addition to its own activity.
    DirectChildren,
}

/// Bounded non-owning activity query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivityQuery {
    /// Requested relationship scope.
    pub scope: SessionActivityScope,
    /// Exclusive continuation identity.
    pub after: Option<SessionId>,
    /// Observation work budget, between one and 128.
    pub limit: usize,
}

/// Observed activity facts; multiple concurrent states may be present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityState {
    /// Work is executing.
    Running,
    /// Work is awaiting admission.
    Queued,
    /// A permission decision is pending.
    PermissionWait,
    /// User input is pending.
    InputWait,
    /// No active work is observed; this alone does not establish turn completion.
    Idle,
    /// A failure is observed.
    Failed,
    /// Work was interrupted.
    Interrupted,
    /// State cannot be verified.
    Unknown,
    /// The last turn completed. This does not imply acceptance of the assignment.
    Settled,
    /// A usage limit ended the last turn, and the session waits for its reset.
    LimitWait,
}

/// Non-owning portable activity for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    /// Session observed.
    pub session_id: SessionId,
    /// Immutable direct parent, when verified.
    pub parent_id: Option<SessionId>,
    /// Concurrent activity facts, not a scalar winner chosen by presentation.
    pub states: Vec<SessionActivityState>,
    /// Optional own-session evidence; never an aggregate subtree count.
    #[serde(default)]
    pub evidence: Option<SessionActivityEvidence>,
}

/// Bounded normalized activity evidence for one session only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivityEvidence {
    /// Observed executing operations.
    pub running: u32,
    /// Observed queued operations.
    pub queued: u32,
    /// Observed pending permission decisions.
    pub permission_waits: u32,
    /// Observed pending user-input requests.
    pub input_waits: u32,
    /// Whether these own-session counts cover the complete observation.
    pub counts_complete: bool,
    /// Canonical event checkpoint of this observation, when available.
    pub observed_event_sequence: Option<u64>,
    /// Optional bounded normalized runtime label, not raw tool arguments.
    pub current_operation: Option<String>,
}

/// Observation coverage, separate from the presence of a pagination cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityCoverage {
    /// Requested scope was completely observed.
    Complete,
    /// Valid bounded observations omit part of the requested scope.
    Partial,
    /// Missing, stale, damaged, or unverifiable state prevents trustworthy coverage.
    Degraded,
}

/// Portable activity observation; not a durable stream or reconnect checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivityPage {
    /// Queried session's own activity.
    pub own: SessionActivity,
    /// Bounded observations of direct children only.
    pub descendants: Vec<SessionActivity>,
    /// Exclusive continuation identity, if further observations are available.
    pub next_after: Option<SessionId>,
    /// Truthful requested-scope coverage.
    pub coverage: SessionActivityCoverage,
    /// Observation wall-clock timestamp, not an execution generation.
    pub observed_at_ms: u64,
    /// Reasons for partial or degraded coverage.
    pub issues: Vec<String>,
}

/// Maximum sessions probed in one subtree-probe batch.
pub const MAX_SESSION_SUBTREE_PROBE_BATCH: usize = 32;
/// Maximum direct children examined per probed session for its roll-up.
pub const MAX_SESSION_SUBTREE_PROBE_ROLLUP: usize = 64;

/// Probe several sessions, each with a bounded one-level roll-up of its direct children.
///
/// Recursion stays client-driven: a roll-up covers only the probed session's direct children,
/// read from its relationship index, and never descends further.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubtreeProbeRequest {
    /// Distinct sessions, between one and [`MAX_SESSION_SUBTREE_PROBE_BATCH`].
    pub session_ids: Vec<SessionId>,
    /// Children examined per session, between one and [`MAX_SESSION_SUBTREE_PROBE_ROLLUP`].
    pub rollup_limit: usize,
}

impl SessionSubtreeProbeRequest {
    /// Validate bounds before storage access.
    ///
    /// # Errors
    /// Returns a message when the batch is empty, too large or repeats a session, or the
    /// roll-up limit is out of range.
    pub fn validate(&self) -> Result<(), String> {
        let distinct = self
            .session_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if !(1..=MAX_SESSION_SUBTREE_PROBE_BATCH).contains(&self.session_ids.len())
            || distinct != self.session_ids.len()
            || !(1..=MAX_SESSION_SUBTREE_PROBE_ROLLUP).contains(&self.rollup_limit)
        {
            return Err(format!(
                "subtree probe requires 1..={MAX_SESSION_SUBTREE_PROBE_BATCH} distinct sessions and 1..={MAX_SESSION_SUBTREE_PROBE_ROLLUP} roll-up entries"
            ));
        }
        Ok(())
    }
}

/// Activity roll-up over one session's direct children.
///
/// Each count is the number of examined children exhibiting that state. Activity states are
/// concurrent facts, so one child can contribute to several counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildRollup {
    /// Children examined.
    pub observed: u32,
    /// Children with executing work.
    pub running: u32,
    /// Children with queued work.
    pub queued: u32,
    /// Children waiting for a permission decision or user input.
    pub waiting: u32,
    /// Children with an observed failure or interruption.
    pub failed: u32,
    /// Children verified idle.
    pub idle: u32,
    /// Children whose state cannot be verified.
    pub unknown: u32,
    /// More children exist beyond the examined window; counts are lower bounds.
    pub more: bool,
    /// Whether the probed session's relationship index is trustworthy.
    pub complete: bool,
}

impl SessionChildRollup {
    /// Add one examined child's concurrent activity states.
    pub fn add(&mut self, states: &[SessionActivityState]) {
        use SessionActivityState as State;
        self.observed = self.observed.saturating_add(1);
        let has = |wanted: &[State]| states.iter().any(|state| wanted.contains(state));
        for (count, wanted) in [
            (&mut self.running, &[State::Running][..]),
            (&mut self.queued, &[State::Queued][..]),
            (
                &mut self.waiting,
                &[State::PermissionWait, State::InputWait][..],
            ),
            (&mut self.failed, &[State::Failed, State::Interrupted][..]),
            (&mut self.idle, &[State::Idle][..]),
            (&mut self.unknown, &[State::Unknown][..]),
        ] {
            if has(wanted) {
                *count = count.saturating_add(1);
            }
        }
    }
}

/// One probed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubtreeProbe {
    /// Probed session.
    pub session_id: SessionId,
    /// Immutable direct parent, when verified.
    pub parent_id: Option<SessionId>,
    /// The session's own activity.
    pub activity: SessionActivity,
    /// Whether the session has any children: `Some(true)` when one is indexed, `Some(false)`
    /// when its trustworthy index is empty, and `None` when the index cannot be trusted.
    pub has_descendants: Option<bool>,
    /// Roll-up over the session's direct children, including their count.
    pub rollup: SessionChildRollup,
    /// Reasons parts of this probe are degraded.
    pub issues: Vec<String>,
}

/// One requested probe; failures are per session and never fail the batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubtreeProbeEntry {
    /// Requested session.
    pub session_id: SessionId,
    /// The probe, or a normalized failure such as an absent or damaged session.
    pub probe: Result<SessionSubtreeProbe, crate::application::SessionApplicationFailure>,
}

/// Probes in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSubtreeProbeBatch {
    /// One entry per requested session, in request order.
    pub entries: Vec<SessionSubtreeProbeEntry>,
    /// Observation wall-clock timestamp, not an execution generation.
    pub observed_at_ms: u64,
}

/// Result of explicit relationship maintenance; canonical parent checkpoint is authoritative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChildReconciliation {
    /// Parent whose canonical relationship set was reconciled.
    pub parent_id: SessionId,
    /// Verified direct children observed by maintenance.
    pub verified_children: usize,
}
