use super::*;
use crate::child_outcome_reminders::{Reminder, Reminders};
use crate::harness::ManagedHarnessError;
use crate::harness::canonical_tests::{accepted, daemon_sessions, first_page, give_message};
use crate::harness_dispatch::{
    ManagedAuthAdmission, ManagedCaller, ManagedSessionBackend, ManagedSessionTask,
};
use bcode_harness_models::{
    HarnessInteraction, HarnessInteractionKind, HarnessObservationKind, HarnessServiceResponse,
    HarnessTerminalDisposition,
};
use bcode_plugin_sdk::managed_session::{ManagedSessionCall, ManagedSessionPollRequest};
use bcode_session_models::external_harness::{ExternalHarnessLastTurn, ExternalHarnessOwner};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const DAEMON: &str = "daemon";
/// The message that `give_message` gives.
pub const TURN: &str = "submit";
const NOTHING: [&str; 0] = [];
const MOMENTS: Duration = Duration::from_mins(2);

/// A native agent at rest, or one that waits for the answers to these requests.
#[derive(Default)]
struct Agent {
    child: Mutex<Option<SessionId>>,
    requests: Mutex<Vec<&'static str>>,
    busy: AtomicBool,
    lost: AtomicBool,
}

impl ManagedSessionBackend for Agent {
    fn shutdown(&self) -> ManagedSessionTask<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn execute<'a>(
        &'a self,
        _caller: &'a ManagedCaller,
        _call: ManagedSessionCall,
    ) -> ManagedSessionTask<'a, HarnessServiceResponse> {
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    fn auth_scope<'a>(
        &'a self,
        _caller: &'a ManagedCaller,
        _session_id: SessionId,
        _instance_id: &'a str,
    ) -> ManagedSessionTask<'a, ManagedAuthAdmission> {
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    fn poll_observations<'a>(
        &'a self,
        _caller: &'a ManagedCaller,
        _query: &'a ManagedSessionPollRequest,
        _wait_millis: u32,
    ) -> ManagedSessionTask<'a, usize> {
        Box::pin(async { Err(ManagedHarnessError::Unsupported) })
    }
    fn native_session_states(
        &self,
        _session_id: SessionId,
    ) -> Vec<bcode_session_models::SessionActivityState> {
        if self.requests.lock().unwrap().is_empty() {
            Vec::new()
        } else {
            vec![bcode_session_models::SessionActivityState::PermissionWait]
        }
    }
    fn native_session_lost(&self, _session_id: SessionId) -> bool {
        self.lost.load(Ordering::SeqCst)
    }
    fn native_session_busy(&self, _session_id: SessionId) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
    fn native_requests(&self) -> Vec<(SessionId, Arc<HarnessInteraction>)> {
        let Some(child) = *self.child.lock().unwrap() else {
            return Vec::new();
        };
        let requests = self.requests.lock().unwrap().clone();
        let request = |id: &str| HarnessInteraction {
            request_id: id.into(),
            session_id: child.to_string(),
            generation: 1,
            kind: HarnessInteractionKind::Approval,
            prompt: id.into(),
            scope: "scope".into(),
            choices: Vec::new(),
            tool_name: None,
            input_preview: None,
        };
        requests
            .into_iter()
            .map(|id| (child, Arc::new(request(id))))
            .collect()
    }
}

struct Family {
    fixture: Fixture,
    agent: Arc<Agent>,
    parent: SessionId,
    child: SessionId,
    page: Box<
        dyn Fn(Vec<HarnessObservationKind>) -> bcode_harness_models::HarnessObservationPage
            + Send
            + Sync,
    >,
    owner: ExternalHarnessOwner,
}

impl Family {
    /// A parent that can be told, and its child, whose agent `daemon` gave a message.
    async fn new(daemon: &str) -> Self {
        let fixture = daemon_fixture().await;
        let parent = fixture.connected_coordinator().await;
        Self::of(fixture, Some(parent), daemon).await
    }

    async fn of(fixture: Fixture, parent: Option<SessionId>, daemon: &str) -> Self {
        let parent = parent.unwrap_or(fixture.root_session);
        let state = &fixture.state;
        let agent = Arc::new(Agent::default());
        let backend: Arc<dyn ManagedSessionBackend> = agent.clone();
        assert!(state.managed_sessions.set(backend).is_ok());
        state.child_outcome_reminders.recovered();
        let child = SessionId::new();
        *agent.child.lock().unwrap() = Some(child);
        let owner = ExternalHarnessOwner {
            session_id: child,
            generation: 1,
            artifact_id: "artifact".into(),
            daemon_id: daemon.into(),
        };
        let other;
        let sessions = if daemon == DAEMON {
            &state.sessions
        } else {
            other = daemon_sessions(fixture.root.path(), daemon);
            &other
        };
        let directory = std::env::current_dir().unwrap();
        let given = give_message(sessions, &owner, Some(parent), &directory, accepted(&owner));
        let (_, prepared) = Box::pin(given).await;
        let of = owner.clone();
        Self {
            fixture,
            agent,
            parent,
            child,
            page: Box::new(move |kinds| first_page(&of, &prepared, kinds)),
            owner,
        }
    }

    const fn state(&self) -> &Arc<ServerState> {
        &self.fixture.state
    }

    fn reminder(&self) -> Reminder {
        Reminder::new(self.child, self.parent, PLUGIN.into(), TURN.into())
    }

    /// The parent waits to be told.
    fn expect(&self) {
        let root = self.fixture.state.sessions.session_store_root();
        let reminders = &self.fixture.state.child_outcome_reminders;
        reminders.expect(root.as_deref(), self.reminder(), true);
    }

    async fn record(&self, kinds: Vec<HarnessObservationKind>) {
        let page = (self.page)(kinds);
        let sessions = &self.fixture.state.sessions;
        sessions
            .commit_external_harness_page(&self.owner, None, &page, Vec::new())
            .await
            .unwrap();
    }

    async fn after_page(&self) {
        child_outcome_notifications::after_harness_page(&self.fixture.state, self.child, false)
            .await;
    }

    /// How often the parent was told, and the outcomes.
    async fn told(&self) -> Vec<String> {
        let told = child_notifications(&self.fixture.state, self.parent, self.child).await;
        let outcome = |record: SubmissionRecord| {
            let key = latest_turn_key(&record);
            key.rsplit(':').next().unwrap().to_owned()
        };
        told.into_iter().map(outcome).collect()
    }

    /// The outcomes that the parent was told of, once there are `count`.
    async fn told_later(&self, count: usize) -> Vec<String> {
        for _ in 0..500 {
            let told = self.told().await;
            if told.len() >= count {
                return told;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the parent was not told");
    }
}

/// A daemon of which more is known than that it runs, as real ones have it.
pub(super) async fn daemon_fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let sessions = daemon_sessions(root.path(), DAEMON);
    Fixture::with(root, sessions, |state| {
        state.daemon_status.instance_id = DAEMON.into();
        state.daemon_status.state_location_id = Some(bcode_ipc::state_location_id());
    })
    .await
}

pub fn began() -> HarnessObservationKind {
    HarnessObservationKind::SubmissionAccepted {
        submission_id: TURN.into(),
        attempt_id: "attempt".into(),
        native_turn_id: "turn".into(),
    }
}

/// The end of a turn as Codex tells it when there is no final answer.
pub fn ended() -> HarnessObservationKind {
    HarnessObservationKind::NativeTurnTerminal {
        native_turn_id: "turn".into(),
        disposition: HarnessTerminalDisposition::Completed,
    }
}

pub fn text() -> HarnessObservationKind {
    HarnessObservationKind::Text {
        segment_id: None,
        text: "I looked at it".into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_ends_without_a_final_answer_is_over() {
    let family = Box::pin(Family::new(DAEMON)).await;
    family.record(vec![began(), text(), ended()]).await;
    let sessions = &family.fixture.state.sessions;
    let last = sessions.external_harness_last_turn(family.child).await;
    let last = last.unwrap();
    assert_eq!(last.over, Some(true));
    let end = last.ended.unwrap();
    assert_eq!(end.submission_id, TURN);
    assert_eq!(end.disposition, HarnessTerminalDisposition::Completed);
    assert_eq!(end.text.as_deref(), Some("I looked at it"));
    drop(family);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_rests_here_without_a_recorded_end_was_not_interrupted() {
    let family = Box::pin(Family::new(DAEMON)).await;
    family.record(vec![began(), text()]).await;
    family.expect();
    family.after_page().await;
    assert_eq!(family.told().await, ["settled"]);
    drop(family);

    // One of which nothing more is to be expected was, also when no page says so.
    let family = Box::pin(Family::new(DAEMON)).await;
    family.record(vec![began(), text()]).await;
    family.agent.busy.store(true, Ordering::SeqCst);
    family.expect();
    family.after_page().await;
    assert_eq!(family.told().await, NOTHING);
    family.agent.lost.store(true, Ordering::SeqCst);
    child_outcome_notifications::look_regularly(family.state(), Instant::now() + MOMENTS);
    assert_eq!(family.told_later(1).await, ["interrupted"]);
    drop(family);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_question_of_a_child_is_told_once() {
    let family = Box::pin(Family::new(DAEMON)).await;
    family.expect();
    *family.agent.requests.lock().unwrap() = vec!["first"];
    family.after_page().await;
    family.after_page().await;
    assert_eq!(family.told().await, ["waiting_on_user"]);
    *family.agent.requests.lock().unwrap() = vec!["second"];
    family.after_page().await;
    family.after_page().await;
    assert_eq!(family.told().await, ["waiting_on_user"; 2]);
    // What the parent sees in a result needs no notice.
    *family.agent.requests.lock().unwrap() = vec!["second", "third"];
    let last = ExternalHarnessLastTurn::default();
    let shown =
        child_outcome_notifications::shown_by_history(family.state(), family.child, &last).await;
    let (parent, child) = (family.parent, family.child);
    child_outcome_notifications::harness_result_read(
        family.state(),
        parent,
        PLUGIN,
        child,
        shown.unwrap(),
    )
    .await;
    family.after_page().await;
    assert_eq!(family.told().await.len(), 2);
    drop(family);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_hides_only_the_end_that_it_shows() {
    for ends_first in [false, true] {
        let family = Box::pin(Family::new(DAEMON)).await;
        let child = family.child;
        family.expect();
        let end = || family.record(vec![began(), text(), ended()]);
        if ends_first {
            end().await;
        }
        let last = family
            .state()
            .sessions
            .external_harness_last_turn(child)
            .await;
        let last = last.unwrap();
        let shown =
            child_outcome_notifications::shown_by_history(family.state(), child, &last).await;
        assert_eq!(shown.is_some(), ends_first);
        // The page is read here.
        if !ends_first {
            end().await;
        }
        if let Some(shown) = shown {
            let parent = family.parent;
            child_outcome_notifications::harness_result_read(
                family.state(),
                parent,
                PLUGIN,
                child,
                shown,
            )
            .await;
        }
        family.after_page().await;
        assert_eq!(family.told().await.is_empty(), ends_first);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_that_could_not_be_told_is_told_later() {
    // It cannot be woken, because it had no turn whose settings a new one could use.
    let family = Family::of(daemon_fixture().await, None, DAEMON);
    let family = Box::pin(family).await;
    family.record(vec![began(), text(), ended()]).await;
    family.expect();
    family.after_page().await;
    assert_eq!(family.told().await, NOTHING);
    child_outcome_notifications::look_regularly(family.state(), Instant::now());
    assert_eq!(family.told().await, NOTHING, "it is not asked in a loop");

    let mut ownership = None;
    let submitted = crate::session_operations::submit_turn(
        family.state(),
        family.parent,
        ClientId::new(),
        "echo-all hello".into(),
        bcode_session_models::TurnAdmissionMetadata::default(),
        &mut ownership,
    )
    .await;
    assert!(submitted.is_ok());
    drop(ownership);
    child_outcome_notifications::look_regularly(family.state(), Instant::now() + MOMENTS);
    assert_eq!(family.told_later(1).await, ["settled"]);
    drop(family);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_parent_of_a_child_in_another_daemon_is_told_once_that_one_ended() {
    // The other one gives the child its message before this one starts, or later.
    for later in [false, true] {
        Box::pin(told_after_the_end_of_another_daemon(later)).await;
    }
}

async fn told_after_the_end_of_another_daemon(later: bool) {
    let family = Box::pin(Family::new("ended-daemon")).await;
    let record = bcode_daemon_lifecycle::DaemonRecord::current(
        &bcode_ipc::default_endpoint(),
        family.fixture.root.path().join("unused.log"),
        None,
        "ended-daemon".into(),
    )
    .unwrap();
    let lifetime =
        bcode_daemon_lifecycle::ExecutionLifetime::begin(&family.state().state_root, &record)
            .unwrap();
    let root = family.state().sessions.session_store_root();
    let delegates = || Reminders::default().expect(root.as_deref(), family.reminder(), true);
    if !later {
        delegates();
    }
    child_outcome_notifications::recover(family.state()).await;
    if later {
        delegates();
    }
    assert_eq!(family.told().await, NOTHING, "that one tells it");
    drop(lifetime);
    child_outcome_notifications::look_regularly(family.state(), Instant::now() + MOMENTS);
    assert_eq!(family.told_later(1).await, ["interrupted"]);
    drop(family);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_a_wait_for_a_usage_limit_is_told() {
    let family = Box::pin(Family::new(DAEMON)).await;
    let child = family.child;
    family.state().usage_limits.configure(None, true, true);
    let now = crate::current_unix_millis();
    let limit = bcode_harness_models::HarnessUsageLimit {
        resets_at_ms: Some(now + 3_600_000),
        window: None,
    };
    let page = (family.page)(vec![limit.observation(), ended()]);
    let sign_in = bcode_harness_models::HarnessAuthBinding {
        provider_id: "fake".into(),
        profile: "profile".into(),
        credential_namespace: "/fake".into(),
        custody: bcode_harness_models::HarnessAuthCustody::NativeManaged,
    };
    let limits = &family.state().usage_limits;
    limits.observed(child, &sign_in, &page.observations, None, now);
    family.expect();
    family.after_page().await;
    assert_eq!(family.told().await, NOTHING, "it goes on by itself");
    let begun = limits.turn_begins(child, "goes on", crate::current_unix_millis());
    family.after_page().await;
    assert_eq!(family.told().await, NOTHING, "it begins to go on");
    limits.turn_refused(child, begun.unwrap().unwrap(), now);
    assert!(limits.cancel(child));
    child_outcome_notifications::look_regularly(family.state(), Instant::now() + MOMENTS);
    assert_eq!(family.told_later(1).await.len(), 1);
    drop(family);
}
