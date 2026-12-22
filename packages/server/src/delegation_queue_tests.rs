//! The delegation work queue through the host delegation operations and the runtime, with a
//! fake provider and a fake enqueuing plugin that words notifications.

use super::*;
use bcode_plugin_sdk::dispatch_notification::DispatchEvent;
use bcode_session_models::TurnOrigin;
use bcode_session_models::delegation::{
    NativeAdmissionResponse, NativeDelegateRequest, NativeDelegationLimits,
    NativeSummariesResponse, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::delegation_queue::{
    DelegationQueue, DelegationQueueTask, DelegationQueuedRequest, DelegationTaskState,
    NativeEnqueueTask, NativeQueueResponse,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;

const PLUGIN: &str = "bcode.harness";
const NOTIFIER_MANIFEST: &str = "id='bcode.harness'\nname='Notifier'\nversion='0.0.1'\n[[services]]\ninterface_id='child-outcome-notifier/v1'\nname='Children'\n[[services]]\ninterface_id='dispatch-notifier/v1'\nname='Queue'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// Words child outcomes and dispatch events, as the enqueuing plugin.
#[derive(Default)]
struct FakeNotifier;

impl bcode_plugin_sdk::RustPlugin for FakeNotifier {
    fn invoke_service(
        &mut self,
        context: bcode_plugin_sdk::NativeServiceContext,
    ) -> bcode_plugin_sdk::ServiceResponse {
        use bcode_plugin_sdk::child_outcome::contract::client::ComposeEndpoint as ChildEndpoint;
        use bcode_plugin_sdk::dispatch_notification::contract::client::ComposeEndpoint as DispatchEndpoint;
        let text = if context.request.interface_id
            == bcode_plugin_sdk::dispatch_notification::contract::INTERFACE_ID_STR
        {
            let request =
                bcode_plugin_sdk::decode_endpoint_request::<DispatchEndpoint>(&context.request)
                    .unwrap()
                    .request;
            format!(
                "queue: task {} {}",
                request.task.task_id,
                request.event.as_str()
            )
        } else {
            let request =
                bcode_plugin_sdk::decode_endpoint_request::<ChildEndpoint>(&context.request)
                    .unwrap()
                    .request;
            format!(
                "child {} {}",
                request.child.session_id,
                request.outcome.as_str()
            )
        };
        // Both notifiers answer the same response.
        bcode_plugin_sdk::endpoint_response::<ChildEndpoint>(
            &bcode_plugin_sdk::child_outcome::ComposeResponse {
                notification: Some(bcode_plugin_sdk::child_outcome::Notification {
                    text,
                    display_label: "Update".into(),
                }),
            },
        )
    }
}

pub struct Fixture {
    root: tempfile::TempDir,
    pub state: Arc<ServerState>,
    pub root_session: SessionId,
    cancel_state: TurnCancelState,
}

impl Fixture {
    pub async fn new() -> Self {
        Self::at(tempfile::tempdir().expect("session root")).await
    }

    /// A daemon over the session store at `root`, as after a restart.
    async fn at(root: tempfile::TempDir) -> Self {
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        let mut state = crate::tests::test_server_state(sessions);
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["bcode.fake-provider".into(), PLUGIN.into()]),
                disabled: BTreeSet::new(),
            },
            &[
                crate::tests::shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(NOTIFIER_MANIFEST, || {
                    bcode_plugin_sdk::definition::rust_plugin_definition_from_manifest::<
                        FakeNotifier,
                    >(
                        NOTIFIER_MANIFEST,
                        <FakeNotifier as bcode_plugin_sdk::RustPlugin>::component_registrations(),
                    )
                    .expect("fixture definition")
                }),
            ],
        )
        .expect("load fixture plugins");
        let state = Arc::new(state);
        state.share(&state);
        let root_session = state
            .sessions
            .create_session(Some("root".into()), std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        Self {
            root,
            state,
            root_session,
            cancel_state: TurnCancelState::default(),
        }
    }

    async fn resolve(
        &self,
        caller: SessionId,
        invocation_id: &str,
        operation: &str,
        payload: serde_json::Value,
    ) -> ToolInvocationServiceResolution {
        native_delegation::invocation(
            &self.state,
            native_delegation::Caller {
                session_id: caller,
                plugin_id: PLUGIN,
                invocation_id,
                cancel_state: &self.cancel_state,
            },
            bcode_tool::ToolInvocationServiceRequest {
                request_id: invocation_id.into(),
                invocation_id: invocation_id.into(),
                route_id: Some(native_delegation_contract::INTERFACE_ID_STR.into()),
                interface_id: native_delegation_contract::INTERFACE_ID_STR.into(),
                operation: operation.into(),
                payload: serde_json::json!({ "request": payload }),
            },
        )
        .await
    }

    pub async fn call<T: serde::de::DeserializeOwned>(
        &self,
        caller: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> T {
        match self.resolve(caller, "call", operation, payload).await {
            ToolInvocationServiceResolution::Responded { payload } => {
                serde_json::from_value(payload).unwrap()
            }
            other => panic!("{operation} failed: {other:?}"),
        }
    }

    pub async fn failure(
        &self,
        caller: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> String {
        match self.resolve(caller, "call", operation, payload).await {
            ToolInvocationServiceResolution::Failed { code, .. } => code,
            other => panic!("{operation} unexpectedly succeeded: {other:?}"),
        }
    }

    /// Delegate directly from `parent` and return the child.
    pub async fn delegate(
        &self,
        parent: SessionId,
        invocation_id: &str,
        prompt: &str,
    ) -> SessionId {
        let request = request(prompt);
        let child_id = request.child_id;
        match self
            .resolve(
                parent,
                invocation_id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await
        {
            ToolInvocationServiceResolution::Responded { payload } => {
                let _: NativeAdmissionResponse = serde_json::from_value(payload).unwrap();
            }
            other => panic!("delegate failed: {other:?}"),
        }
        child_id
    }

    pub async fn wait_all(&self, parent: SessionId, children: &[SessionId]) {
        let waited: NativeSummariesResponse = self
            .call(
                parent,
                native_delegation_contract::OP_WAIT.as_str(),
                serde_json::json!({
                    "session_ids": children,
                    "until": NativeWaitUntil::All,
                    "timeout_ms": 60_000,
                }),
            )
            .await;
        assert!(!waited.timed_out, "{waited:?}");
    }

    /// A coordinator that ran one real turn as a delegated child of the root session, so
    /// notifications have a turn whose context they can reuse.
    pub async fn coordinator(&self) -> SessionId {
        let child = self
            .delegate(self.root_session, "coordinator", "echo-all plan")
            .await;
        self.wait_all(self.root_session, &[child]).await;
        child
    }

    pub async fn enqueue(
        &self,
        parent: SessionId,
        tasks: Vec<NativeEnqueueTask>,
    ) -> NativeQueueResponse {
        self.call(
            parent,
            native_delegation_contract::OP_ENQUEUE.as_str(),
            serde_json::json!({"tasks": tasks, "default_concurrency": 4}),
        )
        .await
    }

    pub async fn dispatch(
        &self,
        parent: SessionId,
        payload: serde_json::Value,
    ) -> NativeQueueResponse {
        self.call(
            parent,
            native_delegation_contract::OP_DISPATCH.as_str(),
            payload,
        )
        .await
    }

    pub async fn queue(&self, parent: SessionId) -> NativeQueueResponse {
        self.call(
            parent,
            native_delegation_contract::OP_QUEUE.as_str(),
            serde_json::json!({}),
        )
        .await
    }
}

pub fn request(prompt: &str) -> NativeDelegateRequest {
    NativeDelegateRequest {
        child_id: SessionId::new(),
        title: Some("lane".into()),
        prompt: prompt.into(),
        agent: None,
        model: None,
        working_directory: None,
        worktree: false,
        create_worktree: None,
        permissions: SessionDelegationPermissions::Inherit,
        cancel_with_turn: false,
        notify_parent: true,
        limits: NativeDelegationLimits::default(),
    }
}

pub fn task(prompt: &str, key: &str, priority: i32, depends_on: &[&str]) -> NativeEnqueueTask {
    NativeEnqueueTask {
        request: request(prompt),
        key: Some(key.into()),
        priority,
        depends_on: depends_on.iter().map(|key| (*key).to_owned()).collect(),
        ledger_refs: vec![format!("outcome-{key}")],
    }
}

/// Keeps delegated work's fake text turns open until released: turns whose prompt names
/// `echo-all`, in the sessions it holds and their delegated children. Other turns, such as the
/// parent's notification turns, run as usual.
///
/// The fake provider holds a text turn while the hold file exists. Dropping this removes its
/// scratch directory, so no held turn outlives the test.
pub struct HeldFakeTurns {
    scratch: tempfile::TempDir,
}

impl HeldFakeTurns {
    /// Hold `session_id`'s turns.
    pub async fn hold(state: &ServerState, session_id: SessionId) -> Self {
        let scratch = tempfile::tempdir().expect("hold scratch");
        std::fs::write(scratch.path().join("hold"), b"").expect("hold file");
        let held = Self { scratch };
        held.also(state, session_id).await;
        held
    }

    /// Hold `session_id`'s turns too, under the same release.
    pub async fn also(&self, state: &ServerState, session_id: SessionId) {
        let hold = self.scratch.path().join("hold");
        let settings = BTreeMap::from([
            (
                "fake_turn_hold_file".to_owned(),
                hold.to_string_lossy().into_owned(),
            ),
            ("fake_turn_hold_marker".to_owned(), "echo-all".to_owned()),
        ]);
        state.session_model_selections.lock().await.insert(
            session_id,
            SessionModelSelection {
                provider_plugin_id: Some("bcode.fake-provider".into()),
                model_id: Some("fake-echo".into()),
                provider_context: bcode_model::ProviderRequestContext {
                    settings,
                    ..bcode_model::ProviderRequestContext::default()
                },
                ..SessionModelSelection::default()
            },
        );
    }

    /// Let every held turn, and every later one, finish.
    pub fn release(&self) {
        std::fs::remove_file(self.scratch.path().join("hold")).expect("release held turns");
    }
}

pub fn state_of(queue: &NativeQueueResponse, key: &str) -> DelegationTaskState {
    queue
        .tasks
        .iter()
        .find(|task| task.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("task {key} missing: {queue:?}"))
        .state
}

pub fn task_id(queue: &NativeQueueResponse, key: &str) -> SessionId {
    queue
        .tasks
        .iter()
        .find(|task| task.key.as_deref() == Some(key))
        .unwrap()
        .task_id
}

/// Dispatch notifications accepted by `session_id`, by idempotency key.
async fn dispatch_notifications(state: &ServerState, session_id: SessionId) -> Vec<String> {
    let history = state.sessions.session_history(session_id).await.unwrap();
    let mut keys = Vec::new();
    for event in history {
        if let SessionEventKind::SubmissionAccepted { submission } = event.kind
            && let Some(TurnOrigin {
                correlation_id: Some(key),
                ..
            }) = submission.admission.origin
            && key.starts_with("queue:")
        {
            keys.push(key);
        }
    }
    keys
}

pub async fn wait_for<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !condition().await {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub fn limits() -> NativeDelegationLimits {
    NativeDelegationLimits::default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One scenario: a held lane, priority order and start reports.
async fn queued_tasks_start_by_priority_within_the_target_and_report_each_start_once() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let held = HeldFakeTurns::hold(&fixture.state, parent).await;
    // Paused while enqueuing, so the start order depends only on priority.
    let paused = fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "target_concurrency": 1, "limits": limits()}),
        )
        .await;
    assert!(paused.paused);
    let queued = fixture
        .enqueue(
            parent,
            vec![
                task("echo-all low", "low", 0, &[]),
                task("echo-all high", "high", 5, &[]),
                task("echo-all mid", "mid", 1, &[]),
            ],
        )
        .await;
    assert_eq!(queued.enqueued.len(), 3);
    assert!(
        queued
            .tasks
            .iter()
            .all(|task| task.state == DelegationTaskState::Queued)
    );
    // Listed in dispatch order.
    let keys = queued
        .tasks
        .iter()
        .map(|task| task.key.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(keys, ["high", "mid", "low"]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        native_delegation::active_children(&fixture.state, parent, parent, 32)
            .await
            .unwrap(),
        0,
        "a paused queue starts nothing"
    );

    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": false, "limits": limits()}),
        )
        .await;
    // While the first child is held, the single lane admits nothing else.
    wait_for("the highest-priority task starts", || async {
        state_of(&fixture.queue(parent).await, "high") == DelegationTaskState::Started
    })
    .await;
    wait_for("the dispatch pass settles", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    let queue = fixture.queue(parent).await;
    assert_eq!(queue.active_children, 1);
    assert_eq!(state_of(&queue, "mid"), DelegationTaskState::Queued);
    assert_eq!(state_of(&queue, "low"), DelegationTaskState::Queued);
    held.release();
    let mut started_order: Vec<&str> = vec!["high"];
    let mut peak_active = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while started_order.len() < 3 {
        assert!(std::time::Instant::now() < deadline, "tasks did not start");
        let queue = fixture.queue(parent).await;
        for key in ["high", "mid", "low"] {
            if state_of(&queue, key) == DelegationTaskState::Started
                && !started_order.contains(&key)
            {
                started_order.push(key);
            }
        }
        peak_active = peak_active.max(queue.active_children);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(started_order, ["high", "mid", "low"]);
    assert!(
        peak_active <= 1,
        "target concurrency 1 exceeded: {peak_active}"
    );

    // A started task is an ordinary delegated child started on the enqueuing plugin's behalf.
    let queue = fixture.queue(parent).await;
    let high = task_id(&queue, "high");
    let (recorded_parent, intent) = native_delegation::delegation_intent(&fixture.state, high)
        .await
        .unwrap()
        .expect("delegation intent");
    assert_eq!(recorded_parent, parent);
    assert_eq!(intent.producer_plugin_id, PLUGIN);
    assert_eq!(intent.invocation_id, format!("queue:{high}"));
    assert_eq!(intent.delegating_turn_id, None);

    // Each start is reported once, with a key naming the task and its attempt.
    let children = queue
        .tasks
        .iter()
        .map(|task| task.task_id)
        .collect::<Vec<_>>();
    fixture.wait_all(parent, &children).await;
    wait_for("three start notifications", || async {
        dispatch_notifications(&fixture.state, parent).await.len() >= 3
    })
    .await;
    // A recheck (as after a daemon restart) delivers nothing again.
    delegation_queue::recheck(&fixture.state, parent).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut keys = dispatch_notifications(&fixture.state, parent).await;
    keys.sort();
    let mut expected = children
        .iter()
        .map(|child| format!("queue:{child}:0:{}", DispatchEvent::Started.as_str()))
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(keys, expected);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One scenario: cancellation, interruption and requeueing.
async fn dependencies_wait_for_settlement_and_block_when_they_fail_or_are_cancelled() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // The first task's child stays active until it is interrupted.
    let _held = HeldFakeTurns::hold(&fixture.state, parent).await;
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "target_concurrency": 4, "limits": limits()}),
        )
        .await;
    let queued = fixture
        .enqueue(
            parent,
            vec![
                task("echo-all first", "first", 0, &[]),
                task("echo-all after", "after", 0, &["first"]),
                task("echo-all dropped", "dropped", 0, &[]),
                task("echo-all orphan", "orphan", 0, &["dropped"]),
                task("echo-all chained", "chained", 0, &["orphan"]),
            ],
        )
        .await;
    // Cancelling a dependency blocks its dependents, transitively, once dispatch evaluates.
    let cancelled: NativeQueueResponse = fixture
        .call(
            parent,
            native_delegation_contract::OP_DEQUEUE.as_str(),
            serde_json::json!({"tasks": ["dropped"], "action": "cancel"}),
        )
        .await;
    assert_eq!(
        state_of(&cancelled, "dropped"),
        DelegationTaskState::Cancelled
    );
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": false, "limits": limits()}),
        )
        .await;
    wait_for("dependents of a cancelled task are blocked", || async {
        let queue = fixture.queue(parent).await;
        state_of(&queue, "orphan") == DelegationTaskState::Blocked
            && state_of(&queue, "chained") == DelegationTaskState::Blocked
            && state_of(&queue, "first") == DelegationTaskState::Started
    })
    .await;
    let queue = fixture.queue(parent).await;
    let orphan = queue
        .tasks
        .iter()
        .find(|task| task.key.as_deref() == Some("orphan"))
        .unwrap();
    assert!(
        orphan
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("dependency dropped was cancelled")),
        "{orphan:?}"
    );
    // The dependent waits while its dependency runs.
    assert_eq!(state_of(&queue, "after"), DelegationTaskState::Queued);

    // Interrupting the dependency's child blocks the dependent instead of starting it.
    let first = task_id(&queued, "first");
    let _: serde_json::Value = fixture
        .call(
            parent,
            native_delegation_contract::OP_INTERRUPT.as_str(),
            serde_json::json!({"session_id": first}),
        )
        .await;
    wait_for(
        "the dependent of an interrupted child is blocked",
        || async {
            state_of(&fixture.queue(parent).await, "after") == DelegationTaskState::Blocked
        },
    )
    .await;
    wait_for("blocked tasks are reported", || async {
        let keys = dispatch_notifications(&fixture.state, parent).await;
        ["orphan", "chained", "after"].iter().all(|key| {
            let id = task_id(&queued, key);
            keys.contains(&format!("queue:{id}:0:blocked"))
        })
    })
    .await;

    // Reprioritizing a blocked task returns it to the queue; its dependency is still failed,
    // so it is blocked again and reported for its new attempt.
    let requeued: NativeQueueResponse = fixture
        .call(
            parent,
            native_delegation_contract::OP_DEQUEUE.as_str(),
            serde_json::json!({"tasks": ["after"], "action": "reprioritize", "priority": 9}),
        )
        .await;
    assert_eq!(requeued.skipped, Vec::new());
    let after = task_id(&queued, "after");
    wait_for("the requeued task is reported blocked again", || async {
        dispatch_notifications(&fixture.state, parent)
            .await
            .contains(&format!("queue:{after}:1:blocked"))
    })
    .await;
    // Started tasks cannot be dequeued, and unknown references are reported.
    let skipped: NativeQueueResponse = fixture
        .call(
            parent,
            native_delegation_contract::OP_DEQUEUE.as_str(),
            serde_json::json!({"tasks": ["first", "missing"], "action": "cancel"}),
        )
        .await;
    assert_eq!(skipped.skipped.len(), 2);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhausted_delegation_limits_keep_tasks_queued_until_a_child_settles() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let held = HeldFakeTurns::hold(&fixture.state, parent).await;
    // A child delegated directly takes the only slot the tasks' limits allow.
    let direct = fixture.delegate(parent, "direct", "echo-all direct").await;
    let mut limited = task("echo-all limited", "limited", 0, &[]);
    limited.request.limits.max_active_children = 1;
    let queued = fixture.enqueue(parent, vec![limited]).await;
    wait_for("the pass evaluated the queue", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    assert_eq!(
        state_of(&fixture.queue(parent).await, "limited"),
        DelegationTaskState::Queued
    );
    // Queued work the dispatcher may still start counts as daemon work.
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 1);

    // The direct child's settlement frees the slot and starts the task.
    held.release();
    fixture.wait_all(parent, &[direct]).await;
    wait_for("the queued task starts once the slot is free", || async {
        state_of(&fixture.queue(parent).await, "limited") == DelegationTaskState::Started
    })
    .await;
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 0);
    let limited = task_id(&queued, "limited");
    fixture.wait_all(parent, &[limited]).await;
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unavailable_account_keeps_tasks_queued_until_it_works_again() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let selection = crate::session_model_selection(&fixture.state, parent).await;
    let mut pinned = selection.clone();
    pinned.provider_context.account_reference = Some("work".into());
    let select = |selection| async {
        fixture
            .state
            .session_model_selections
            .lock()
            .await
            .insert(parent, selection);
    };
    select(pinned).await;
    let queued = fixture
        .enqueue(
            parent,
            vec![
                task("echo-all first", "first", 0, &[]),
                task("echo-all second", "second", 0, &["first"]),
            ],
        )
        .await;
    let first = task_id(&queued, "first");
    let deferrals = || async {
        dispatch_notifications(&fixture.state, parent)
            .await
            .into_iter()
            .filter(|key| key.starts_with(&format!("queue:{first}:0:deferred:")))
            .count()
    };
    wait_for("the deferral is reported", || async {
        deferrals().await == 1
    })
    .await;
    let queue = fixture.queue(parent).await;
    for key in ["first", "second"] {
        assert_eq!(state_of(&queue, key), DelegationTaskState::Queued);
    }

    // Nothing but the dispatcher's own retry follows.
    select(selection).await;
    wait_for("both tasks start", || async {
        state_of(&fixture.queue(parent).await, "second") == DelegationTaskState::Started
    })
    .await;
    assert_eq!(deferrals().await, 1, "one report per episode");
    fixture
        .wait_all(parent, &[first, task_id(&queued, "second")])
        .await;
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One scenario: an episode of low space and its recovery.
async fn low_disk_space_keeps_worktree_tasks_queued_and_notifies_once_per_episode() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let fixture = Fixture::new().await;
    let repository = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "initial"][..],
    ] {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=bcode",
                "-c",
                "user.email=bcode@example.com",
            ])
            .args(args)
            .current_dir(repository.path())
            .status()
            .unwrap();
        assert!(status.success());
    }
    let repo_root = fixture
        .state
        .sessions
        .create_session(
            Some("repo root".into()),
            repository.path().canonicalize().unwrap(),
        )
        .await
        .unwrap()
        .id;
    let parent = fixture
        .delegate(repo_root, "coordinator", "echo-all plan")
        .await;
    fixture.wait_all(repo_root, &[parent]).await;

    fixture.state.disk_space.set_fixed(Some(GIB));
    let mut wide = task("echo-all wide", "wide", 0, &[]);
    wide.request.create_worktree = Some(bcode_session_models::delegation::NativeWorktreeCreation {
        name: "wide".into(),
    });
    let queued = fixture.enqueue(parent, vec![wide]).await;
    let wide = task_id(&queued, "wide");
    let deferrals = || async {
        dispatch_notifications(&fixture.state, parent)
            .await
            .into_iter()
            .filter(|key| key.starts_with(&format!("queue:{wide}:0:deferred:")))
            .count()
    };
    wait_for("the deferral is reported", || async {
        deferrals().await == 1
    })
    .await;
    wait_for("the pass ended", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    // The task stays queued, not blocked, and nothing was created.
    let queue = fixture.queue(parent).await;
    assert_eq!(state_of(&queue, "wide"), DelegationTaskState::Queued);
    assert!(queue.tasks[0].reason.is_none(), "{queue:?}");
    assert!(!repository.path().join(".bcode").join("worktrees").exists());
    // Waiting for space does not keep the daemon alive, but the next startup retries it.
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 0);
    assert_eq!(delegation_queue::marked(&fixture.state), vec![parent]);

    // Retrying while space stays low reports nothing new.
    fixture
        .dispatch(parent, serde_json::json!({"limits": limits()}))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    wait_for("the retry ended", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    assert_eq!(
        state_of(&fixture.queue(parent).await, "wide"),
        DelegationTaskState::Queued
    );
    assert_eq!(deferrals().await, 1);

    // Once space is freed, any harness.dispatch call starts the task.
    fixture.state.disk_space.set_fixed(Some(5 * GIB));
    fixture
        .dispatch(parent, serde_json::json!({"limits": limits()}))
        .await;
    wait_for("the task starts once space is free", || async {
        state_of(&fixture.queue(parent).await, "wide") == DelegationTaskState::Started
    })
    .await;
    assert!(repository.path().join(".bcode").join("worktrees").is_dir());
    fixture.wait_all(parent, &[wide]).await;
    wait_for("the start is reported", || async {
        dispatch_notifications(&fixture.state, parent)
            .await
            .contains(&format!("queue:{wide}:0:started"))
    })
    .await;
    assert_eq!(deferrals().await, 1);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_queues_do_not_keep_the_daemon_alive() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // A reservation stands in for a running child, so the task waits with no turn running.
    let reservation = fixture
        .state
        .delegation_reservations
        .reserve_for_test(parent, SessionId::new());
    let mut waiting = task("echo-all waiting", "waiting", 0, &[]);
    waiting.request.limits.max_active_children = 1;
    fixture.enqueue(parent, vec![waiting]).await;
    wait_for("the pass evaluated the queue", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 1);
    assert_eq!(delegation_queue::marked(&fixture.state), vec![parent]);
    wait_for("idle shutdown waits for dispatchable work", || async {
        fixture
            .state
            .idle_shutdown_blocker()
            .await
            .is_some_and(|blocker| blocker.contains("queued delegation work"))
    })
    .await;
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "limits": limits()}),
        )
        .await;
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 0);
    assert_eq!(delegation_queue::marked(&fixture.state), Vec::new());
    drop(reservation);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_requests_are_validated_and_identical_retries_reuse_tasks() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "limits": limits()}),
        )
        .await;
    let first = task("echo-all a", "a", 0, &[]);
    let queued = fixture.enqueue(parent, vec![first.clone()]).await;
    assert_eq!(queued.target_concurrency, 4);
    // An identical retry reuses the task rather than adding another.
    let retried = fixture.enqueue(parent, vec![first]).await;
    assert_eq!(retried.tasks.len(), 1);
    assert_eq!(retried.enqueued, queued.enqueued);
    let payload = |tasks: Vec<NativeEnqueueTask>| serde_json::json!({"tasks": tasks});
    assert_eq!(
        fixture
            .failure(
                parent,
                native_delegation_contract::OP_ENQUEUE.as_str(),
                payload(vec![task("echo-all b", "b", 0, &["unknown"])]),
            )
            .await,
        "native_delegation_invalid_request"
    );
    assert_eq!(
        fixture
            .failure(
                parent,
                native_delegation_contract::OP_ENQUEUE.as_str(),
                payload(vec![task("echo-all c", "a", 0, &[])]),
            )
            .await,
        "native_delegation_conflict"
    );
    let mut cancelling = task("echo-all d", "d", 0, &[]);
    cancelling.request.cancel_with_turn = true;
    assert_eq!(
        fixture
            .failure(
                parent,
                native_delegation_contract::OP_ENQUEUE.as_str(),
                payload(vec![cancelling]),
            )
            .await,
        "native_delegation_invalid_request"
    );
    let narrow = NativeDelegationLimits {
        max_active_children: 2,
        ..limits()
    };
    assert_eq!(
        fixture
            .failure(
                parent,
                native_delegation_contract::OP_DISPATCH.as_str(),
                serde_json::json!({"target_concurrency": 3, "limits": narrow}),
            )
            .await,
        "native_delegation_invalid_request"
    );
    // Dependencies on tasks earlier in the same request are accepted.
    let chained = fixture
        .enqueue(
            parent,
            vec![
                task("echo-all e", "e", 0, &["a"]),
                task("echo-all f", "f", 0, &["e"]),
            ],
        )
        .await;
    assert_eq!(chained.tasks.len(), 3);
    let current = delegation_queue::current(&fixture.state, parent)
        .await
        .unwrap();
    assert!(current.paused);
    assert!(
        current
            .tasks
            .iter()
            .all(|task| task.ledger_refs.len() == 1 && task.request_sequence.is_some())
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinators_without_a_queue_delegate_exactly_as_before() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let child = fixture.delegate(parent, "plain", "echo-all plain").await;
    fixture.wait_all(parent, &[child]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    wait_for("the settlement trigger finds no queue", || async {
        !delegation_queue::pass_running(&fixture.state, parent)
    })
    .await;
    let history = fixture
        .state
        .sessions
        .session_history(parent)
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|event| matches!(event.kind, SessionEventKind::DelegationQueueChanged { .. })),
        "no queue state is written for a coordinator that never queued"
    );
    assert_eq!(
        dispatch_notifications(&fixture.state, parent).await,
        Vec::<String>::new()
    );
    assert_eq!(fixture.state.delegation_queues.dispatchable_count(), 0);
    let queue = fixture.queue(parent).await;
    assert_eq!(queue.target_concurrency, 0);
    assert_eq!(queue.tasks, Vec::new());
    drop(fixture);
}

/// A queue persisted by a daemon that stopped before dispatching it, as the next daemon finds
/// it at startup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_recheck_dispatches_a_queue_a_stopped_daemon_left() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let request = request("echo-all recovered");
    let task_id = request.child_id;
    let mut queue = DelegationQueue::new(2);
    queue.tasks.push(DelegationQueueTask {
        task_id,
        key: Some("recovered".into()),
        title: None,
        priority: 0,
        order: 0,
        depends_on: Vec::new(),
        ledger_refs: Vec::new(),
        producer_plugin_id: PLUGIN.into(),
        state: DelegationTaskState::Queued,
        reason: None,
        attempt: 0,
        request_sequence: None,
    });
    queue.next_order = 1;
    fixture
        .state
        .sessions
        .append_event(
            parent,
            SessionEventKind::DelegationQueueChanged {
                queue: Box::new(queue),
                requests: vec![DelegationQueuedRequest { task_id, request }],
            },
        )
        .await
        .unwrap();
    delegation_queue::recheck(&fixture.state, parent).await;
    wait_for("the recovered task starts", || async {
        state_of(&fixture.queue(parent).await, "recovered") == DelegationTaskState::Started
    })
    .await;
    wait_for("its start is reported", || async {
        dispatch_notifications(&fixture.state, parent)
            .await
            .contains(&format!("queue:{task_id}:0:started"))
    })
    .await;
    fixture.wait_all(parent, &[task_id]).await;
    drop(fixture);
}

/// A daemon leaves a coordinator with one queued task and releases its session cleanly; returns
/// the session store, the coordinator and the task.
async fn queue_and_release_cleanly() -> (tempfile::TempDir, SessionId, SessionId) {
    let first = Fixture::new().await;
    let parent = first.coordinator().await;
    // A reservation stands in for a running child, so the task stays queued.
    let reservation = first
        .state
        .delegation_reservations
        .reserve_for_test(parent, SessionId::new());
    let mut waiting = task("echo-all after restart", "waiting", 0, &[]);
    waiting.request.limits.max_active_children = 1;
    let queued = first.enqueue(parent, vec![waiting]).await;
    let task_id = task_id(&queued, "waiting");
    wait_for("the pass evaluated the queue", || async {
        !delegation_queue::pass_running(&first.state, parent)
    })
    .await;
    assert_eq!(
        state_of(&first.queue(parent).await, "waiting"),
        DelegationTaskState::Queued
    );
    drop(reservation);
    wait_for("the daemon releases the session cleanly", || async {
        matches!(
            first.state.sessions.release_session_ownership(parent).await,
            Ok(bcode_session::SessionOwnershipRelease::Released
                | bcode_session::SessionOwnershipRelease::AlreadyUnowned)
        )
    })
    .await;
    let _ = first
        .state
        .sessions
        .release_session_ownership(first.root_session)
        .await;
    (first.root, parent, task_id)
}

/// A queue whose session a daemon released cleanly (no orphan recovery picks it up) is
/// dispatched by the next daemon's startup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_dispatches_queues_of_sessions_released_cleanly() {
    let (root, parent, task_id) = Box::pin(queue_and_release_cleanly()).await;
    let second = Fixture::at(root).await;
    assert_eq!(delegation_queue::marked(&second.state), vec![parent]);
    delegation_queue::recover(&second.state).await;
    wait_for("the queued task starts after the restart", || async {
        state_of(&second.queue(parent).await, "waiting") == DelegationTaskState::Started
    })
    .await;
    second.wait_all(parent, &[task_id]).await;
    wait_for("the drained queue is no longer marked", || async {
        delegation_queue::marked(&second.state).is_empty()
    })
    .await;
    drop(second);
}

/// A marker of a session deleted while no daemon ran is removed at startup.
#[tokio::test]
async fn startup_removes_markers_of_missing_sessions() {
    let fixture = Fixture::new().await;
    let missing = SessionId::new();
    let dir = fixture
        .state
        .sessions
        .session_store_root()
        .unwrap()
        .join("delegation-queues");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(missing.to_string()),
        serde_json::json!({"version": 1, "session_id": missing}).to_string(),
    )
    .unwrap();
    assert_eq!(delegation_queue::marked(&fixture.state), vec![missing]);
    delegation_queue::recover(&fixture.state).await;
    assert_eq!(delegation_queue::marked(&fixture.state), Vec::new());
    drop(fixture);
}

#[tokio::test]
async fn queues_survive_reopening_the_session_store() {
    let root = tempfile::tempdir().unwrap();
    let mut queue = DelegationQueue::new(3);
    queue.paused = true;
    let session = {
        let sessions = SessionManager::persistent(root.path()).unwrap();
        let session = sessions
            .create_session(Some("coordinator".into()), std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        sessions
            .append_event(
                session,
                SessionEventKind::DelegationQueueChanged {
                    queue: Box::new(queue.clone()),
                    requests: Vec::new(),
                },
            )
            .await
            .unwrap();
        sessions.release_session_ownership(session).await.unwrap();
        session
    };
    let reopened = SessionManager::persistent(root.path()).unwrap();
    let event = reopened
        .latest_event_of_type(session, "delegation_queue_changed")
        .await
        .unwrap()
        .expect("queue event");
    match event.kind {
        SessionEventKind::DelegationQueueChanged { queue: read, .. } => {
            assert_eq!(*read, queue);
        }
        other => panic!("unexpected event {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One scenario: a task followed from queued to each end state.
async fn waits_and_results_follow_queued_tasks_until_they_settle_block_or_are_cancelled() {
    use bcode_session_models::delegation::NativeChildStatus;
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "target_concurrency": 4, "limits": limits()}),
        )
        .await;
    let queued = fixture
        .enqueue(
            parent,
            vec![
                task("echo-all lane", "lane", 0, &[]),
                task("echo-all dropped", "dropped", 0, &[]),
                task("echo-all orphan", "orphan", 0, &["dropped"]),
            ],
        )
        .await;
    let lane = task_id(&queued, "lane");
    let dropped = task_id(&queued, "dropped");
    let orphan = task_id(&queued, "orphan");

    // A queued task's ID names the child it will start; before that it reports as queued.
    let result: NativeSummariesResponse = fixture
        .call(
            parent,
            native_delegation_contract::OP_RESULT.as_str(),
            serde_json::json!({"session_ids": [lane, dropped]}),
        )
        .await;
    assert!(
        result
            .children
            .iter()
            .all(|child| child.status == NativeChildStatus::Queued),
        "{result:?}"
    );
    assert_eq!(result.children[0].session_id, lane);
    assert_eq!(result.children[0].title.as_deref(), Some("lane"));
    // A wait keeps waiting while the task stays queued.
    let waited: NativeSummariesResponse = fixture
        .call(
            parent,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({"session_ids": [lane], "timeout_ms": 300}),
        )
        .await;
    assert!(waited.timed_out, "{waited:?}");
    assert_eq!(waited.children[0].status, NativeChildStatus::Queued);

    // A task cancelled while a wait follows it returns as cancelled.
    let wait_operation = native_delegation_contract::OP_WAIT;
    let (waited, ()) = tokio::join!(
        fixture.call::<NativeSummariesResponse>(
            parent,
            wait_operation.as_str(),
            serde_json::json!({"session_ids": [dropped], "timeout_ms": 30_000}),
        ),
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _: NativeQueueResponse = fixture
                .call(
                    parent,
                    native_delegation_contract::OP_DEQUEUE.as_str(),
                    serde_json::json!({"tasks": ["dropped"], "action": "cancel"}),
                )
                .await;
        }
    );
    assert!(!waited.timed_out, "{waited:?}");
    assert_eq!(waited.children[0].status, NativeChildStatus::Cancelled);

    // Resuming dispatch: the queued task starts and its child settles, while the dependent of
    // the cancelled task becomes blocked and returns with the reason.
    let wait_operation = native_delegation_contract::OP_WAIT;
    let (waited, ()) = tokio::join!(
        fixture.call::<NativeSummariesResponse>(
            parent,
            wait_operation.as_str(),
            serde_json::json!({
                "session_ids": [lane, orphan],
                "until": NativeWaitUntil::All,
                "timeout_ms": 60_000,
            }),
        ),
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = fixture
                .dispatch(
                    parent,
                    serde_json::json!({"paused": false, "limits": limits()}),
                )
                .await;
        }
    );
    assert!(!waited.timed_out, "{waited:?}");
    assert_eq!(waited.children[0].session_id, lane);
    assert_eq!(waited.children[0].status, NativeChildStatus::Settled);
    assert_eq!(waited.children[1].status, NativeChildStatus::Blocked);
    assert!(
        waited.children[1]
            .failure
            .as_deref()
            .is_some_and(|reason| reason.contains("dependency dropped was cancelled")),
        "{waited:?}"
    );

    // Only the caller's own queue is consulted: another session cannot name these tasks.
    assert_eq!(
        fixture
            .failure(
                fixture.root_session,
                native_delegation_contract::OP_WAIT.as_str(),
                serde_json::json!({"session_ids": [orphan], "timeout_ms": 100}),
            )
            .await,
        "native_delegation_not_found"
    );
    assert_eq!(
        fixture
            .failure(
                fixture.root_session,
                native_delegation_contract::OP_RESULT.as_str(),
                serde_json::json!({"session_ids": [orphan]}),
            )
            .await,
        "native_delegation_not_found"
    );
    // An ID that is neither a child nor a task of the caller's queue is unknown.
    assert_eq!(
        fixture
            .failure(
                parent,
                native_delegation_contract::OP_RESULT.as_str(),
                serde_json::json!({"session_ids": [SessionId::new()]}),
            )
            .await,
        "native_delegation_not_found"
    );
    drop(fixture);
}
