//! Background bridge for Antigravity-native subagents.
//!
//! agy runs subagents started with `invoke_subagent` as separate cascades whose permission
//! requests never reach the ACP client, so a subagent that needs approval waits forever and the
//! parent `session/prompt` never returns. While a turn has launched subagents, this bridge polls
//! agy's local language server (see [`crate::language_server`]) off the plugin lock, publishes a
//! snapshot of the session's descendant subagents (including any step waiting for approval),
//! and delivers queued answers. The session turns snapshots into ordinary approval interactions,
//! so the conversation's agent policy decides them exactly like the parent's own approvals.

use crate::language_server::{
    self, Client, LsError, STEP_WINDOW, StepWindow, Subagent, WaitingApproval,
};
use crate::transport::{Clock, Wake};
use serde_json::json;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Interval between polls while subagents may be running.
const POLL_INTERVAL: Duration = Duration::from_millis(1000);
/// Longest backoff after consecutive failures.
const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// Granularity at which the thread notices stop requests, activation and queued answers.
const SLICE: Duration = Duration::from_millis(100);
/// How long an active bridge looks for agy's port before reporting it unavailable.
const DISCOVERY_GRACE: Duration = Duration::from_secs(10);
/// Consecutive failed polls before reporting the API unavailable.
const FAILURES_BEFORE_UNAVAILABLE: u32 = 3;
/// Loopback timeout for connecting and for each read and write, not for a whole call.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
/// Queued answers retained before new ones are refused.
const MAX_QUEUED_ANSWERS: usize = 64;
/// Answer failures retained for the session to report.
const MAX_ANSWER_FAILURES: usize = 64;

/// One subagent and the state of its latest steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentView {
    /// Identity, role and run status.
    pub subagent: Subagent,
    /// Waiting/running step evidence (empty for idle subagents).
    pub window: StepWindow,
}

/// What the session reads from the bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeUpdate {
    /// Version of `subagents` only; the other fields can change without it.
    pub version: u64,
    /// Latest descendant subagents.
    pub subagents: Vec<SubagentView>,
    /// The language server could not be reached or understood while subagents were active.
    pub unavailable: bool,
    /// Request ids whose answer could not be delivered since the last read.
    pub failed_answers: Vec<String>,
}

struct Answer {
    request_id: String,
    cascade_id: String,
    waiting: WaitingApproval,
    allow: bool,
}

#[derive(Default)]
struct Shared {
    active: bool,
    version: u64,
    subagents: Vec<SubagentView>,
    unavailable: bool,
    answers: VecDeque<Answer>,
    failed_answers: Vec<String>,
}

/// Handle to the polling thread of one native session. Dropping it stops the thread.
pub struct SubagentBridge {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl SubagentBridge {
    /// Start the (idle) bridge for process `pid`, whose logs live under `gemini_dir`, serving
    /// native conversation `root`. `wake` is notified whenever there is something to read;
    /// `clock` judges the discovery grace.
    #[must_use]
    pub fn spawn(gemini_dir: PathBuf, pid: u32, root: String, wake: Wake, clock: Clock) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let poller = Poller {
            gemini_dir,
            pid,
            root,
            wake,
            clock,
            shared: Arc::clone(&shared),
            stop: Arc::clone(&stop),
        };
        let spawned = std::thread::Builder::new()
            .name("agy-subagent-bridge".to_owned())
            .spawn(move || poller.run());
        if spawned.is_err()
            && let Ok(mut state) = shared.lock()
        {
            state.unavailable = true;
        }
        Self { shared, stop }
    }

    /// Poll while `active` (a turn launched subagents); idle otherwise.
    pub fn set_active(&self, active: bool) {
        if let Ok(mut state) = self.shared.lock() {
            state.active = active;
            if !active {
                state.answers.clear();
            }
        }
    }

    /// Whether polling is enabled.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.shared.lock().is_ok_and(|state| state.active)
    }

    /// Queue an answer for one waiting step.
    ///
    /// Returns `false` when the queue is full or the bridge is idle.
    #[must_use]
    pub fn answer(
        &self,
        request_id: &str,
        cascade_id: &str,
        waiting: &WaitingApproval,
        allow: bool,
    ) -> bool {
        let Ok(mut state) = self.shared.lock() else {
            return false;
        };
        if !state.active || state.answers.len() >= MAX_QUEUED_ANSWERS {
            return false;
        }
        state.answers.push_back(Answer {
            request_id: request_id.to_owned(),
            cascade_id: cascade_id.to_owned(),
            waiting: waiting.clone(),
            allow,
        });
        true
    }

    /// Latest snapshot, taking pending answer failures.
    #[must_use]
    pub fn read(&self) -> BridgeUpdate {
        let Ok(mut state) = self.shared.lock() else {
            return BridgeUpdate::default();
        };
        BridgeUpdate {
            version: state.version,
            subagents: state.subagents.clone(),
            unavailable: state.unavailable,
            failed_answers: std::mem::take(&mut state.failed_answers),
        }
    }
}

impl Drop for SubagentBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Poller {
    gemini_dir: PathBuf,
    pid: u32,
    root: String,
    wake: Wake,
    clock: Clock,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl Poller {
    fn run(self) {
        let mut port: Option<u16> = None;
        let mut active_since: Option<Instant> = None;
        let mut failures: u32 = 0;
        while !self.stop.load(Ordering::Relaxed) {
            if !self.shared.lock().is_ok_and(|state| state.active) {
                active_since = None;
                failures = 0;
                std::thread::sleep(SLICE);
                continue;
            }
            let since = *active_since.get_or_insert_with(|| self.clock.now());
            let Some(found) =
                port.or_else(|| language_server::discover_port(&self.gemini_dir, self.pid))
            else {
                if self.clock.now().saturating_duration_since(since) >= DISCOVERY_GRACE {
                    self.mark_unavailable();
                }
                self.pause(Duration::from_millis(500));
                continue;
            };
            port = Some(found);
            let client = Client::new(found, CALL_TIMEOUT);
            self.deliver_answers(&client);
            if let Ok(subagents) = self.poll(&client) {
                failures = 0;
                self.publish(subagents);
                self.pause(POLL_INTERVAL);
            } else {
                failures = failures.saturating_add(1);
                if failures >= FAILURES_BEFORE_UNAVAILABLE {
                    self.mark_unavailable();
                }
                let backoff = POLL_INTERVAL
                    .saturating_mul(1 << failures.min(3))
                    .min(MAX_BACKOFF);
                self.pause(backoff);
            }
        }
    }

    /// Sleep up to `duration`, waking early to stop, deliver a queued answer, or deactivate.
    fn pause(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline && !self.stop.load(Ordering::Relaxed) {
            let interrupt = self
                .shared
                .lock()
                .map_or(true, |state| !state.active || !state.answers.is_empty());
            if interrupt {
                return;
            }
            std::thread::sleep(SLICE.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn deliver_answers(&self, client: &Client) {
        loop {
            let Some(answer) = self
                .shared
                .lock()
                .ok()
                .and_then(|mut state| state.answers.pop_front())
            else {
                return;
            };
            let body =
                language_server::answer_body(&answer.cascade_id, &answer.waiting, answer.allow);
            if client.call("HandleCascadeUserInteraction", &body).is_err() {
                if let Ok(mut state) = self.shared.lock()
                    && state.failed_answers.len() < MAX_ANSWER_FAILURES
                {
                    state.failed_answers.push(answer.request_id);
                }
                self.wake.notify();
            }
        }
    }

    fn poll(&self, client: &Client) -> Result<Vec<SubagentView>, LsError> {
        let all = client.call("GetAllCascadeTrajectories", &json!({}))?;
        let mut views = Vec::new();
        for subagent in language_server::parse_subagents(&all, &self.root)? {
            let window = if subagent.running {
                let page = client.call(
                    "GetCascadeTrajectorySteps",
                    &json!({
                        "cascadeId": subagent.cascade_id,
                        "stepOffset": subagent.step_count.saturating_sub(STEP_WINDOW),
                    }),
                )?;
                language_server::parse_steps(&page)?
            } else {
                StepWindow::default()
            };
            views.push(SubagentView { subagent, window });
        }
        Ok(views)
    }

    fn publish(&self, subagents: Vec<SubagentView>) {
        let changed = self.shared.lock().is_ok_and(|mut state| {
            if state.subagents == subagents {
                return false;
            }
            state.subagents = subagents;
            state.version = state.version.wrapping_add(1);
            true
        });
        if changed {
            self.wake.notify();
        }
    }

    fn mark_unavailable(&self) {
        let changed = self.shared.lock().is_ok_and(|mut state| {
            let changed = !state.unavailable;
            state.unavailable = true;
            changed
        });
        if changed {
            self.wake.notify();
        }
    }
}
