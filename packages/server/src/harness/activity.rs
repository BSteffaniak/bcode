//! Daemon-local view of live native work, derived only from committed canonical evidence.
//!
//! Idle shutdown must never kill an active native turn or unsettled background work. The
//! tracker is advanced after a submission receipt or an observation page has been committed,
//! so it never runs ahead of canonical storage. It is conservative: unknown or overflowing
//! evidence keeps a session busy, and only explicit native terminal or settlement evidence, an
//! acknowledged close, or a native connection reported as ended makes it idle again. It grants
//! no authority and dispatches nothing.

use bcode_harness_models::{
    HarnessActivity, HarnessApprovalInput, HarnessCapabilities, HarnessConnectivity,
    HarnessExecutionEvent, HarnessExecutionStatus, HarnessInteraction, HarnessInteractionKind,
    HarnessObservation, HarnessObservationKind, HarnessSupportLevel,
};
use bcode_session_models::external_harness::HostApprovalDecision;
use bcode_session_models::{SessionActivityState, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// Background identities tracked per session before the session is pinned busy.
const MAX_BACKGROUND_WORK: usize = 256;

/// Unanswered requests tracked per session. More are not needed to say that somebody is waited for.
const MAX_REQUESTS: usize = 64;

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

    fn observe(&mut self, work_id: &str, ended: bool) {
        if ended {
            self.live.remove(work_id);
        } else if self.live.len() < MAX_BACKGROUND_WORK {
            self.live.insert(work_id.to_owned());
        } else {
            self.saturated = true;
        }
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
}

/// A native request without an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    /// The request, with the whole input in place of a shortened preview.
    interaction: Arc<HarnessInteraction>,
    /// The host decided it and delivers the answer, so it waits for nobody.
    decided: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SessionActivity {
    foreground: bool,
    awaiting_settlement: bool,
    background: BackgroundWork,
    /// What the native agent asked somebody and got no answer to yet, by request.
    requests: BTreeMap<String, Request>,
    /// The native process is gone: nothing runs, and nothing can take input until the
    /// conversation is resumed.
    disconnected: bool,
}

impl SessionActivity {
    fn busy(&self) -> bool {
        self.foreground || self.awaiting_settlement || self.background.is_live()
    }

    fn settle(&mut self) {
        *self = Self {
            disconnected: self.disconnected,
            ..Self::default()
        };
    }

    /// What a session list says about this work.
    fn states(&self) -> Vec<SessionActivityState> {
        let mut states = Vec::new();
        if self.busy() {
            states.push(SessionActivityState::Running);
        }
        let waits_for = |approval| {
            self.requests.values().any(|request| {
                !request.decided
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

    fn observe(&mut self, observation: &HarnessObservation, settlement_supported: bool) {
        match &observation.kind {
            HarnessObservationKind::Interaction { interaction } => {
                if self.requests.len() < MAX_REQUESTS {
                    self.requests.insert(
                        interaction.request_id.clone(),
                        Request {
                            interaction: Arc::new(interaction.clone()),
                            decided: false,
                        },
                    );
                }
            }
            HarnessObservationKind::InteractionWithdrawn { request_id } => {
                self.requests.remove(request_id);
            }
            HarnessObservationKind::SubmissionAccepted { .. }
            | HarnessObservationKind::SubmissionConsumed { .. } => self.foreground = true,
            HarnessObservationKind::Result { .. }
            | HarnessObservationKind::SubmissionResultObserved { .. }
            | HarnessObservationKind::NativeTurnTerminal { .. }
            | HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::SubmissionTerminal { .. },
            } => {
                if self.foreground {
                    self.awaiting_settlement |= settlement_supported;
                }
                if !settlement_supported {
                    self.requests.clear();
                }
                self.foreground = false;
            }
            HarnessObservationKind::Settlement { .. } => self.settle(),
            HarnessObservationKind::Status { status } => match status.activity {
                HarnessActivity::Running => self.foreground = true,
                HarnessActivity::Settled => self.settle(),
                HarnessActivity::Idle | HarnessActivity::Interrupted | HarnessActivity::Unknown => {
                }
            },
            HarnessObservationKind::Execution {
                event:
                    HarnessExecutionEvent::BackgroundWork { work_id, state, .. }
                    | HarnessExecutionEvent::Continuation {
                        continuation_id: work_id,
                        state,
                        ..
                    },
            } => self.background.observe(work_id, state.is_terminal()),
            _ => {}
        }
    }
}

/// Live native work per managed session, advanced only after canonical commits.
#[derive(Debug, Default)]
pub struct NativeActivity {
    sessions: Mutex<BTreeMap<SessionId, SessionActivity>>,
}

impl NativeActivity {
    /// Empty tracker: no live native work is known.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    fn update(&self, session: SessionId, apply: impl FnOnce(&mut SessionActivity)) {
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        // Only busy or disconnected sessions are retained, so the map is bounded by the
        // sessions whose transport is not released yet.
        let entry = sessions.entry(session).or_default();
        apply(entry);
        if *entry == SessionActivity::default() {
            sessions.remove(&session);
        }
    }

    /// Record a committed native submission receipt: a foreground turn is now live.
    pub fn submitted(&self, session: SessionId) {
        self.update(session, |activity| activity.foreground = true);
    }

    /// Advance from one committed observation page and the native status it reports.
    pub fn observed(
        &self,
        session: SessionId,
        capabilities: &HarnessCapabilities,
        page: NativePage<'_>,
        status: &HarnessExecutionStatus,
    ) {
        let settlement_supported =
            capabilities.authoritative_settlement.support == HarnessSupportLevel::Supported;
        self.update(session, |activity| {
            for observation in page.observations {
                activity.observe(observation, settlement_supported);
            }
            for input in page.approval_inputs {
                if let Some(request) = activity.requests.get_mut(&input.request_id) {
                    Arc::make_mut(&mut request.interaction).input_preview =
                        Some(input.input_json.clone());
                }
            }
            for decision in page.decisions {
                if let Some(request) = activity.requests.get_mut(&decision.request_id) {
                    request.decided = true;
                }
            }
            match status.connectivity {
                // No turn or background work outlives its native connection, and no further
                // evidence can arrive to end them.
                HarnessConnectivity::Disconnected => {
                    activity.settle();
                    activity.disconnected = true;
                }
                HarnessConnectivity::Connected => activity.disconnected = false,
                HarnessConnectivity::Unknown => {}
            }
        });
    }

    /// Somebody answered `request_id`.
    pub fn answered(&self, session: SessionId, request_id: &str) {
        self.update(session, |activity| {
            activity.requests.remove(request_id);
        });
    }

    /// The host's decision for `request_id` did not reach the native agent, so the user answers.
    pub fn undelivered(&self, session: SessionId, request_id: &str) {
        self.update(session, |activity| {
            if let Some(request) = activity.requests.get_mut(request_id) {
                request.decided = false;
            }
        });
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
                            .filter(|request| !request.decided)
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
                    .map_or_default(SessionActivity::states)
            },
        )
    }

    /// An acknowledged close released the native transport; no live work remains attached.
    pub fn closed(&self, session: SessionId) {
        self.update(session, |activity| *activity = SessionActivity::default());
    }

    /// Whether new input for `session` must wait: a native foreground turn is running, or the
    /// native process is gone and the conversation not yet resumed. A poisoned tracker cannot
    /// prove either ended.
    pub fn holds_input(&self, session: SessionId) -> bool {
        self.sessions.lock().map_or(true, |sessions| {
            sessions
                .get(&session)
                .is_some_and(|activity| activity.foreground || activity.disconnected)
        })
    }

    /// Whether `session` has live native work by its committed evidence. A poisoned tracker
    /// cannot prove idleness.
    #[must_use]
    pub fn busy(&self, session: SessionId) -> bool {
        self.sessions.lock().map_or(true, |sessions| {
            sessions.get(&session).is_some_and(SessionActivity::busy)
        })
    }

    /// Number of managed sessions with live foreground or unsettled background work.
    #[must_use]
    pub fn busy_sessions(&self) -> usize {
        // A poisoned tracker cannot prove idleness.
        self.sessions.lock().map_or(1, |sessions| {
            sessions.values().filter(|activity| activity.busy()).count()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{
        HarnessAttention, HarnessCompleteness, HarnessContinuation, HarnessWorkState,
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

    #[test]
    fn foreground_turn_holds_new_input_until_its_result_arrives() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let other = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        assert!(!activity.holds_input(session));
        activity.submitted(session);
        assert!(activity.holds_input(session));
        assert!(!activity.holds_input(other));
        activity.observed(
            session,
            &caps,
            page(&[observation(HarnessObservationKind::Result {
                text: "done".into(),
            })]),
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
        activity.submitted(session);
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
            page(&[observation(HarnessObservationKind::Result {
                text: "done".into(),
            })]),
            &status(HarnessConnectivity::Connected),
        );
        assert_eq!(activity.busy_sessions(), 0);
    }

    #[test]
    fn background_work_and_supported_settlement_keep_session_busy_until_settled() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        activity.submitted(session);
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
        activity.submitted(session);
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
    fn close_clears_all_live_work() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        activity.submitted(session);
        activity.closed(session);
        assert_eq!(activity.busy_sessions(), 0);
    }

    #[test]
    fn a_dead_native_process_ends_all_work_but_takes_no_input_until_resumed() {
        let activity = NativeActivity::default();
        let session = SessionId::new();
        let caps = capabilities(HarnessSupportLevel::Supported);
        activity.submitted(session);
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
