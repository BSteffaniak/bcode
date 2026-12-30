use super::harness_children::{DAEMON, TURN, began, daemon_fixture, ended, text};
use super::*;
use crate::child_outcome_reminders::Reminder;
use crate::harness::ManagedHarnessError;
use crate::harness::canonical_tests::{accepted, first_page, give_message};
use crate::harness_dispatch::{
    ManagedAuthAdmission, ManagedCaller, ManagedSessionBackend, ManagedSessionTask,
};
use crate::harness_parent_notices::flush;
use bcode_harness_models::{HarnessObservationKind, HarnessServiceResponse};
use bcode_plugin_sdk::managed_session::{ManagedSessionCall, ManagedSessionPollRequest};
use bcode_session::{NativeInputQueueChange, SessionManager};
use bcode_session_models::external_harness::{ExternalHarnessOwner, QueuedNativeInput};
use std::sync::Mutex;

/// Native agents that take a message only when a test has them take it.
struct Agents {
    sessions: SessionManager,
    busy: Mutex<BTreeSet<SessionId>>,
    got: Mutex<Vec<QueuedNativeInput>>,
}

impl Agents {
    fn works(&self, session: SessionId, works: bool) {
        let mut busy = self.busy.lock().unwrap();
        if works {
            busy.insert(session);
        } else {
            busy.remove(&session);
        }
    }

    async fn change(
        &self,
        session: SessionId,
        change: NativeInputQueueChange,
    ) -> Vec<QueuedNativeInput> {
        (self.sessions.native_input_queue(session, change).await).unwrap()
    }

    /// The texts that wait for `session`.
    async fn waiting(&self, session: SessionId) -> Vec<String> {
        let held = self.change(session, NativeInputQueueChange::List).await;
        held.into_iter().map(|input| input.text).collect()
    }

    /// `session` begins to work on the only message that waits for it.
    async fn takes(&self, session: SessionId) {
        let mut held = self.change(session, NativeInputQueueChange::List).await;
        assert_eq!(held.len(), 1);
        let input = held.remove(0);
        let remove = NativeInputQueueChange::Remove(input.submission_id.clone());
        self.change(session, remove).await;
        self.got.lock().unwrap().push(input);
        self.works(session, true);
    }
}

impl ManagedSessionBackend for Agents {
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
    fn native_session_busy(&self, session: SessionId) -> bool {
        self.busy.lock().unwrap().contains(&session)
    }
    fn queue_input<'a>(
        &'a self,
        session: SessionId,
        submission_id: &'a str,
        text: &'a str,
    ) -> ManagedSessionTask<'a, bool> {
        Box::pin(async move {
            let got = |input: &QueuedNativeInput| input.submission_id == submission_id;
            if self.got.lock().unwrap().iter().any(got) {
                return Ok(false);
            }
            let held = self.change(session, NativeInputQueueChange::List).await;
            if !held.iter().any(got) {
                let input = QueuedNativeInput {
                    submission_id: submission_id.into(),
                    attempt_id: "attempt".into(),
                    text: text.into(),
                    queued_at_ms: 1,
                };
                self.change(session, NativeInputQueueChange::Queue(input))
                    .await;
            }
            Ok(true)
        })
    }
    fn withdraw_queued_input<'a>(
        &'a self,
        session: SessionId,
        submission_id: &'a str,
    ) -> ManagedSessionTask<'a, bool> {
        Box::pin(async move {
            let remove = NativeInputQueueChange::Remove(submission_id.into());
            self.change(session, remove).await;
            Ok(true)
        })
    }
}

/// A session whose agent works in a harness, and got a message.
struct Native {
    owner: ExternalHarnessOwner,
    prepared: bcode_harness_models::HarnessPreparedSession,
}

struct Swarm {
    fixture: Fixture,
    agents: Arc<Agents>,
}

impl Swarm {
    async fn new() -> Self {
        let fixture = daemon_fixture().await;
        let agents = Arc::new(Agents {
            sessions: fixture.state.sessions.clone(),
            busy: Mutex::default(),
            got: Mutex::default(),
        });
        let backend: Arc<dyn ManagedSessionBackend> = agents.clone();
        assert!(fixture.state.managed_sessions.set(backend).is_ok());
        Self { fixture, agents }
    }

    /// An agent that works for `parent`, which is to be told how that ends.
    async fn agent(&self, parent: SessionId) -> Native {
        let state = &self.fixture.state;
        let owner = ExternalHarnessOwner {
            session_id: SessionId::new(),
            generation: 1,
            artifact_id: "artifact".into(),
            daemon_id: DAEMON.into(),
        };
        let directory = std::env::current_dir().unwrap();
        let outcome = accepted(&owner);
        let given = give_message(&state.sessions, &owner, Some(parent), &directory, outcome);
        let (_, prepared) = Box::pin(given).await;
        let child = owner.session_id;
        self.agents.works(child, true);
        let reminder = Reminder::new(child, parent, PLUGIN.into(), TURN.into());
        let root = state.sessions.session_store_root();
        (state.child_outcome_reminders).expect(root.as_deref(), reminder, true);
        Native { owner, prepared }
    }

    async fn record(&self, agent: &Native, kinds: Vec<HarnessObservationKind>) {
        let page = first_page(&agent.owner, &agent.prepared, kinds);
        (self.fixture.state.sessions)
            .commit_external_harness_page(&agent.owner, None, &page, Vec::new())
            .await
            .unwrap();
    }

    /// What the daemon does after a page that shows `agent` at rest.
    async fn rests(&self, agent: &Native) {
        let (state, session) = (&self.fixture.state, agent.owner.session_id);
        self.agents.works(session, false);
        flush(state, session).await;
        child_outcome_notifications::after_harness_page(state, session, false).await;
    }

    /// `agent` does its work and rests.
    async fn finishes(&self, agent: &Native) {
        self.record(agent, vec![began(), text(), ended()]).await;
        self.rests(agent).await;
    }

    /// Every attempt to have an agent supplied, which is in vain here, is over.
    async fn woken(&self) {
        let wakes = &self.fixture.state.harness_wakes;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !wakes.sessions().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    fn remembered(&self) -> usize {
        remembered(self.fixture.root.path()).len()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_is_told_with_one_message_what_its_children_did_while_it_worked() {
    let swarm = Box::pin(Swarm::new()).await;
    let state = &swarm.fixture.state;
    let parent = swarm.agent(swarm.fixture.root_session).await;
    let session = parent.owner.session_id;
    let children = [
        swarm.agent(session).await,
        swarm.agent(session).await,
        swarm.agent(session).await,
    ];
    let id = |at: usize| children[at].owner.session_id;
    for child in &children[..2] {
        swarm.finishes(child).await;
    }
    assert_eq!(swarm.agents.waiting(session).await.len(), 0, "it works");

    swarm.rests(&parent).await;
    let told = swarm.agents.waiting(session).await;
    assert_eq!(told.len(), 1, "{told:#?}");
    assert!(told[0].contains("not from the user"), "{}", told[0]);
    for child in [id(0), id(1)] {
        assert_eq!(told[0].matches(&child.to_string()).count(), 1);
    }
    // The third one waits until the agent is done with that message.
    swarm.finishes(&children[2]).await;
    flush(state, session).await;
    assert_eq!(swarm.agents.waiting(session).await.len(), 1);

    // This daemon ends once the agent has it, and the next one does not tell it again.
    swarm.agents.takes(session).await;
    for child in &children {
        let child = child.owner.session_id;
        state.child_outcome_reminders.forget(child);
    }
    swarm.agents.works(session, false);
    child_outcome_notifications::recover(state).await;
    flush(state, session).await;
    let told = swarm.agents.waiting(session).await;
    assert_eq!(told.len(), 1, "{told:#?}");
    assert!(told[0].contains(&id(2).to_string()));
    assert!(!told[0].contains(&id(0).to_string()));
    swarm.agents.takes(session).await;
    swarm.agents.works(session, false);
    flush(state, session).await;
    assert_eq!(swarm.agents.waiting(session).await.len(), 0);
    assert_eq!(swarm.remembered(), 1, "only its own parent waits");
    drop(swarm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_is_not_told_what_it_saw_itself() {
    let swarm = Box::pin(Swarm::new()).await;
    let state = &swarm.fixture.state;
    let parent = swarm.agent(swarm.fixture.root_session).await;
    let session = parent.owner.session_id;
    let sees = async |child: SessionId| {
        let settled = bcode_plugin_sdk::child_outcome::ChildOutcome::Settled;
        child_outcome_notifications::observed(state, session, child, PLUGIN, TURN, settled).await;
    };
    // While it works, and when the message is queued already.
    for queued in [false, true] {
        let children = [swarm.agent(session).await, swarm.agent(session).await];
        for child in &children {
            swarm.finishes(child).await;
        }
        if queued {
            swarm.agents.works(session, false);
            flush(state, session).await;
            assert_eq!(swarm.agents.waiting(session).await.len(), 1);
        }
        for child in &children {
            sees(child.owner.session_id).await;
        }
        swarm.agents.works(session, false);
        flush(state, session).await;
        assert_eq!(swarm.agents.waiting(session).await.len(), 0);
        assert_eq!(swarm.remembered(), 1);
        swarm.agents.works(session, true);
    }
    drop(swarm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_in_the_middle_is_finished_after_its_own_children() {
    let swarm = Box::pin(Swarm::new()).await;
    let state = &swarm.fixture.state;
    let top = swarm.fixture.connected_coordinator().await;
    let middle = swarm.agent(top).await;
    let session = middle.owner.session_id;
    let last = swarm.agent(session).await;
    let told = async || child_notifications(state, top, session).await.len();

    swarm.finishes(&middle).await;
    assert_eq!(told().await, 0, "its child works");
    swarm.finishes(&last).await;
    swarm.agents.takes(session).await;
    swarm.woken().await;
    swarm.rests(&middle).await;
    assert_eq!(told().await, 1);
    swarm.rests(&middle).await;
    assert_eq!(told().await, 1);
    assert_eq!(swarm.remembered(), 0);
    drop(swarm);
}
