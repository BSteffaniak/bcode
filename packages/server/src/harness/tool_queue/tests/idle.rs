//! An idle queue waits in the plugin and for changes of its grant instead of asking repeatedly.
#![expect(
    clippy::significant_drop_tightening,
    reason = "an installed queue lives as long as its test"
)]
use super::*;
use bcode_plugin::StaticBundledPlugin;
use bcode_plugin_sdk::harness::{ToolQueueAttempt, ToolQueueSignal, hold_tool_queue_drain};
use bcode_session_models::external_harness::{
    ExternalHarnessLifetime, ExternalHarnessRecovery, ExternalHarnessRequest,
    ExternalHarnessTransportRelease,
};
use std::collections::VecDeque;

macro_rules! manifest {
    ($concurrency:literal) => {
        concat!(
            r#"
id = "test.bypass-queue"
name = "Held queue fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "harness/v1"
name = "Native lifecycle"
[[services]]
class = "service"
interface_id = "harness-tool-queue/v1"
name = "Host queue"
[[services]]
class = "service"
interface_id = "harness-recovery/v1"
name = "Recovery"
[managed_tools]
bridge_tool_prefix = "mcp__bcode-tools__"
[concurrency]
type = ""#,
            $concurrency,
            r#""
[runtime]
type = "native"
abi_version = 5
library = "unused-held-queue-fixture"
"#
        )
    };
}
const CONCURRENT: &str = manifest!("concurrent");
const EXCLUSIVE: &str = manifest!("exclusive");

/// The native side of every session's queue, by session. Tests run in one process.
static NATIVE: std::sync::Mutex<BTreeMap<String, NativeQueue>> =
    std::sync::Mutex::new(BTreeMap::new());

#[derive(Default)]
struct NativeQueue {
    scope: Option<ManagedToolQueueScope>,
    changed: ToolQueueSignal,
    queued: VecDeque<ManagedToolRequest>,
    /// `wait_millis` of every drain the host sent.
    drains: Vec<u32>,
    completed: Vec<ManagedToolResponse>,
    /// How long the plugin needs for a drain.
    drain_takes: Duration,
    /// How long the plugin holds the response to an answered preparation, which it took at once.
    prepared_takes: Duration,
    /// Answers whose response the plugin holds now, and the most there were at once.
    completing: usize,
    most_completing: usize,
}

fn inspect(id: &str) -> ManagedToolRequest {
    ManagedToolRequest {
        version: MANAGED_TOOL_BRIDGE_VERSION,
        request_id: id.into(),
        operation: ManagedToolOperation::Inspect {
            invocation_id: id.into(),
        },
    }
}

fn native<T>(session: &str, look: impl FnOnce(&mut NativeQueue) -> T) -> T {
    look(NATIVE.lock().unwrap().entry(session.into()).or_default())
}

#[derive(Default)]
struct HeldQueuePlugin(BypassQueuePlugin);

impl Plugin for HeldQueuePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Harness>()
            .provide::<dyn tool_queue_contract::v1::HarnessToolQueue>()
            .provide::<dyn bcode_harness_models::recovery_contract::v1::HarnessRecovery>();
    }
}
harness_provider!(HeldQueuePlugin, serve);
tool_queue_provider!(HeldQueuePlugin, serve_queue);

impl bcode_harness_models::recovery_contract::v1::HarnessRecovery for HeldQueuePlugin {
    fn prepare_resume(
        &self,
        _cx: &Call,
        request: bcode_harness_models::HarnessRecoveryRequest,
    ) -> impl Future<Output = author::Result<bcode_harness_models::HarnessRecoveryResponse>> {
        let bcode_harness_models::HarnessRecoveryRequestKind::PrepareResume { request: open } =
            request.kind
        else {
            return std::future::ready(Err(author::Error::service(
                "invalid",
                "expected prepare_resume",
            )));
        };
        std::future::ready(Ok(bcode_harness_models::HarnessRecoveryResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
            kind: bcode_harness_models::HarnessRecoveryResponseKind::ResumeValidated {
                request: open,
            },
        }))
    }

    fn release_transport(
        &self,
        _cx: &Call,
        request: bcode_harness_models::HarnessRecoveryRequest,
    ) -> impl Future<Output = author::Result<bcode_harness_models::HarnessRecoveryResponse>> {
        let bcode_harness_models::HarnessRecoveryRequestKind::ReleaseTransport { request: control } =
            request.kind
        else {
            return std::future::ready(Err(author::Error::service(
                "invalid",
                "expected release_transport",
            )));
        };
        std::future::ready(Ok(bcode_harness_models::HarnessRecoveryResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id,
            kind: bcode_harness_models::HarnessRecoveryResponseKind::TransportReleased {
                target: control.target,
                mutation_id: control.mutation_id,
                reap_id: "reaped-idle-repair".into(),
            },
        }))
    }
}

impl HeldQueuePlugin {
    fn serve(
        &self,
        cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> impl Future<Output = author::Result<HarnessServiceResponse>> + Send + use<> {
        self.0.serve(cx, operation, request)
    }

    #[expect(
        clippy::unused_self,
        reason = "the provider macro calls it as a method"
    )]
    fn serve_queue(
        &self,
        cx: &Call,
        _operation: &str,
        request: ManagedToolQueueRequest,
    ) -> impl Future<Output = author::Result<ManagedToolQueueResponse>> + Send + use<> {
        let cancellation = cx.cancellation().cloned().unwrap_or_default();
        let takes = match &request {
            ManagedToolQueueRequest::Drain { scope, wait_millis } => {
                native(&scope.session_id, |queue| {
                    queue.drains.push(*wait_millis);
                    queue.drain_takes
                })
            }
            _ => Duration::ZERO,
        };
        async move {
            tokio::time::sleep(takes).await;
            // Held until the queue changes; the host cancels it when it stops the queue.
            let response = hold_tool_queue_drain(
                || std::future::ready(Ok(answer(&request))),
                std::future::pending(),
                &cancellation,
            )
            .await;
            if let ManagedToolQueueRequest::Complete { scope, response } = &request {
                let prepared = response.request_id.starts_with("prepare-");
                let takes = native(&scope.session_id, |queue| {
                    queue.completing += 1;
                    queue.most_completing = queue.most_completing.max(queue.completing);
                    if prepared {
                        queue.prepared_takes
                    } else {
                        Duration::ZERO
                    }
                });
                tokio::time::sleep(takes).await;
                native(&scope.session_id, |queue| queue.completing -= 1);
            }
            response
        }
    }
}

fn answer(request: &ManagedToolQueueRequest) -> ToolQueueAttempt {
    native(&request.scope().session_id, |queue| {
        let changes = queue.changed.wait();
        let bound = queue.scope.as_ref() == Some(request.scope());
        let response = match request {
            ManagedToolQueueRequest::Bind { scope } => {
                queue.scope = Some(scope.clone());
                ManagedToolQueueResponse::Bound
            }
            ManagedToolQueueRequest::Revoke { .. } => {
                if bound {
                    queue.scope = None;
                    queue.changed.notify();
                }
                ManagedToolQueueResponse::Revoked
            }
            ManagedToolQueueRequest::Drain { .. } if bound => ManagedToolQueueResponse::Requests {
                requests: queue.queued.drain(..).collect(),
            },
            ManagedToolQueueRequest::Complete { response, .. } if bound => {
                queue.completed.push(response.clone());
                // A completed preparation queues its invocation at once.
                if let Some(call) = response.request_id.strip_prefix("prepare-") {
                    queue.queued.push_back(inspect(&format!("invoke-{call}")));
                    queue.changed.notify();
                }
                ManagedToolQueueResponse::Completed
            }
            _ => ManagedToolQueueResponse::Rejected,
        };
        ToolQueueAttempt::new(response, request.wait_millis(), Some(changes))
    })
}

macro_rules! held_queue_plugin {
    ($manifest:expr) => {
        StaticBundledPlugin::from_definition($manifest, || {
            fixture_definition!(
                HeldQueuePlugin,
                $manifest,
                [
                    (
                        bcode_harness_models::contract::SERVICE_DESCRIPTOR,
                        bcode_harness_models::bpdl::SERVICE_PACKAGES
                    ),
                    (
                        bcode_harness_models::tool_queue_contract::SERVICE_DESCRIPTOR,
                        bcode_harness_models::bpdl::SERVICE_PACKAGES
                    ),
                    (
                        bcode_harness_models::recovery_contract::SERVICE_DESCRIPTOR,
                        bcode_harness_models::bpdl::SERVICE_PACKAGES
                    )
                ]
            )
        })
    };
}

fn submit_call(
    session: SessionId,
    instance: &HarnessInstance,
    target: HarnessSessionTarget,
) -> ManagedSessionCall {
    ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "submit".into(),
            instance: instance.clone(),
            kind: HarnessRequestKind::Submit {
                target,
                submission: HarnessSubmission {
                    submission_id: "submit".into(),
                    attempt_id: "submit-attempt".into(),
                    session_id: session.to_string(),
                    generation: 1,
                    text: "hello".into(),
                    placement: HarnessPlacement::NextTurn,
                },
            },
        },
    }
}

/// A session with an installed queue.
struct Installed {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    host: ToolQueueHost,
    /// Whose authority the queue runs under.
    caller: ManagedCaller,
    session: SessionId,
    instance: HarnessInstance,
}

impl Installed {
    async fn new(plugin: StaticBundledPlugin) -> Self {
        let (root, state, client, session, instance, target) =
            Box::pin(queue_fixture(plugin)).await;
        let submit = submit_call(session, &instance, target);
        let host = ToolQueueHost::default();
        let caller = ManagedCaller::Client(client);
        host.install(&state, &caller, &submit)
            .await
            .unwrap()
            .expect("queue installed");
        Self {
            root,
            state,
            host,
            caller,
            session,
            instance,
        }
    }

    /// A child's queue, under the authority of the parent session that delegated to it.
    async fn delegated() -> (Self, SessionId) {
        let (root, state, parent, session, instance, target) =
            Box::pin(delegated_queue_fixture(held_queue_plugin!(CONCURRENT))).await;
        let caller = ManagedCaller::Invocation {
            session_id: parent,
            plugin_id: "bcode.harness".into(),
            invocation_id: "delegate-call".into(),
        };
        let host = ToolQueueHost::default();
        host.install(&state, &caller, &submit_call(session, &instance, target))
            .await
            .unwrap()
            .expect("delegated queue installed");
        let installed = Self {
            root,
            state,
            host,
            caller,
            session,
            instance,
        };
        (installed, parent)
    }

    fn native<T>(&self, look: impl FnOnce(&mut NativeQueue) -> T) -> T {
        native(&self.session.to_string(), look)
    }

    /// Wait until the native queue satisfies `reached`. The limit only ends a failed test; it is
    /// below the interval at which an idle grant is checked without an announced change.
    async fn until(&self, what: &str, reached: impl Fn(&NativeQueue) -> bool + Send + Sync) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !self.native(|queue| reached(queue)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("queue never reached: {what}"));
    }

    async fn until_drained(&self) {
        self.until("a drain", |queue| !queue.drains.is_empty())
            .await;
    }

    /// The queue stopped: its cancellation is closed and the native side was told.
    async fn until_stopped(self, why: &str) {
        self.until(why, |queue| queue.scope.is_none()).await;
        assert!(!self.host.has_live_queue(self.session), "{why}");
    }

    /// Queue one native request and wait for its answer.
    async fn ask(&self, id: &str) -> ManagedToolOutcome {
        self.native(|queue| {
            queue.queued.push_back(inspect(id));
            queue.changed.notify();
        });
        let answered = |queue: &NativeQueue| {
            queue
                .completed
                .iter()
                .find(|response| response.request_id == id)
                .map(|response| response.outcome.clone())
        };
        self.until(id, |queue| answered(queue).is_some()).await;
        self.native(|queue| answered(queue)).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_held_drain_delivers_each_request() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    for number in 1..=5 {
        queue.until_drained().await;
        let outcome = queue.ask(&format!("request-{number}")).await;
        assert!(matches!(outcome, ManagedToolOutcome::Missing));
        // One drain per request delivered, and the one now held: never one that found nothing.
        assert!(queue.native(|native| native.drains.len()) <= number + 1);
    }
    assert!(queue.native(|native| native.drains.iter().all(|wait| *wait > 0)));

    // Left alone, the queue neither checks its grant nor asks for requests again. What it used to
    // do every 50 ms would show many times over; only the rare unprompted check may fall in here.
    let entry = Arc::clone(&queue.host.live.lock().await[&queue.session]);
    let checks = || entry.grant_checks.load(Ordering::SeqCst);
    queue
        .until("the next held drain", |native| native.drains.len() == 6)
        .await;
    let before = checks();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(checks() - before <= 1, "an idle queue checks its grant");
    assert!(queue.native(|native| native.drains.len()) <= 7);
    queue.host.revoke(&queue.state, queue.session).await;
    queue.until_stopped("revoked").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_serving_one_call_at_a_time_is_never_asked_to_hold_a_drain() {
    let queue = Installed::new(held_queue_plugin!(EXCLUSIVE)).await;
    queue
        .until("repeated drains", |queue| queue.drains.len() >= 3)
        .await;
    assert!(matches!(
        queue.ask("request").await,
        ManagedToolOutcome::Missing
    ));
    assert!(queue.native(|native| native.drains.iter().all(|wait| *wait == 0)));
    queue.host.revoke(&queue.state, queue.session).await;
    queue.until_stopped("revoked").await;
}

/// A computer that is too busy to answer in time does not end a queue; an endpoint that is gone does,
/// also after that.
#[tokio::test(flavor = "multi_thread")]
async fn a_queue_outlives_a_check_without_an_answer_and_still_ends_with_its_grant() {
    let (_root, state, client, session, _, _) =
        Box::pin(queue_fixture(held_queue_plugin!(CONCURRENT))).await;
    let scope = ManagedToolQueueScope {
        session_id: session.to_string(),
        generation: 1,
        bridge_id: "silent".into(),
    };
    let name = session.to_string();
    native(&name, |queue| queue.scope = Some(scope.clone()));
    let (endpoint, held) = ManagedToolEndpoint::silent();
    let live = Arc::new(LiveQueue {
        principal: format!("client:{client}"),
        scope,
        ceiling: TurnExecutionOptions::default(),
        cancellation: Arc::new(TurnCancelState::default()),
        endpoint: endpoint.clone(),
        grant_checks: std::sync::atomic::AtomicUsize::new(0),
    });
    let grant = GrantWatch::subscribe(&state, session, &ManagedCaller::Client(client)).await;
    let serving = tokio::spawn(pump(
        Arc::downgrade(&state),
        "test.bypass-queue".into(),
        Arc::clone(&live),
        endpoint,
        grant,
    ));
    let checked = async |times: usize| {
        state.tool_authority_changes.notify();
        tokio::time::timeout(Duration::from_secs(20), async {
            while live.grant_checks.load(Ordering::SeqCst) < times {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("check {times} never began"));
    };
    checked(1).await;
    // The second check begins only once the first one ended without an answer.
    checked(2).await;
    assert!(!live.cancellation.is_cancelled());
    assert!(native(&name, |queue| queue.scope.is_some()));
    drop(held);
    tokio::time::timeout(Duration::from_secs(20), serving)
        .await
        .expect("the queue ends")
        .unwrap();
    assert!(live.cancellation.is_cancelled());
    assert!(native(&name, |queue| queue.scope.is_none()));
}

/// The answer has to wait for the drain the host sent meanwhile, and the host must see that drain
/// end.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_serving_one_call_at_a_time_gets_an_answer_while_it_is_drained() {
    let queue = Installed::new(held_queue_plugin!(EXCLUSIVE)).await;
    queue.native(|native| native.drain_takes = Duration::from_millis(500));
    for number in 1..=2 {
        let outcome = queue.ask(&format!("request-{number}")).await;
        assert!(matches!(outcome, ManagedToolOutcome::Missing));
    }
    queue.native(|native| native.drain_takes = Duration::ZERO);
    queue.host.revoke(&queue.state, queue.session).await;
    queue.until_stopped("revoked").await;
}

/// The native side takes an answer, and may queue the next request in its place, before the host
/// sees the response. Answers on their way must not count as running requests.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_queue_survives_answers_that_are_confirmed_late() {
    let prepared = 3;
    let calls = MAX_MANAGED_TOOL_QUEUE - 1;
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.native(|native| {
        // Longer than the host needs to run a request, so that several would be on their way.
        native.prepared_takes = Duration::from_secs(2);
        for call in 0..calls {
            let kind = if call < prepared { "prepare" } else { "call" };
            native.queued.push_back(inspect(&format!("{kind}-{call}")));
        }
        native.changed.notify();
    });
    // Until the next requests were taken in the place of answers on their way, ...
    queue
        .until("the next requests", |native| {
            native.completed.len() >= prepared && native.queued.is_empty()
        })
        .await;
    // ... and answers still arrive after that.
    let before = queue.native(|native| native.completed.len());
    queue
        .until("further answers, or a stop", |native| {
            native.completed.len() >= before + 3 || native.scope.is_none()
        })
        .await;
    assert!(queue.host.has_live_queue(queue.session));
    queue.native(|native| {
        assert_eq!(native.most_completing, 1, "answers go one at a time");
        for (call, response) in native.completed.iter().take(prepared).enumerate() {
            assert_eq!(response.request_id, format!("prepare-{call}"));
        }
    });
    queue.host.revoke(&queue.state, queue.session).await;
    queue.until_stopped("revoked").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_stops_when_its_clients_authority_changes() {
    for context in [
        None,
        Some(bcode_ipc::ClientRuntimeContext {
            working_directory: Some("/".into()),
            ..Default::default()
        }),
    ] {
        let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
        queue.until_drained().await;
        let ManagedCaller::Client(client) = queue.caller else {
            panic!("a client's queue")
        };
        queue
            .state
            .set_client_runtime_context(client, context)
            .await;
        queue.until_stopped("client context changed").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_outlives_changes_of_other_clients_and_sessions() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.until_drained().await;
    let other = bcode_session_models::ClientId::new();
    for context in [Some(bcode_ipc::ClientRuntimeContext::default()), None] {
        queue.state.set_client_runtime_context(other, context).await;
    }
    let sessions = &queue.state.sessions;
    let neighbor = sessions
        .create_session(None, queue.root.path().into())
        .await;
    crate::session_operations::set_agent(&queue.state, neighbor.unwrap().id, "plan".into())
        .await
        .unwrap();
    assert!(matches!(
        queue.ask("still-served").await,
        ManagedToolOutcome::Missing
    ));
    queue.host.revoke(&queue.state, queue.session).await;
    queue.until_stopped("revoked").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_stops_when_its_sessions_agent_is_switched() {
    async fn switched(queue: Installed) {
        queue.until_drained().await;
        crate::session_operations::set_agent(&queue.state, queue.session, "plan".into())
            .await
            .unwrap();
        queue.until_stopped("agent switched").await;
    }
    switched(Installed::new(held_queue_plugin!(CONCURRENT)).await).await;
    switched(Installed::delegated().await.0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_stops_with_the_sessions_workspace() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.until_drained().await;
    let moved = queue.root.path().join("moved");
    std::fs::create_dir(&moved).unwrap();
    queue
        .state
        .sessions
        .change_session_working_directory(queue.session, moved)
        .await
        .unwrap()
        .expect("workspace changed");
    queue.until_stopped("workspace changed").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_childs_idle_queue_stops_when_its_delegating_parent_moves_or_is_deleted() {
    let (queue, parent) = Installed::delegated().await;
    queue.until_drained().await;
    let moved = queue.root.path().join("moved");
    std::fs::create_dir(&moved).unwrap();
    queue
        .state
        .sessions
        .change_session_working_directory(parent, moved)
        .await
        .unwrap()
        .expect("parent's workspace changed");
    queue.until_stopped("parent moved").await;

    let (queue, parent) = Installed::delegated().await;
    queue.until_drained().await;
    queue.state.sessions.delete_session(parent).await.unwrap();
    queue.until_stopped("parent deleted").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_stops_with_the_daemon() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.until_drained().await;
    queue.state.request_shutdown();
    queue.until_stopped("shutdown").await;
}

/// Confirm the opened native session, as its first observation does.
async fn confirm_native_session(
    queue: &Installed,
) -> (
    bcode_session_models::ExternalHarnessOwner,
    HarnessSessionBinding,
) {
    let sessions = &queue.state.sessions;
    let selected = sessions
        .session_external_harness_state(queue.session)
        .await
        .unwrap()
        .unwrap();
    let Some(HarnessSessionTarget::Prepared { session: prepared }) = selected.target else {
        panic!("fresh Open must still be prepared");
    };
    let page = confirmation_page(queue.session, prepared);
    sessions
        .commit_external_harness_page(
            &selected.owner,
            selected.observation_after.as_deref(),
            &page,
            Vec::new(),
        )
        .await
        .unwrap();
    let Some(HarnessObservationKind::BindingConfirmed { binding, .. }) = page
        .observations
        .into_iter()
        .next()
        .map(|observation| observation.kind)
    else {
        panic!("confirmation page")
    };
    (selected.owner, binding)
}

fn request(queue: &Installed, id: &str, kind: HarnessRequestKind) -> HarnessRequest {
    HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: id.into(),
        instance: queue.instance.clone(),
        kind,
    }
}

/// Close the native session and retain its transport's release.
async fn release_transport(
    queue: &Installed,
    owner: &bcode_session_models::ExternalHarnessOwner,
    binding: &HarnessSessionBinding,
) -> ExternalHarnessTransportRelease {
    let sessions = &queue.state.sessions;
    let control = HarnessControlRequest {
        target: HarnessSessionTarget::Confirmed {
            session: binding.clone(),
        },
        mutation_id: "close".into(),
        expected_submission_id: None,
    };
    let close = request(
        queue,
        "close",
        HarnessRequestKind::Close { request: control },
    );
    sessions
        .claim_external_harness_request(owner, &close)
        .await
        .unwrap();
    let closed = HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "close".into(),
        operation: HarnessOperation::Close,
        kind: HarnessServiceResponseKind::Acknowledged {
            mutation_id: "close".into(),
        },
    };
    sessions
        .complete_external_harness_request(owner, &close, &closed)
        .await
        .unwrap();
    let release = ExternalHarnessTransportRelease {
        follow_up_questions: Vec::new(),
        close_request_id: "close".into(),
        instance: queue.instance.clone(),
        binding: binding.clone(),
        lifetime: ExternalHarnessLifetime {
            daemon_instance_id: owner.daemon_id.clone(),
            artifact_id: owner.artifact_id.clone(),
            state_location_id: "location".into(),
        },
        reap_id: "reaped".into(),
    };
    sessions
        .release_external_harness_transport(owner, release.clone(), |_| Ok(()))
        .await
        .unwrap();
    release
}

/// The native transport is closed and released, and a recovery takes the session to its next
/// generation, all without touching the queue.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_queue_stops_with_its_generation() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.until_drained().await;
    let (owner, binding) = confirm_native_session(&queue).await;
    assert!(
        matches!(queue.ask("confirmed").await, ManagedToolOutcome::Missing),
        "confirming the opened native session keeps the grant"
    );

    let release = release_transport(&queue, &owner, &binding).await;
    let sessions = &queue.state.sessions;
    let (release_event_sequence, _) = sessions
        .session_external_harness_transport_release(&owner)
        .await
        .unwrap()
        .expect("retained release");
    let next = bcode_session_models::ExternalHarnessOwner {
        generation: owner.generation + 1,
        ..owner.clone()
    };
    let resume = HarnessOpenRequest {
        context: None,
        open_id: "recover".into(),
        session_id: queue.session.to_string(),
        generation: next.generation,
        working_directory: queue.root.path().to_str().unwrap().into(),
        resume: Some(HarnessSessionBinding {
            generation: next.generation,
            ..binding
        }),
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let resume = request(
        &queue,
        "recover",
        HarnessRequestKind::Open { request: resume },
    );
    sessions
        .prepare_external_harness_recovery(
            &next,
            ExternalHarnessRecovery {
                previous_owner: owner,
                release_event_sequence,
                release,
                abandoned: false,
                capabilities: capabilities(),
                resume_request: ExternalHarnessRequest::from_request(&resume).unwrap(),
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
    queue.until_stopped("generation changed").await;
}

fn observe_single_harness_event(
    queue: &Installed,
    owner: &bcode_session_models::ExternalHarnessOwner,
    id: &str,
    kind: HarnessObservationKind,
) -> bool {
    let obs = [HarnessObservation {
        observation_id: id.into(),
        session_id: queue.session.to_string(),
        generation: owner.generation,
        native_correlations: Vec::new(),
        completeness: bcode_harness_models::HarnessCompleteness::Complete,
        kind,
    }];
    queue.state.harness_failures.observe_page(
        &queue.state.plugins,
        &queue.state.host_failures,
        queue.session,
        owner.generation,
        &queue.instance.plugin_id,
        &obs,
        &[],
        &[],
    )
}

fn observe_stream_closed_signal(
    queue: &Installed,
    owner: &bcode_session_models::ExternalHarnessOwner,
    obs_id: &str,
    tool_id: &str,
) -> bool {
    observe_single_harness_event(
        queue,
        owner,
        obs_id,
        bcode_harness_models::HarnessFailureSignal::PermissionStreamClosed {
            native_tool_id: tool_id.into(),
        }
        .observation(),
    )
}

/// Quoted command output, normal `AbortError` cancellations, and uncorroborated stream errors do
/// not tear down a healthy session, while a corroborated permission stream closure releases the
/// confirmed resumable transport once idle and clears the surfaced session issue.
#[tokio::test(flavor = "multi_thread")]
async fn corroborated_permission_stream_closure_releases_idle_resumable_transport() {
    let queue = Installed::new(held_queue_plugin!(CONCURRENT)).await;
    queue.until_drained().await;
    let (owner, _binding) = confirm_native_session(&queue).await;
    let backend = queue
        .state
        .managed_sessions
        .get()
        .expect("canonical backend installed")
        .clone();

    // 1. Failing command quoting the error phrase and normal AbortError cancellations do not
    //    surface an issue or trigger transport release.
    for (obs_id, tool_id, output) in [
        (
            "q-1",
            "quoted-1",
            "Tool permission request failed: AbortError: Stream closed",
        ),
        (
            "cancel-1",
            "cancel-tool-1",
            "Tool permission request failed: AbortError: The operation was aborted",
        ),
        (
            "cancel-2",
            "cancel-tool-2",
            "Tool permission request failed: AbortError: The operation was aborted",
        ),
    ] {
        assert!(!observe_single_harness_event(
            &queue,
            &owner,
            obs_id,
            HarnessObservationKind::ToolResult {
                native_tool_id: tool_id.into(),
                output: output.into(),
                is_error: true,
                truncated: false,
            },
        ));
    }
    assert!(
        queue
            .state
            .harness_failures
            .permission_stream_issue(queue.session)
            .is_none()
    );
    assert!(!backend.repair_broken_stream(queue.session).await.unwrap());

    // 2. One uncorroborated structured signal surfaces the issue without releasing the transport.
    assert!(observe_stream_closed_signal(
        &queue, &owner, "c-1", "toolu-1"
    ));
    assert!(
        queue
            .state
            .harness_failures
            .permission_stream_issue(queue.session)
            .is_some()
    );
    assert!(!backend.repair_broken_stream(queue.session).await.unwrap());

    // 3. Second distinct closed-stream failure corroborates closure; idle recovery releases the
    //    confirmed resumable transport, records the release, and clears the session issue.
    assert!(observe_stream_closed_signal(
        &queue, &owner, "c-2", "toolu-2"
    ));
    assert!(backend.repair_broken_stream(queue.session).await.unwrap());
    assert!(
        queue
            .state
            .harness_failures
            .permission_stream_issue(queue.session)
            .is_none()
    );
    assert!(
        queue
            .state
            .sessions
            .session_external_harness_transport_release(&owner)
            .await
            .unwrap()
            .is_some(),
        "idle repair must persist transport release so the next turn resumes cleanly"
    );
}
