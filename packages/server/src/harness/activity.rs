//! Daemon-local view of live native work, derived only from committed canonical evidence.
//!
//! Idle shutdown must never kill an active native turn or unsettled background work. The
//! tracker is advanced after an observation page has been committed, so it never ends work ahead
//! of canonical storage; a submission counts from just before it is sent. It is conservative:
//! unknown or overflowing evidence keeps a session busy, and only these make it idle again:
//!
//! * the end of every submission, turn and background task, by explicit native evidence;
//! * settlement;
//! * the native side's own idle marker, for what only a turn could still end: a continuation
//!   that never got a turn, and settlement that is never verified. It ends no background task,
//!   and canonical records keep a continuation unresolved. It ends a submission only where that
//!   may have no end that can be observed: when it is uncertain that the native agent got it, or
//!   when evidence was lost since;
//! * an acknowledged close, or a native connection reported as ended.
//!
//! A task that ends while the native side is idle usually makes the agent begin a turn, but
//! nothing says so when it does not. The session counts as busy for [`TURN_FOLLOWS_WITHIN`]
//! after it, so that it is not released just before that turn.
//!
//! It grants no authority and dispatches nothing.

use bcode_harness_models::{
    HarnessActivity, HarnessApprovalInput, HarnessAttemptIdentity, HarnessCapabilities,
    HarnessCompleteness, HarnessConnectivity, HarnessExecutionEvent, HarnessExecutionStatus,
    HarnessInteraction, HarnessInteractionKind, HarnessObservation, HarnessObservationKind,
    HarnessSupportLevel,
};
use bcode_session_models::external_harness::HostApprovalDecision;
use bcode_session_models::{SessionActivityState, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Background identities tracked per session before the session is pinned busy.
const MAX_BACKGROUND_WORK: usize = 256;

/// How long the turn that a background task causes is waited for when the task ends while the
/// native side is idle. Claude Code marks it as running within the same moment; the rest is for a
/// slow computer.
const TURN_FOLLOWS_WITHIN: Duration = Duration::from_secs(10);

/// Unanswered requests per session that keep their whole input. Every request is tracked, because
/// the user can only answer what is listed; later ones keep the shortened preview.
const MAX_WHOLE_INPUTS: usize = 64;

/// Unsettled background work a session's evidence names.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BackgroundWork {
    live: BTreeSet<String>,
    /// More work was reported than is tracked; only settlement or close clears it.
    saturated: bool,
}

impl BackgroundWork {
    fn is_live(&self) -> bool {
        self.saturated || !self.live.is_empty()
    }

    /// Whether this ends work that was live.
    fn observe(&mut self, work_id: &str, ended: bool) -> bool {
        if ended {
            return self.live.remove(work_id);
        }
        if self.live.len() < MAX_BACKGROUND_WORK {
            self.live.insert(work_id.to_owned());
        } else {
            self.saturated = true;
        }
        false
    }
}

/// What one committed observation page says about the requests and work of its session.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativePage<'a> {
    pub observations: &'a [HarnessObservation],
    /// The whole inputs of approvals whose preview is shortened.
    pub approval_inputs: &'a [HarnessApprovalInput],
    /// The host's decisions about the approvals in the page.
    pub decisions: &'a [HostApprovalDecision],
    /// Evidence that belongs to the page was lost.
    pub gap: bool,
}

/// Who a native request without a known answer waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestState {
    /// The user.
    Waiting,
    /// Nobody: the host decided it and delivers that answer.
    Decided,
    /// Nobody: somebody has reserved the right to answer it.
    Answering,
    /// Nobody: its one answer is being recorded and sent. What becomes of it is not known yet.
    Delivering,
    /// An answer was recorded but did not reach the native agent for certain. A request takes one
    /// answer, so nobody can give another.
    Lost,
}

/// A native request without a known answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    /// The request, with the whole input in place of a shortened preview.
    interaction: Arc<HarnessInteraction>,
    whole_input: bool,
    state: RequestState,
}

impl Request {
    const fn waits(&self) -> bool {
        matches!(self.state, RequestState::Waiting)
    }
}

/// What is known about the native side's own turns.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum NativeTurn {
    /// No turn is known to run, but the native side did not say that it is idle.
    #[default]
    Unknown,
    /// A turn runs, for a submission or because the native agent began one by itself.
    Running,
    /// The native side said that it is idle, and nothing began since.
    Idle,
}

/// A submission of the host without an end of its own.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Submission {
    /// The native turn that took it, where the adapter names it.
    turn: Option<String>,
    /// It may have no end that can be observed.
    doubtful: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SessionActivity {
    submissions: BTreeMap<String, Submission>,
    turn: NativeTurn,
    awaiting_settlement: bool,
    background: BackgroundWork,
    /// Turns that the native agent owes its background work. While it is idle they are not live.
    continuations: BackgroundWork,
    /// Until when a turn may follow a task that ended while the native side was idle.
    turn_follows_until: Option<Instant>,
    /// What the native agent asked somebody and got no answer to yet, by request.
    requests: BTreeMap<String, Request>,
    /// The native process is gone: nothing runs, and nothing can take input until the
    /// conversation is resumed.
    disconnected: bool,
}

impl SessionActivity {
    const fn idle(&self) -> bool {
        matches!(self.turn, NativeTurn::Idle)
    }

    fn foreground(&self) -> bool {
        self.turn == NativeTurn::Running || !self.submissions.is_empty()
    }

    fn busy(&self, now: Instant) -> bool {
        self.foreground()
            || self.awaiting_settlement
            || self.background.is_live()
            || (!self.idle() && self.continuations.is_live())
            || self.turn_follows_until.is_some_and(|until| now < until)
    }

    /// The native side began something, or is about to.
    const fn begins(&mut self) {
        if self.idle() {
            self.turn = NativeTurn::Unknown;
        }
        self.turn_follows_until = None;
    }

    /// The native side says that no turn runs and none is due.
    fn rests(&mut self) {
        self.turn = NativeTurn::Idle;
        self.turn_follows_until = None;
        self.continuations = BackgroundWork::default();
        self.submissions
            .retain(|_, submission| !submission.doubtful);
        // A marker from before a submission says nothing about the turn that it gets.
        if self.submissions.is_empty() {
            self.awaiting_settlement = false;
        }
    }

    /// A background task ended or owes a turn. An idle native side begins it at once or never.
    fn turn_may_follow(&mut self, now: Instant) {
        if self.idle() {
            self.turn_follows_until = Some(now + TURN_FOLLOWS_WITHIN);
        }
    }

    /// No turn runs any more. That alone does not make the native side idle.
    const fn no_turn(&mut self) {
        if matches!(self.turn, NativeTurn::Running) {
            self.turn = NativeTurn::Unknown;
        }
    }

    /// A native turn ended, and with it the submissions that `ended` names. The native agent can
    /// end a turn of its own while a submission still waits for one.
    fn turn_ended(
        &mut self,
        settlement_supported: bool,
        ended: impl Fn(&str, Option<&str>) -> bool,
    ) {
        // The idle marker can come just before the result.
        self.awaiting_settlement |= settlement_supported && self.foreground() && !self.idle();
        self.no_turn();
        self.submissions
            .retain(|id, submission| !ended(id, submission.turn.as_deref()));
    }

    /// Evidence was lost, and the end of a submission can be part of it.
    fn evidence_lost(&mut self) {
        for submission in self.submissions.values_mut() {
            submission.doubtful = true;
        }
    }

    fn settle(&mut self) {
        self.no_turn();
        *self = Self {
            disconnected: self.disconnected,
            turn: self.turn,
            ..Self::default()
        };
    }

    /// What a session list says about this work.
    fn states(&self, now: Instant) -> Vec<SessionActivityState> {
        let mut states = Vec::new();
        if self.busy(now) {
            states.push(SessionActivityState::Running);
        }
        let waits_for = |approval| {
            self.requests.values().any(|request| {
                request.waits()
                    && (request.interaction.kind == HarnessInteractionKind::Approval) == approval
            })
        };
        if waits_for(true) {
            states.push(SessionActivityState::PermissionWait);
        }
        if waits_for(false) {
            states.push(SessionActivityState::InputWait);
        }
        states
    }

    fn observe(
        &mut self,
        observation: &HarnessObservation,
        settlement_supported: bool,
        now: Instant,
    ) {
        if observation.completeness == HarnessCompleteness::Gap {
            self.evidence_lost();
        }
        match &observation.kind {
            HarnessObservationKind::Interaction { interaction } => {
                // A request that is observed again keeps what is known about its answer.
                self.requests
                    .entry(interaction.request_id.clone())
                    .or_insert_with(|| Request {
                        interaction: Arc::new(interaction.clone()),
                        whole_input: false,
                        state: RequestState::Waiting,
                    });
            }
            HarnessObservationKind::InteractionWithdrawn { request_id } => {
                self.requests.remove(request_id);
            }
            HarnessObservationKind::SubmissionAccepted {
                submission_id,
                native_turn_id,
                ..
            } => {
                if let Some(submission) = self.submissions.get_mut(submission_id) {
                    submission.turn = Some(native_turn_id.clone());
                }
            }
            HarnessObservationKind::Result { .. } => {
                self.turn_ended(settlement_supported, |_, _| false);
            }
            HarnessObservationKind::SubmissionResultObserved { submission_id, .. }
            | HarnessObservationKind::Execution {
                event:
                    HarnessExecutionEvent::SubmissionTerminal {
                        attempt: HarnessAttemptIdentity { submission_id, .. },
                        ..
                    },
            } => self.turn_ended(settlement_supported, |submission, _| {
                submission == submission_id
            }),
            HarnessObservationKind::NativeTurnTerminal { native_turn_id, .. } => {
                self.turn_ended(settlement_supported, |_, turn| {
                    turn == Some(native_turn_id.as_str())
                });
            }
            HarnessObservationKind::Settlement { .. } => self.settle(),
            HarnessObservationKind::Status { status } => match status.activity {
                HarnessActivity::Running => {
                    self.begins();
                    self.turn = NativeTurn::Running;
                }
                HarnessActivity::Idle => self.rests(),
                HarnessActivity::Settled => self.settle(),
                HarnessActivity::Interrupted | HarnessActivity::Unknown => {}
            },
            HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::BackgroundWork { work_id, state, .. },
            } => {
                if self.background.observe(work_id, state.is_terminal()) {
                    self.turn_may_follow(now);
                }
            }
            HarnessObservationKind::Execution {
                event:
                    HarnessExecutionEvent::Continuation {
                        continuation_id,
                        state,
                        ..
                    },
            } => {
                if state.is_terminal() {
                    // Its turn is what ended.
                    if self.continuations.observe(continuation_id, true) {
                        self.no_turn();
                    }
                } else {
                    self.continuations.observe(continuation_id, false);
                    self.turn_may_follow(now);
                }
            }
            _ => {}
        }
    }
}

/// Whether `observation` tells that a native turn began, ended or went on, or that a request which
/// can keep input out does not wait any more. What a running turn writes and does tells nothing
/// about its end.
const fn tells_of_a_turn(observation: &HarnessObservation) -> bool {
    match &observation.kind {
        HarnessObservationKind::Result { .. }
        | HarnessObservationKind::SubmissionResultObserved { .. }
        | HarnessObservationKind::NativeTurnTerminal { .. }
        | HarnessObservationKind::Settlement { .. }
        | HarnessObservationKind::Status { .. }
        | HarnessObservationKind::InteractionWithdrawn { .. }
        | HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal { .. },
        } => true,
        HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::Continuation { state, .. },
        } => state.is_terminal(),
        _ => false,
    }
}

/// Live native work per managed session, advanced only after canonical commits.
#[derive(Debug, Default)]
pub struct NativeActivity {
    sessions: Mutex<BTreeMap<SessionId, SessionActivity>>,
    /// See [`Self::turn_evidence`]. One number per native session this daemon ran.
    turn_evidence: Mutex<BTreeMap<SessionId, u64>>,
}

impl NativeActivity {
    /// Empty tracker: no live native work is known.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sessions: Mutex::new(BTreeMap::new()),
            turn_evidence: Mutex::new(BTreeMap::new()),
        }
    }

    /// How often there was new evidence about the turns of `session`, about its connection, or
    /// that a request of it does not wait any more.
    pub fn turn_evidence(&self, session: SessionId) -> u64 {
        self.turn_evidence
            .lock()
            .map_or(0, |evidence| evidence.get(&session).copied().unwrap_or(0))
    }

    fn new_turn_evidence(&self, session: SessionId) {
        if let Ok(mut evidence) = self.turn_evidence.lock() {
            *evidence.entry(session).or_default() += 1;
        }
    }

    fn update(&self, session: SessionId, apply: impl FnOnce(&mut SessionActivity)) {
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        // A session at rest is not retained unless its native side told of it, so the map is
        // bounded by the sessions whose transport is not released yet.
        let entry = sessions.entry(session).or_default();
        apply(entry);
        if *entry == SessionActivity::default() {
            sessions.remove(&session);
        }
    }

    /// The host is about to send `submission_id`, which is live from now on: its end can be
    /// observed before the receipt is. Dropping the guard without [`Submitting::sent`] says that
    /// the native agent does not have it.
    pub fn submitting(&self, session: SessionId, submission_id: &str) -> Submitting<'_> {
        let mut before = SessionActivity::default();
        let mut during = SessionActivity::default();
        let evidence = self.turn_evidence(session);
        self.update(session, |activity| {
            before = activity.clone();
            activity.begins();
            activity
                .submissions
                .insert(submission_id.to_owned(), Submission::default());
            during = activity.clone();
        });
        Submitting {
            activity: self,
            session,
            submission_id: submission_id.to_owned(),
            before,
            during,
            evidence,
            sent: false,
        }
    }

    /// Advance from one committed observation page and the native status it reports. Returns when
    /// the session comes to rest without further evidence, if the page began such a wait.
    pub fn observed(
        &self,
        session: SessionId,
        capabilities: &HarnessCapabilities,
        page: NativePage<'_>,
        status: &HarnessExecutionStatus,
    ) -> Option<Instant> {
        let settlement_supported =
            capabilities.authoritative_settlement.support == HarnessSupportLevel::Supported;
        let now = Instant::now();
        let mut new_evidence = page.observations.iter().any(tells_of_a_turn);
        let mut turn_awaited_until = None;
        self.update(session, |activity| {
            let was_disconnected = activity.disconnected;
            let was_awaited_until = activity.turn_follows_until;
            for observation in page.observations {
                activity.observe(observation, settlement_supported, now);
            }
            // After its observations, of which the lost ones are the later ones.
            if page.gap {
                activity.evidence_lost();
            }
            let mut whole_inputs = activity
                .requests
                .values()
                .filter(|request| request.whole_input)
                .count();
            for input in page.approval_inputs {
                if whole_inputs < MAX_WHOLE_INPUTS
                    && let Some(request) = activity.requests.get_mut(&input.request_id)
                {
                    Arc::make_mut(&mut request.interaction).input_preview =
                        Some(input.input_json.clone());
                    request.whole_input = true;
                    whole_inputs += 1;
                }
            }
            for decision in page.decisions {
                if let Some(request) = activity.requests.get_mut(&decision.request_id)
                    && request.waits()
                {
                    request.state = RequestState::Decided;
                }
            }
            match status.connectivity {
                // No turn or background work outlives its native connection, and no further
                // evidence can arrive to end them.
                HarnessConnectivity::Disconnected => {
                    activity.settle();
                    activity.turn = NativeTurn::Unknown;
                    activity.disconnected = true;
                }
                HarnessConnectivity::Connected => activity.disconnected = false,
                HarnessConnectivity::Unknown => {}
            }
            new_evidence |= activity.disconnected != was_disconnected;
            turn_awaited_until = activity
                .turn_follows_until
                .filter(|until| was_awaited_until != Some(*until));
            // Within the update, so that whoever sees the new number also sees what it stands for.
            if new_evidence {
                self.new_turn_evidence(session);
            }
        });
        turn_awaited_until
    }

    /// Somebody answered `request_id`.
    pub fn answered(&self, session: SessionId, request_id: &str) {
        self.update(session, |activity| {
            activity.requests.remove(request_id);
            self.new_turn_evidence(session);
        });
    }

    /// The host's decision for `request_id` was never sent, so the user answers.
    pub fn undelivered(&self, session: SessionId, request_id: &str) {
        self.change(session, request_id, |state| {
            (state == RequestState::Decided).then_some(RequestState::Waiting)
        });
    }

    /// An answer to `request_id` was recorded but did not reach the native agent for certain.
    pub fn lost(&self, session: SessionId, request_id: &str) {
        self.change(session, request_id, |_| Some(RequestState::Lost));
    }

    /// An answer to `request_id` found another one recorded. That one is lost, unless it is still
    /// being delivered: then its delivery says what became of it.
    pub fn consumed(&self, session: SessionId, request_id: &str) {
        self.change(session, request_id, |state| {
            (state != RequestState::Delivering).then_some(RequestState::Lost)
        });
    }

    /// An answer to `request_id` is recorded and sent while the guard is held. Dropping it without
    /// [`Self::answered`] or [`Self::lost`] leaves the request as it was. `None` when the request
    /// takes no answer, or another one is being delivered.
    pub fn deliver(&self, session: SessionId, request_id: &str) -> Option<Delivery<'_>> {
        let mut before = None;
        self.change(session, request_id, |state| {
            if matches!(state, RequestState::Delivering | RequestState::Lost) {
                return None;
            }
            before = Some(state);
            Some(RequestState::Delivering)
        });
        before.map(|before| Delivery {
            activity: self,
            session,
            request_id: request_id.to_owned(),
            before,
        })
    }

    /// Reserve `request_id` for one answer. While the reservation is held nobody else is offered
    /// the request; dropping it offers an unanswered one again. `None` when it does not wait.
    pub fn reserve(&self, session: SessionId, request_id: &str) -> Option<Reservation<'_>> {
        self.change(session, request_id, |state| {
            (state == RequestState::Waiting).then_some(RequestState::Answering)
        })
        .then(|| Reservation {
            activity: self,
            session,
            request_id: request_id.to_owned(),
        })
    }

    /// Move a tracked request to the state `next` gives; whether it moved.
    fn change(
        &self,
        session: SessionId,
        request_id: &str,
        next: impl FnOnce(RequestState) -> Option<RequestState>,
    ) -> bool {
        let mut changed = false;
        self.update(session, |activity| {
            if let Some(request) = activity.requests.get_mut(request_id)
                && let Some(state) = next(request.state)
            {
                request.state = state;
                changed = true;
            }
        });
        changed
    }

    /// The requests of `session` whose answer was lost.
    #[must_use]
    pub fn lost_answers(&self, session: SessionId) -> Vec<Arc<HarnessInteraction>> {
        self.sessions.lock().map_or_else(
            |_| Vec::new(),
            |sessions| {
                sessions
                    .get(&session)
                    .into_iter()
                    .flat_map(|activity| activity.requests.values())
                    .filter(|request| request.state == RequestState::Lost)
                    .map(|request| Arc::clone(&request.interaction))
                    .collect()
            },
        )
    }

    /// Every request that waits for the user's answer, by session, with its whole input where
    /// the adapter gave one.
    #[must_use]
    pub fn requests(&self) -> Vec<(SessionId, Arc<HarnessInteraction>)> {
        self.sessions.lock().map_or_else(
            |_| Vec::new(),
            |sessions| {
                sessions
                    .iter()
                    .flat_map(|(session, activity)| {
                        activity
                            .requests
                            .values()
                            .filter(|request| request.waits())
                            .map(|request| (*session, Arc::clone(&request.interaction)))
                    })
                    .collect()
            },
        )
    }

    /// What `session` does by its committed evidence: it runs, or waits for an answer. Empty
    /// for a session at rest.
    #[must_use]
    pub fn states(&self, session: SessionId) -> Vec<SessionActivityState> {
        self.sessions.lock().map_or_else(
            |_| Vec::new(),
            |sessions| {
                sessions
                    .get(&session)
                    .map_or_default(|activity| activity.states(Instant::now()))
            },
        )
    }

    /// An acknowledged close released the native transport; no live work remains attached.
    pub fn closed(&self, session: SessionId) {
        self.update(session, |activity| *activity = SessionActivity::default());
        self.new_turn_evidence(session);
    }

    /// Whether new input for `session` must wait: a native foreground turn is running, or the
    /// native process is gone and the conversation not yet resumed. A poisoned tracker cannot
    /// prove either ended.
    pub fn holds_input(&self, session: SessionId) -> bool {
        self.sessions.lock().map_or(true, |sessions| {
            sessions
                .get(&session)
                .is_some_and(|activity| activity.foreground() || activity.disconnected)
        })
    }

    /// Whether `session` has live native work by its committed evidence. A poisoned tracker
    /// cannot prove idleness.
    #[must_use]
    pub fn busy(&self, session: SessionId) -> bool {
        self.sessions.lock().map_or(true, |sessions| {
            sessions
                .get(&session)
                .is_some_and(|activity| activity.busy(Instant::now()))
        })
    }

    /// Number of managed sessions with live foreground or unsettled background work.
    #[must_use]
    pub fn busy_sessions(&self) -> usize {
        // A poisoned tracker cannot prove idleness.
        self.sessions.lock().map_or(1, |sessions| {
            let now = Instant::now();
            sessions
                .values()
                .filter(|activity| activity.busy(now))
                .count()
        })
    }

    /// The sessions that [`Self::busy_sessions`] counts; none are known of a poisoned tracker.
    #[must_use]
    pub fn busy_session_ids(&self) -> Vec<SessionId> {
        self.sessions.lock().map_or_else(
            |_| Vec::new(),
            |sessions| {
                let now = Instant::now();
                sessions
                    .iter()
                    .filter(|(_, activity)| activity.busy(now))
                    .map(|(session, _)| *session)
                    .collect()
            },
        )
    }
}

/// A submission that is being sent, see [`NativeActivity::submitting`].
pub struct Submitting<'a> {
    activity: &'a NativeActivity,
    session: SessionId,
    submission_id: String,
    /// What the session did before this submission, and with it.
    before: SessionActivity,
    during: SessionActivity,
    /// The turn evidence from before this submission.
    evidence: u64,
    sent: bool,
}

impl Submitting<'_> {
    /// Its receipt is committed. `uncertain` says that the native agent may not have it, so that
    /// no end of it may ever be observed.
    pub fn sent(mut self, uncertain: bool) {
        self.sent = true;
        if uncertain {
            self.activity.update(self.session, |activity| {
                if let Some(submission) = activity.submissions.get_mut(&self.submission_id) {
                    submission.doubtful = true;
                }
            });
        }
    }

    /// The native agent definitely refused it, and not because it is at work: it does what it did
    /// before, unless something else was observed meanwhile.
    pub fn refused(self) {
        self.activity.update(self.session, |activity| {
            if self.activity.turn_evidence(self.session) == self.evidence
                && *activity == self.during
            {
                activity.clone_from(&self.before);
            }
        });
    }
}

impl Drop for Submitting<'_> {
    fn drop(&mut self) {
        if !self.sent {
            self.activity.update(self.session, |activity| {
                activity.submissions.remove(&self.submission_id);
            });
        }
    }
}

/// The right to give a request its one answer, see [`NativeActivity::reserve`].
pub struct Reservation<'a> {
    activity: &'a NativeActivity,
    session: SessionId,
    request_id: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.activity
            .change(self.session, &self.request_id, |state| {
                (state == RequestState::Answering).then_some(RequestState::Waiting)
            });
    }
}

/// A running delivery of a request's one answer, see [`NativeActivity::deliver`].
pub struct Delivery<'a> {
    activity: &'a NativeActivity,
    session: SessionId,
    request_id: String,
    before: RequestState,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        self.activity
            .change(self.session, &self.request_id, |state| {
                (state == RequestState::Delivering).then_some(self.before)
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{
        HarnessAttention, HarnessContinuation, HarnessTerminalDisposition, HarnessWorkState,
    };

    /// A page without approval inputs or decisions.
    fn page(observations: &[HarnessObservation]) -> NativePage<'_> {
        NativePage {
            observations,
            ..NativePage::default()
        }
    }

    fn observation(kind: HarnessObservationKind) -> HarnessObservation {
        HarnessObservation {
            observation_id: "observation".into(),
            session_id: "session".into(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind,
        }
    }

    const fn status(connectivity: HarnessConnectivity) -> HarnessExecutionStatus {
        HarnessExecutionStatus {
            connectivity,
            activity: HarnessActivity::Unknown,
            attention: HarnessAttention::Unknown,
            continuation: HarnessContinuation::Unknown,
            completeness: HarnessCompleteness::Partial,
        }
    }

    fn capabilities(settlement: HarnessSupportLevel) -> HarnessCapabilities {
        let capability = |support| bcode_harness_models::HarnessCapability {
            support,
            constraints: Vec::new(),
        };
        HarnessCapabilities {
            resume: capability(HarnessSupportLevel::Unsupported),
            steering: capability(HarnessSupportLevel::Unsupported),
            approval: capability(HarnessSupportLevel::Unsupported),
            questions: capability(HarnessSupportLevel::Unsupported),
            assistance: capability(HarnessSupportLevel::Unsupported),
            interrupt: capability(HarnessSupportLevel::Unsupported),
            authoritative_settlement: capability(settlement),
            background_continuation: capability(HarnessSupportLevel::Unsupported),
            authentication: capability(HarnessSupportLevel::Unsupported),
            model_switch: capability(HarnessSupportLevel::Unsupported),
            permission_mode: capability(HarnessSupportLevel::Unsupported),
        }
    }

    fn background(state: HarnessWorkState) -> HarnessObservation {
        observation(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::BackgroundWork {
                work_id: "task".into(),
                native_task_id: None,
                origin: None,
                parent_work_id: None,
                work_kind: bcode_harness_models::HarnessWorkKind::Command,
                label: "task".into(),
                state,
                notification: bcode_harness_models::HarnessNotificationState::Unknown,
            },
        })
    }

    fn result() -> HarnessObservation {
        observation(HarnessObservationKind::Result {
            text: "done".into(),
        })
    }

    /// The end that the adapters tell of a submission.
    fn terminal(submission_id: &str) -> HarnessObservation {
        observation(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                attempt: HarnessAttemptIdentity {
                    submission_id: submission_id.into(),
                    attempt_id: "attempt".into(),
                },
                native_turn_id: None,
                native_frame_id: None,
                disposition: HarnessTerminalDisposition::Completed,
                output: None,
            },
        })
    }

    #[test]
    fn another_turn_that_ends_leaves_a_submission_running() {
        for support in [
            HarnessSupportLevel::Supported,
            HarnessSupportLevel::Constrained,
        ] {
            let activity = NativeActivity::default();
            let session = SessionId::new();
            let caps = capabilities(support);
            let connected = status(HarnessConnectivity::Connected);
            // The agent began a turn by itself just before it got the message.
            activity.submitting(session, "message").sent(false);
            activity.observed(session, &caps, page(&[result()]), &connected);
            assert!(activity.holds_input(session), "{support:?}");
            assert!(activity.busy(session), "{support:?}");
            activity.observed(
                session,
                &caps,
                page(&[result(), terminal("other")]),
                &connected,
            );
            assert!(activity.holds_input(session), "{support:?}");
            activity.observed(session, &caps, page(&[terminal("message")]), &connected);
            assert!(!activity.holds_input(session), "{support:?}");
        }
    }

    #[test]
    fn a_native_turn_ends_the_submissions_that_it_took() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        let connected = status(HarnessConnectivity::Connected);
        let ends = |turn: &str| {
            observation(HarnessObservationKind::NativeTurnTerminal {
                native_turn_id: turn.into(),
                disposition: HarnessTerminalDisposition::Interrupted,
            })
        };
        for submission in ["first", "steering"] {
            activity.submitting(session, submission).sent(false);
            let accepted = observation(HarnessObservationKind::SubmissionAccepted {
                submission_id: submission.into(),
                attempt_id: "attempt".into(),
                native_turn_id: "turn".into(),
            });
            activity.observed(session, &caps, page(&[accepted]), &connected);
        }
        activity.observed(session, &caps, page(&[ends("another")]), &connected);
        assert!(activity.holds_input(session));
        activity.observed(session, &caps, page(&[ends("turn")]), &connected);
        assert!(!activity.busy(session));
    }

    fn native(activity: HarnessActivity) -> HarnessObservation {
        observation(HarnessObservationKind::Status {
            status: HarnessExecutionStatus {
                activity,
                ..status(HarnessConnectivity::Connected)
            },
        })
    }

    /// A turn that the end of background work `id` calls for.
    fn owed(id: &str, state: HarnessWorkState) -> HarnessObservation {
        observation(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::Continuation {
                continuation_id: id.into(),
                origin: None,
                source_work_id: None,
                native_turn_id: None,
                state,
                output: None,
            },
        })
    }

    /// Advance `activity` by `observations` that arrive at `now`.
    fn observe_at(
        activity: &mut SessionActivity,
        observations: &[HarnessObservation],
        settlement_supported: bool,
        now: Instant,
    ) {
        for observation in observations {
            activity.observe(observation, settlement_supported, now);
        }
    }

    #[test]
    fn an_idle_agent_owes_no_turn_but_its_background_work_goes_on() {
        use HarnessWorkState::{Completed, Pending, Running};
        for settlement_supported in [false, true] {
            let now = Instant::now();
            let mut activity = SessionActivity::default();
            // One task ends within the turn, so no turn of its own ever follows. Another runs on.
            activity
                .submissions
                .insert("message".into(), Submission::default());
            let turn = [
                native(HarnessActivity::Running),
                background(Running),
                owed("task-within-the-turn", Pending),
                result(),
                terminal("message"),
            ];
            observe_at(&mut activity, &turn, settlement_supported, now);
            assert!(!activity.foreground());
            assert!(activity.continuations.is_live());
            observe_at(
                &mut activity,
                &[native(HarnessActivity::Idle)],
                settlement_supported,
                now,
            );
            assert!(activity.busy(now), "a background command still runs");
            observe_at(
                &mut activity,
                &[background(Completed)],
                settlement_supported,
                now,
            );
            assert!(activity.busy(now), "its turn may begin in this moment");
            assert!(!activity.foreground(), "but a message can be sent");
            assert!(!activity.busy(now + TURN_FOLLOWS_WITHIN));
        }
    }

    #[test]
    fn turns_that_follow_each_other_without_an_idle_marker_are_one_piece_of_work() {
        use HarnessWorkState::{Completed, Pending};
        let now = Instant::now();
        let later = now + TURN_FOLLOWS_WITHIN;
        let mut activity = SessionActivity::default();
        observe_at(&mut activity, &[native(HarnessActivity::Idle)], false, now);
        // Two tasks end together, and each gets a turn. The order is that of Claude Code 2.1.358.
        let first = [
            owed("one", Pending),
            native(HarnessActivity::Running),
            owed("two", Pending),
            owed("one", Completed),
            result(),
        ];
        observe_at(&mut activity, &first, false, now);
        assert!(!activity.foreground());
        assert!(activity.busy(later), "the second turn is still owed");
        let second = [owed("two", Completed), result()];
        observe_at(&mut activity, &second, false, now);
        observe_at(&mut activity, &[native(HarnessActivity::Idle)], false, now);
        assert!(!activity.busy(now));
    }

    #[test]
    fn a_turn_that_fails_without_a_result_ends_with_what_it_was_owed() {
        let now = Instant::now();
        let mut activity = SessionActivity::default();
        let turn = [
            owed("task", HarnessWorkState::Pending),
            native(HarnessActivity::Running),
        ];
        observe_at(&mut activity, &turn, false, now);
        assert!(activity.foreground());
        observe_at(
            &mut activity,
            &[owed("task", HarnessWorkState::Failed)],
            false,
            now,
        );
        assert!(!activity.busy(now));
    }

    #[test]
    fn an_idle_marker_ends_no_submission_and_awaits_no_settlement() {
        let now = Instant::now();
        let mut activity = SessionActivity::default();
        activity
            .submissions
            .insert("message".into(), Submission::default());
        // From before the submission, or just before its result.
        observe_at(&mut activity, &[native(HarnessActivity::Idle)], true, now);
        assert!(activity.foreground());
        observe_at(&mut activity, &[terminal("message")], true, now);
        assert!(!activity.busy(now));
    }

    #[test]
    fn an_idle_agent_ends_a_submission_whose_end_may_never_be_observed() {
        let activity = NativeActivity::default();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        let connected = status(HarnessConnectivity::Connected);
        let idle = [native(HarnessActivity::Idle)];
        let lost = HarnessObservation {
            completeness: HarnessCompleteness::Gap,
            ..result()
        };
        // It may not have arrived, or evidence was lost, by an observation or by its page.
        for (uncertain, lost, gap) in [
            (true, Vec::new(), false),
            (false, vec![lost], false),
            (false, Vec::new(), true),
        ] {
            let session = SessionId::new();
            activity.submitting(session, "message").sent(uncertain);
            let lossy = NativePage { gap, ..page(&lost) };
            activity.observed(session, &caps, lossy, &connected);
            assert!(activity.holds_input(session), "it may be at work");
            activity.observed(session, &caps, page(&idle), &connected);
            assert!(!activity.holds_input(session));
            assert!(!activity.busy(session));
        }
    }

    #[test]
    fn a_refused_submission_leaves_an_agent_at_rest_as_it_was() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        let connected = status(HarnessConnectivity::Connected);
        let rest = [
            native(HarnessActivity::Idle),
            owed("never", HarnessWorkState::Pending),
        ];
        let until = activity.observed(session, &caps, page(&rest), &connected);
        assert!(until.is_some_and(|until| until > Instant::now()));
        let state = || activity.sessions.lock().unwrap()[&session].clone();
        let at_rest = state();
        activity.submitting(session, "refused").refused();
        assert_eq!(state(), at_rest);
        // What is observed meanwhile stands, also when it leaves no trace of itself.
        let submission = activity.submitting(session, "refused");
        let turn = [native(HarnessActivity::Running), result()];
        activity.observed(session, &caps, page(&turn), &connected);
        submission.refused();
        assert_ne!(state(), at_rest);
        assert!(!activity.holds_input(session));
    }

    #[test]
    fn a_submission_counts_from_before_it_is_sent_unless_the_agent_did_not_get_it() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        let sending = activity.submitting(session, "refused");
        assert!(activity.holds_input(session));
        drop(sending);
        assert!(!activity.holds_input(session));
        // An agent that is done before its receipt is recorded is done.
        let sending = activity.submitting(session, "fast");
        activity.observed(
            session,
            &caps,
            page(&[terminal("fast")]),
            &status(HarnessConnectivity::Connected),
        );
        sending.sent(false);
        assert!(!activity.busy(session));
    }

    #[test]
    fn a_request_outlives_every_turn_until_it_is_answered_or_withdrawn() {
        for support in [
            HarnessSupportLevel::Supported,
            HarnessSupportLevel::Constrained,
        ] {
            let activity = NativeActivity::default();
            let session = SessionId::new();
            let caps = capabilities(support);
            let connected = status(HarnessConnectivity::Connected);
            // A sub-agent asks while the agent itself goes on with its messages.
            let asked = asks("sub-agent", HarnessInteractionKind::Approval);
            activity.submitting(session, "message").sent(false);
            activity.observed(
                session,
                &caps,
                page(&[asked, result(), terminal("message")]),
                &connected,
            );
            assert_eq!(activity.requests().len(), 1, "{support:?}");
            let withdrawn = observation(HarnessObservationKind::InteractionWithdrawn {
                request_id: "sub-agent".into(),
            });
            activity.observed(session, &caps, page(&[withdrawn]), &connected);
            assert!(activity.requests().is_empty(), "{support:?}");
        }
    }

    #[test]
    fn foreground_turn_holds_new_input_until_its_result_arrives() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let other = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        assert!(!activity.holds_input(session));
        activity.submitting(session, "message").sent(false);
        assert!(activity.holds_input(session));
        assert!(!activity.holds_input(other));
        activity.observed(
            session,
            &caps,
            page(&[result(), terminal("message")]),
            &status(HarnessConnectivity::Connected),
        );
        // Awaiting settlement or background work does not hold the next message.
        assert!(!activity.holds_input(session));
        assert_eq!(activity.busy_sessions(), 1);
    }

    #[test]
    fn foreground_result_ends_turn_without_authoritative_settlement() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        activity.submitting(session, "message").sent(false);
        assert_eq!(activity.busy_sessions(), 1);
        activity.observed(
            session,
            &caps,
            page(&[observation(HarnessObservationKind::Text {
                text: "partial".into(),
                segment_id: None,
            })]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(
            activity.busy_sessions(),
            1,
            "display text is not completion"
        );
        activity.observed(
            session,
            &caps,
            page(&[result(), terminal("message")]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.busy_sessions(), 0);
    }

    #[test]
    fn background_work_and_supported_settlement_keep_session_busy_until_settled() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        activity.submitting(session, "message").sent(false);
        activity.observed(
            session,
            &caps,
            page(&[
                background(HarnessWorkState::Running),
                observation(HarnessObservationKind::Result {
                    text: "done".into(),
                }),
            ]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.busy_sessions(), 1, "background work is unsettled");
        activity.observed(
            session,
            &caps,
            page(&[background(HarnessWorkState::Completed)]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.busy_sessions(), 1, "settlement is still awaited");
        activity.observed(
            session,
            &caps,
            page(&[observation(HarnessObservationKind::Settlement {
                native_turn_id: "turn".into(),
            })]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.busy_sessions(), 0);
    }

    fn asks(request_id: &str, kind: HarnessInteractionKind) -> HarnessObservation {
        observation(HarnessObservationKind::Interaction {
            interaction: bcode_harness_models::HarnessInteraction {
                request_id: request_id.into(),
                session_id: "session".into(),
                generation: 1,
                kind,
                prompt: "May I?".into(),
                scope: String::new(),
                choices: Vec::new(),
                tool_name: None,
                input_preview: None,
            },
        })
    }

    #[test]
    fn a_session_waits_for_somebody_until_every_request_has_its_answer() {
        use SessionActivityState::{InputWait, PermissionWait, Running};
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        let connected = status(HarnessConnectivity::Connected);
        assert_eq!(activity.states(session), Vec::new(), "nothing yet");
        activity.submitting(session, "message").sent(false);
        assert_eq!(activity.states(session), [Running]);
        activity.observed(
            session,
            &caps,
            page(&[
                asks("command", HarnessInteractionKind::Approval),
                asks("which", HarnessInteractionKind::Question),
            ]),
            &connected,
        );
        assert_eq!(
            activity.states(session),
            [Running, PermissionWait, InputWait]
        );
        activity.answered(session, "command");
        assert_eq!(activity.states(session), [Running, InputWait]);
        activity.observed(
            session,
            &caps,
            page(&[observation(HarnessObservationKind::InteractionWithdrawn {
                request_id: "which".into(),
            })]),
            &connected,
        );
        assert_eq!(activity.states(session), [Running]);
        activity.observed(
            session,
            &caps,
            page(&[asks("late", HarnessInteractionKind::Question)]),
            &connected,
        );
        activity.observed(
            session,
            &caps,
            page(&[]),
            &status(HarnessConnectivity::Disconnected),
        );
        assert!(
            activity.states(session).is_empty(),
            "nobody can answer an agent that is gone"
        );
    }

    #[test]
    fn a_request_the_host_decided_waits_for_the_user_only_when_it_was_not_delivered() {
        use SessionActivityState::PermissionWait;
        let activity = NativeActivity::default();
        let session = SessionId::new();
        activity.observed(
            session,
            &capabilities(HarnessSupportLevel::Supported),
            NativePage {
                observations: &[asks("command", HarnessInteractionKind::Approval)],
                approval_inputs: &[HarnessApprovalInput {
                    request_id: "command".into(),
                    input_json: "whole input".into(),
                }],
                decisions: &[HostApprovalDecision {
                    request_id: "command".into(),
                    approved: true,
                    decided_by:
                        bcode_session_models::external_harness::HostApprovalAuthority::AgentPolicy,
                    reason: None,
                }],
                gap: false,
            },
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.states(session), Vec::new());
        assert_eq!(activity.requests(), Vec::new());
        activity.undelivered(session, "command");
        assert_eq!(activity.states(session), [PermissionWait]);
        let [(asking, request)] = activity.requests().try_into().unwrap();
        assert_eq!(asking, session);
        // What the user decides about is the whole input, not its shortened preview.
        assert_eq!(request.input_preview.as_deref(), Some("whole input"));
        activity.answered(session, "command");
        assert_eq!(activity.requests(), Vec::new());
    }

    #[test]
    fn a_request_takes_one_answer_at_a_time_and_none_after_a_lost_one() {
        use SessionActivityState::PermissionWait;
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        let connected = status(HarnessConnectivity::Connected);
        let asked = [asks("command", HarnessInteractionKind::Approval)];
        activity.observed(session, &caps, page(&asked), &connected);
        let answer = activity.reserve(session, "command").unwrap();
        assert!(activity.reserve(session, "command").is_none());
        assert_eq!(activity.requests(), Vec::new());
        // The answer was refused before it was recorded: the user can give another.
        drop(answer);
        assert_eq!(activity.states(session), [PermissionWait]);
        let answer = activity.reserve(session, "command").unwrap();
        activity.lost(session, "command");
        drop(answer);
        activity.undelivered(session, "command");
        activity.observed(session, &caps, page(&asked), &connected);
        assert_eq!(activity.requests(), Vec::new());
        assert_eq!(activity.states(session), Vec::new());
        assert_eq!(activity.lost_answers(session).len(), 1);
        let withdrawn = [observation(HarnessObservationKind::InteractionWithdrawn {
            request_id: "command".into(),
        })];
        activity.observed(session, &caps, page(&withdrawn), &connected);
        assert_eq!(activity.lost_answers(session), Vec::new());
    }

    #[test]
    fn a_running_delivery_decides_what_became_of_its_request() {
        use SessionActivityState::PermissionWait;
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        let connected = status(HarnessConnectivity::Connected);
        let asked = [asks("command", HarnessInteractionKind::Approval)];
        activity.observed(session, &caps, page(&asked), &connected);
        let reservation = activity.reserve(session, "command").unwrap();
        let delivery = activity.deliver(session, "command").unwrap();
        assert!(activity.deliver(session, "command").is_none());
        // Another answer found this one recorded, and does not know what becomes of it.
        activity.consumed(session, "command");
        assert_eq!(activity.lost_answers(session), Vec::new());
        assert_eq!(activity.requests(), Vec::new());
        // It failed before it was recorded: the user can give another.
        drop(delivery);
        drop(reservation);
        assert_eq!(activity.states(session), [PermissionWait]);
        // Nothing delivers the recorded answer any more.
        activity.consumed(session, "command");
        assert_eq!(activity.lost_answers(session).len(), 1);
    }

    #[test]
    fn every_request_is_listed_however_many_wait() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let ids: Vec<_> = (0..100).map(|index| format!("{index:03}")).collect();
        for id in &ids {
            activity.observed(
                session,
                &capabilities(HarnessSupportLevel::Supported),
                NativePage {
                    observations: &[asks(id, HarnessInteractionKind::Approval)],
                    approval_inputs: &[HarnessApprovalInput {
                        request_id: id.clone(),
                        input_json: "whole input".into(),
                    }],
                    decisions: &[],
                    gap: false,
                },
                &status(HarnessConnectivity::Connected),
            );
        }
        let requests = activity.requests();
        let listed: Vec<_> = requests
            .iter()
            .map(|(_, request)| request.request_id.clone())
            .collect();
        assert_eq!(listed, ids);
        // Only so many keep a whole input, which can be long.
        let whole = requests
            .iter()
            .filter(|(_, request)| request.input_preview.is_some())
            .count();
        assert_eq!(whole, MAX_WHOLE_INPUTS);
    }

    #[test]
    fn only_the_end_or_beginning_of_a_turn_is_evidence_about_turns() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Constrained);
        let observe = |kinds: Vec<HarnessObservationKind>, connectivity| {
            let before = activity.turn_evidence(session);
            let observations: Vec<_> = kinds.into_iter().map(observation).collect();
            activity.observed(session, &caps, page(&observations), &status(connectivity));
            activity.turn_evidence(session) > before
        };
        let connected = HarnessConnectivity::Connected;
        let text = || HarnessObservationKind::Text {
            text: "still at it".into(),
            segment_id: None,
        };
        assert!(!observe(vec![text(), text()], connected));
        assert!(observe(
            vec![HarnessObservationKind::Result {
                text: "done".into()
            }],
            connected
        ));
        assert!(!observe(Vec::new(), connected));
        assert!(observe(Vec::new(), HarnessConnectivity::Disconnected));
        assert!(!observe(Vec::new(), HarnessConnectivity::Disconnected));
        // The connection is back.
        assert!(observe(Vec::new(), connected));
        // A request can be what kept input out.
        let asked = |id: &str| asks(id, HarnessInteractionKind::Approval).kind;
        assert!(!observe(vec![asked("one"), asked("two")], connected));
        assert!(observe(
            vec![HarnessObservationKind::InteractionWithdrawn {
                request_id: "one".into()
            }],
            connected
        ));
        let before = activity.turn_evidence(session);
        activity.answered(session, "two");
        assert!(activity.turn_evidence(session) > before);
        let before = activity.turn_evidence(session);
        activity.closed(session);
        assert!(activity.turn_evidence(session) > before);
    }

    #[test]
    fn close_clears_all_live_work() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        activity.submitting(session, "message").sent(false);
        activity.closed(session);
        assert_eq!(activity.busy_sessions(), 0);
    }

    #[test]
    fn a_dead_native_process_ends_all_work_but_takes_no_input_until_resumed() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        activity.submitting(session, "message").sent(false);
        activity.observed(
            session,
            &caps,
            page(&[background(HarnessWorkState::Running)]),
            &status(HarnessConnectivity::Unknown),
        );
        assert!(
            activity.busy(session),
            "an unknown connection proves nothing"
        );
        // The process died mid-turn: its last page carries no terminal evidence, and may
        // carry none at all.
        activity.observed(
            session,
            &caps,
            page(&[]),
            &status(HarnessConnectivity::Disconnected),
        );
        assert!(!activity.busy(session));
        assert_eq!(activity.busy_sessions(), 0);
        assert!(activity.holds_input(session));
        // Releasing the dead transport lets the resumed conversation take the held input.
        activity.closed(session);
        assert!(!activity.holds_input(session));
    }

    #[test]
    fn a_reconnected_native_process_takes_input_again() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        activity.observed(
            session,
            &caps,
            page(&[]),
            &status(HarnessConnectivity::Disconnected),
        );
        assert!(activity.holds_input(session));
        activity.observed(
            session,
            &caps,
            page(&[]),
            &status(HarnessConnectivity::Connected),
        );
        assert!(!activity.holds_input(session));
    }
}
