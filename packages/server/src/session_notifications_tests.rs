//! Session notifications of delegated child outcomes, through the host delegation operation
//! and the runtime, with a fake provider and a fake delegating plugin that words them.

use super::*;
use bcode_plugin_sdk::child_outcome::{
    ChildOutcome, ComposeRequest, ComposeResponse, Notification, contract,
};
use bcode_session_models::delegation::{
    NativeAdmissionResponse, NativeDelegateRequest, NativeDelegationLimits,
    NativeSummariesResponse, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;
use bcode_session_models::{
    SessionChildCreateRequest, SubmissionRecord, SubmissionStatus, SubmissionTarget,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use session_notifications::{Delivery, SessionNotification};
use std::future::Future;

const PLUGIN: &str = "bcode.harness";
const NOTIFIER_MANIFEST: &str = "id='bcode.harness'\nname='Notifier'\nversion='0.0.1'\n[[services]]\ninterface_id='child-outcome-notifier/v1'\nname='Notifier'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// Children the fake notifier was asked about.
static COMPOSED: std::sync::Mutex<Vec<SessionId>> = std::sync::Mutex::new(Vec::new());

/// Words every outcome with its kind and child, as the delegating plugin.
#[derive(Default)]
struct FakeNotifier;

impl Plugin for FakeNotifier {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::ChildOutcomeNotifier>();
    }
}

impl contract::v1::ChildOutcomeNotifier for FakeNotifier {
    fn compose(
        &self,
        _cx: &Call,
        request: ComposeRequest,
    ) -> impl Future<Output = author::Result<ComposeResponse>> + Send {
        COMPOSED
            .lock()
            .unwrap()
            .push(SessionId::from(request.child.session_id));
        let parent = SessionId::from(request.parent_session_id);
        if UNWORDED.lock().unwrap().contains(&parent) {
            return std::future::ready(Err(author::Error::service("fixture", "no wording")));
        }
        std::future::ready(Ok(ComposeResponse {
            notification: Some(Notification {
                text: format!(
                    "automatic message from Bcode: child {} {}",
                    request.child.session_id,
                    request.outcome.as_str()
                ),
                display_label: "Delegated child update".into(),
            }),
        }))
    }
}

struct Fixture {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    root_session: SessionId,
    cancel_state: TurnCancelState,
}

impl Fixture {
    async fn new() -> Self {
        Self::at(tempfile::tempdir().expect("session root")).await
    }

    /// A daemon over the session store at `root`, as after a restart.
    async fn at(root: tempfile::TempDir) -> Self {
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        Self::with(root, sessions, |_| {}).await
    }

    async fn with(
        root: tempfile::TempDir,
        sessions: SessionManager,
        prepare: impl FnOnce(&mut ServerState),
    ) -> Self {
        let mut state = crate::tests::test_server_state(sessions);
        prepare(&mut state);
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
                    fixture_definition!(
                        FakeNotifier,
                        NOTIFIER_MANIFEST,
                        [(
                            contract::SERVICE_DESCRIPTOR,
                            bcode_plugin_sdk::child_outcome::bpdl::SERVICE_PACKAGES
                        )]
                    )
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

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        caller: SessionId,
        invocation_id: &str,
        operation: &str,
        payload: serde_json::Value,
    ) -> T {
        let resolution = native_delegation::by_name::invocation(
            &self.state,
            native_delegation::Caller {
                session_id: caller,
                plugin_id: PLUGIN,
                invocation_id,
                cancel_state: &self.cancel_state,
            },
            operation,
            payload,
        )
        .await;
        match resolution {
            native_delegation::by_name::Answer::Responded { payload } => {
                serde_json::from_value(payload).unwrap()
            }
            other => panic!("{operation} failed: {other:?}"),
        }
    }

    /// Delegate `prompt` from `parent` and wait with `harness.wait` until the child settles,
    /// so the parent observes the outcome.
    async fn delegate_and_wait(
        &self,
        parent: SessionId,
        invocation_id: &str,
        prompt: &str,
        notify_parent: bool,
    ) -> SessionId {
        let child_id = self
            .delegate(parent, invocation_id, prompt, notify_parent)
            .await;
        let waited: NativeSummariesResponse = self
            .call(
                parent,
                invocation_id,
                native_delegation_contract::OP_WAIT.as_str(),
                serde_json::json!({
                    "session_ids": [child_id],
                    "until": NativeWaitUntil::All,
                    "timeout_ms": 30_000,
                }),
            )
            .await;
        assert!(!waited.timed_out, "{waited:?}");
        child_id
    }

    /// Delegate `prompt` from `parent` and wait until the child settles without the parent
    /// observing it through wait or result.
    async fn delegate_and_settle_unobserved(
        &self,
        parent: SessionId,
        invocation_id: &str,
        prompt: &str,
    ) -> SessionId {
        let child_id = self.delegate(parent, invocation_id, prompt, true).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(summary) = self
                    .state
                    .sessions
                    .session_summary_non_owning(child_id)
                    .await
                    && native_delegation::summarize(&self.state, &summary)
                        .await
                        .status
                        .is_terminal_for_wait()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child settled");
        child_id
    }

    async fn delegate(
        &self,
        parent: SessionId,
        invocation_id: &str,
        prompt: &str,
        notify_parent: bool,
    ) -> SessionId {
        let child_id = SessionId::new();
        let request = NativeDelegateRequest {
            child_id,
            title: Some("lane".into()),
            prompt: prompt.into(),
            agent: None,
            model: None,
            working_directory: None,
            worktree: false,
            create_worktree: None,
            permissions: SessionDelegationPermissions::Inherit,
            cancel_with_turn: false,
            notify_parent,
            limits: NativeDelegationLimits::default(),
        };
        let _: NativeAdmissionResponse = self
            .call(
                parent,
                invocation_id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await;
        child_id
    }

    /// A coordinator that ran one real turn as a delegated child of the root session.
    async fn coordinator(&self) -> SessionId {
        self.delegate_and_wait(self.root_session, "coordinator", "echo-all plan", false)
            .await
    }

    /// A coordinator whose client is connected, so that input queued for it can run.
    async fn connected_coordinator(&self) -> SessionId {
        let coordinator = self.coordinator().await;
        let source = session_notifications::latest_turn_source(&self.state, coordinator)
            .await
            .unwrap()
            .unwrap();
        self.state
            .set_client_runtime_context(source.client_id, Some(ClientRuntimeContext::default()))
            .await;
        coordinator
    }
}

/// Notification submissions accepted by `session_id`, oldest first.
async fn notifications(state: &ServerState, session_id: SessionId) -> Vec<SubmissionRecord> {
    let history = state.sessions.session_history(session_id).await.unwrap();
    let mut records = Vec::new();
    for event in history {
        if let SessionEventKind::SubmissionAccepted { submission } = event.kind
            && submission
                .id
                .0
                .starts_with(session_notifications::SUBMISSION_PREFIX)
            && let Some(record) = state
                .sessions
                .submission(session_id, submission.id)
                .await
                .unwrap()
        {
            records.push(record);
        }
    }
    records
}

async fn wait_for_notifications(
    state: &ServerState,
    session_id: SessionId,
    count: usize,
) -> Vec<SubmissionRecord> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let records = notifications(state, session_id).await;
            if records.len() >= count {
                return records;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("notification delivered")
}

fn latest_turn_key(record: &SubmissionRecord) -> String {
    record
        .submission
        .admission
        .origin
        .as_ref()
        .and_then(|origin| origin.correlation_id.clone())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_parents_receive_each_child_outcome_once_as_a_follow_up() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // Settled without the parent observing it through wait or result, so it is notified.
    let child = fixture
        .delegate_and_settle_unobserved(parent, "lane-1", "echo-all lane work")
        .await;

    let records = wait_for_notifications(&fixture.state, parent, 1).await;
    let record = &records[0];
    let origin = record.submission.admission.origin.as_ref().unwrap();
    assert_eq!(origin.producer, PLUGIN);
    assert_eq!(
        origin.display_label.as_deref(),
        Some("Delegated child update")
    );
    assert!(matches!(
        record.submission.target,
        SubmissionTarget::OwnTurn { .. }
    ));
    assert!(record.submission.text.contains(&child.to_string()));
    assert!(record.submission.text.contains("settled"));

    // The same outcome is never delivered twice, even when reported again (recovery, handoff).
    let key = latest_turn_key(record);
    let turn_id = key
        .strip_prefix(&format!("child:{child}:"))
        .and_then(|rest| rest.strip_suffix(":settled"))
        .unwrap()
        .to_owned();
    assert_eq!(
        child_outcome_notifications::notify(&fixture.state, child, &turn_id, ChildOutcome::Settled)
            .await,
        Ok(Some(Delivery::AlreadyDelivered))
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(notifications(&fixture.state, parent).await.len(), 1);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn children_delegated_without_notifications_are_not_reported() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let child = fixture
        .delegate_and_wait(parent, "quiet", "echo-all quiet work", false)
        .await;
    assert_eq!(
        child_outcome_notifications::notify(&fixture.state, child, "turn", ChildOutcome::Settled)
            .await,
        Ok(None)
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(notifications(&fixture.state, parent).await.len(), 0);
    assert!(!COMPOSED.lock().unwrap().contains(&child));
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_delegated_children_reach_their_verified_parent() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // A plain child has a canonical parent but no delegation intent.
    let plain = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: parent,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap()
    .id;
    assert_eq!(
        child_outcome_notifications::notify(&fixture.state, plain, "turn", ChildOutcome::Failed)
            .await,
        Ok(None)
    );
    // A session that is no child at all is ignored as well.
    assert_eq!(
        child_outcome_notifications::notify(
            &fixture.state,
            fixture.root_session,
            "turn",
            ChildOutcome::Settled
        )
        .await,
        Ok(None)
    );
    let composed = COMPOSED.lock().unwrap().clone();
    assert!(!composed.contains(&plain) && !composed.contains(&fixture.root_session));
    assert_eq!(notifications(&fixture.state, parent).await.len(), 0);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_turns_take_notifications_as_steering_at_a_round_boundary() {
    let fixture = Fixture::new().await;
    // A detached root whose own selection makes turns slow enough to steer; its delegated
    // coordinator runs on that selection.
    let mut settings = BTreeMap::new();
    settings.insert("fake_turn_delay_ms".into(), "1500".to_string());
    fixture.state.session_model_selections.lock().await.insert(
        fixture.root_session,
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
    let parent = fixture.coordinator().await;
    let notification = |key: &str| SessionNotification {
        producer: PLUGIN.into(),
        idempotency_key: key.into(),
        text: "automatic message from Bcode: lane finished".into(),
        display_label: "Delegated child update".into(),
    };
    // An idle coordinator gets a follow-up turn; while it runs, the next one steers it.
    assert_eq!(
        session_notifications::deliver(&fixture.state, parent, notification("first")).await,
        Ok(Delivery::FollowUp)
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fixture
                .state
                .session_current_turn(parent)
                .await
                .is_some_and(|turn| turn.model.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("follow-up turn running");
    let active = fixture
        .state
        .session_current_turn(parent)
        .await
        .unwrap()
        .turn_id;
    assert_eq!(
        session_notifications::deliver(&fixture.state, parent, notification("second")).await,
        Ok(Delivery::Steered)
    );
    assert_eq!(
        session_notifications::deliver(&fixture.state, parent, notification("second")).await,
        Ok(Delivery::AlreadyDelivered)
    );
    let steering = session_notifications::submission_id(PLUGIN, "second");
    let record = fixture
        .state
        .sessions
        .submission(parent, steering.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.submission.target,
        SubmissionTarget::Steering {
            turn_id: bcode_session_models::TurnId(active.clone())
        }
    );
    // Pending steering at the end of the round keeps the turn running and is activated there.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let record = fixture
                .state
                .sessions
                .submission(parent, steering.clone())
                .await
                .unwrap()
                .unwrap();
            if matches!(record.status, SubmissionStatus::Activated { .. }) {
                break;
            }
            assert!(
                matches!(record.status, SubmissionStatus::Pending),
                "{:?}",
                record.status
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steering activated");
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stranded_notification_steering_is_re_accepted_as_a_follow_up() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let id = session_notifications::submission_id(PLUGIN, "stranded");
    // Steering accepted for a turn that ended before activating it, as after a daemon stop.
    fixture
        .state
        .sessions
        .accept_submission(
            parent,
            bcode_session_models::PromptSubmission {
                id: id.clone(),
                client_id: ClientId::new(),
                text: "automatic message from Bcode: lane finished".into(),
                admission: bcode_session_models::TurnAdmissionMetadata {
                    origin: Some(bcode_session_models::TurnOrigin {
                        producer: PLUGIN.into(),
                        correlation_id: Some("stranded".into()),
                        display_label: Some("Delegated child update".into()),
                    }),
                    ..Default::default()
                },
                requested_placement: bcode_session_models::SubmissionPlacement::Steer,
                target: SubmissionTarget::Steering {
                    turn_id: bcode_session_models::TurnId("ended-turn".into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    let _runtime = live_submission_runtime(&fixture.state, parent).await;
    let follow_up = bcode_session_models::SubmissionId(format!("{}:follow-up", id.0));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(record) = fixture
                .state
                .sessions
                .submission(parent, follow_up.clone())
                .await
                .unwrap()
            {
                assert!(matches!(
                    record.submission.target,
                    SubmissionTarget::OwnTurn { .. }
                ));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stranded steering re-accepted");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let stranded = fixture
                .state
                .sessions
                .submission(parent, id.clone())
                .await
                .unwrap()
                .unwrap();
            if matches!(stranded.status, SubmissionStatus::Cancelled { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stranded steering cancelled");
    // Re-acceptance counts as delivery of the same notification.
    assert!(
        session_notifications::already_delivered(&fixture.state, parent, PLUGIN, "stranded")
            .await
            .unwrap()
    );
    drop(fixture);
}

#[tokio::test]
async fn stranded_user_steering_is_carried_forward_as_a_linked_follow_up() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let id = bcode_session_models::SubmissionId("user-steer".into());
    let client = ClientId::new();
    // User steering accepted for a turn that ended before activating it.
    fixture
        .state
        .sessions
        .accept_submission(
            parent,
            bcode_session_models::PromptSubmission {
                id: id.clone(),
                client_id: client,
                text: "actually, use the other approach".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::Steer,
                target: SubmissionTarget::Steering {
                    turn_id: bcode_session_models::TurnId("ended-turn".into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    let _runtime = live_submission_runtime(&fixture.state, parent).await;
    let follow_up = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(record) = fixture
                .state
                .sessions
                .submission(
                    parent,
                    bcode_session_models::SubmissionId("user-steer:follow-up".into()),
                )
                .await
                .unwrap()
            {
                break record;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stranded user steering carried forward");
    assert_eq!(follow_up.submission.redirected_from.as_ref(), Some(&id));
    assert_eq!(
        follow_up.submission.text,
        "actually, use the other approach"
    );
    assert_eq!(follow_up.submission.client_id, client);
    assert!(
        follow_up.submission.admission.origin.is_none(),
        "still the user's own input"
    );
    assert!(matches!(
        follow_up.submission.target,
        SubmissionTarget::OwnTurn { .. }
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let stranded = fixture
                .state
                .sessions
                .submission(parent, id.clone())
                .await
                .unwrap()
                .unwrap();
            if matches!(stranded.status, SubmissionStatus::Cancelled { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stranded user steering cancelled once carried forward");
    drop(fixture);
}

#[tokio::test]
async fn oversized_notifications_are_refused() {
    let fixture = Fixture::new().await;
    let refused = session_notifications::deliver(
        &fixture.state,
        fixture.root_session,
        SessionNotification {
            producer: PLUGIN.into(),
            idempotency_key: "big".into(),
            text: "x".repeat(session_notifications::MAX_TEXT_BYTES + 1),
            display_label: "Update".into(),
        },
    )
    .await;
    assert!(refused.is_err());
    assert_eq!(
        notifications(&fixture.state, fixture.root_session)
            .await
            .len(),
        0
    );
    drop(fixture);
}

/// The identity of `child`'s latest finished turn.
async fn finished_turn(state: &ServerState, child: SessionId) -> String {
    state
        .sessions
        .session_history(child)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|event| match event.kind {
            SessionEventKind::ModelTurnFinished { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .expect("finished turn")
}

/// Notification records of `child`'s outcomes accepted by `parent`.
async fn child_notifications(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
) -> Vec<SubmissionRecord> {
    notifications(state, parent)
        .await
        .into_iter()
        .filter(|record| latest_turn_key(record).starts_with(&format!("child:{child}:")))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_outcomes_returned_by_a_wait_are_not_notified_again() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // The wait returns the child's outcome; its notification either was never delivered or was
    // withdrawn before any turn activated it.
    let child = fixture
        .delegate_and_wait(parent, "lane-1", "echo-all lane work", true)
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let records = child_notifications(&fixture.state, parent, child).await;
    assert!(
        records
            .iter()
            .all(|record| matches!(record.status, SubmissionStatus::Cancelled { .. })),
        "{records:?}"
    );
    // Reporting the same outcome again delivers nothing.
    let turn_id = finished_turn(&fixture.state, child).await;
    let again =
        child_outcome_notifications::notify(&fixture.state, child, &turn_id, ChildOutcome::Settled)
            .await;
    assert!(
        matches!(
            again,
            Ok(Some(Delivery::Observed | Delivery::AlreadyDelivered))
        ),
        "{again:?}"
    );
    let records = child_notifications(&fixture.state, parent, child).await;
    assert!(
        records
            .iter()
            .all(|record| matches!(record.status, SubmissionStatus::Cancelled { .. })),
        "{records:?}"
    );
    // A later outcome of another child the parent did not observe is still delivered.
    let other = fixture
        .delegate_and_settle_unobserved(parent, "lane-2", "echo-all other work")
        .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while child_notifications(&fixture.state, parent, other)
            .await
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("unobserved outcome notified");
    assert!(
        !child_notifications(&fixture.state, parent, other)
            .await
            .iter()
            .any(|record| matches!(record.status, SubmissionStatus::Cancelled { .. }))
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_child_outcome_notifications_are_withdrawn_by_a_result_and_stay_withdrawn() {
    let (root, parent, key) = Box::pin(withdraw_a_pending_notification_by_a_result()).await;
    // The withdrawal is durable: after a restart the notification counts as delivered.
    let restarted = Fixture::at(root).await;
    assert!(
        session_notifications::already_delivered(&restarted.state, parent, PLUGIN, &key)
            .await
            .unwrap()
    );
    assert_eq!(
        session_notifications::deliver(
            &restarted.state,
            parent,
            SessionNotification {
                producer: PLUGIN.into(),
                idempotency_key: key,
                text: "automatic message from Bcode: lane finished".into(),
                display_label: "Delegated child update".into(),
            },
        )
        .await,
        Ok(Delivery::AlreadyDelivered)
    );
    drop(restarted);
}

/// Place a pending notification of a child outcome, withdraw it by asking for the child's
/// result, and release the sessions as a stopping daemon does. Returns the session store, the
/// parent and the notification's key.
async fn withdraw_a_pending_notification_by_a_result() -> (tempfile::TempDir, SessionId, String) {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // A child delegated without notifications, so the only notification is the one placed here.
    let child = fixture
        .delegate_and_wait(parent, "quiet", "echo-all quiet work", false)
        .await;
    let turn_id = finished_turn(&fixture.state, child).await;
    let key = format!("child:{child}:{turn_id}:settled");
    let id = session_notifications::submission_id(PLUGIN, &key);
    // Delivered before the parent looked: pending steering of a turn that has not reached its
    // next round boundary.
    fixture
        .state
        .sessions
        .accept_submission(
            parent,
            bcode_session_models::PromptSubmission {
                id: id.clone(),
                client_id: ClientId::new(),
                text: "automatic message from Bcode: lane finished".into(),
                admission: bcode_session_models::TurnAdmissionMetadata {
                    origin: Some(bcode_session_models::TurnOrigin {
                        producer: PLUGIN.into(),
                        correlation_id: Some(key.clone()),
                        display_label: Some("Delegated child update".into()),
                    }),
                    ..Default::default()
                },
                requested_placement: bcode_session_models::SubmissionPlacement::Steer,
                target: SubmissionTarget::Steering {
                    turn_id: bcode_session_models::TurnId("waiting-turn".into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    let _: NativeSummariesResponse = fixture
        .call(
            parent,
            "result",
            native_delegation_contract::OP_RESULT.as_str(),
            serde_json::json!({"session_ids": [child]}),
        )
        .await;
    let record = fixture
        .state
        .sessions
        .submission(parent, id.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(record.status, SubmissionStatus::Cancelled { .. }),
        "{record:?}"
    );

    for session in [parent, fixture.root_session] {
        let _ = fixture
            .state
            .sessions
            .release_session_ownership(session)
            .await;
    }
    (fixture.root, parent, key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notifications_that_come_together_wake_an_idle_session_once() {
    let fixture = Fixture::new().await;
    let parent = fixture.connected_coordinator().await;
    let turns = || async {
        let history = fixture.state.sessions.session_history(parent).await;
        let started = |event: &&bcode_session_models::SessionEvent| {
            matches!(event.kind, SessionEventKind::ModelTurnFinished { .. })
        };
        history.unwrap().iter().filter(started).count()
    };
    let before = turns().await;
    for key in ["first", "second", "third"] {
        let notification = SessionNotification {
            producer: PLUGIN.into(),
            idempotency_key: key.into(),
            text: format!("automatic message from Bcode: {key} lane finished"),
            display_label: "Delegated child update".into(),
        };
        session_notifications::deliver(&fixture.state, parent, notification)
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while notifications(&fixture.state, parent).await.len() < 3 || turns().await == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the session was woken");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let records = notifications(&fixture.state, parent).await;
    assert!(
        records
            .iter()
            .all(|record| matches!(record.status, SubmissionStatus::Activated { .. })),
        "{records:#?}"
    );
    assert_eq!(turns().await, before + 1);
    drop(fixture);
}

/// The notification that was to start the turn can be withdrawn, because its session saw what it
/// says. What joined it is still told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notification_outlives_the_withdrawal_of_the_one_it_joined() {
    let fixture = Fixture::new().await;
    let parent = fixture.connected_coordinator().await;
    let deliver = |key: &'static str| {
        let notification = SessionNotification {
            producer: PLUGIN.into(),
            idempotency_key: key.into(),
            text: format!("automatic message from Bcode: {key} lane finished"),
            display_label: "Delegated child update".into(),
        };
        session_notifications::deliver(&fixture.state, parent, notification)
    };
    deliver("first").await.unwrap();
    deliver("second").await.unwrap();
    let _ = session_notifications::withdraw(&fixture.state, parent, PLUGIN, "first").await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let records = notifications(&fixture.state, parent).await;
            let told = |record: &SubmissionRecord| {
                record.submission.text.contains("second")
                    && matches!(record.status, SubmissionStatus::Activated { .. })
            };
            if records.iter().any(told) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the second one was told");
    drop(fixture);
}

/// Parents in this set get no wording for what their children did.
static UNWORDED: StdMutex<BTreeSet<SessionId>> = StdMutex::new(BTreeSet::new());

/// A parent that could not be told how its child ended, and that can be told from now on.
async fn untold(fixture: &Fixture) -> (SessionId, SessionId) {
    let parent = fixture.connected_coordinator().await;
    UNWORDED.lock().unwrap().insert(parent);
    let child = fixture
        .delegate_and_settle_unobserved(parent, "lane-1", "echo-all lane work")
        .await;
    let later = std::time::Instant::now() + Duration::from_mins(2);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !(fixture.state.child_outcome_reminders.due(later)).contains(&child) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it is to be tried again");
    assert_eq!(notifications(&fixture.state, parent).await.len(), 0);
    UNWORDED.lock().unwrap().remove(&parent);
    (parent, child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_end_could_not_be_told_is_told_later_by_the_same_daemon() {
    let fixture = harness_children::daemon_fixture().await;
    let (parent, child) = untold(&fixture).await;
    fixture.state.child_outcome_reminders.again(child, true);
    let later = std::time::Instant::now() + Duration::from_mins(20);
    fixture.state.child_outcome_reminders.recovered();
    child_outcome_notifications::look_regularly(&fixture.state, later);
    let told = wait_for_notifications(&fixture.state, parent, 1).await;
    assert!(told[0].submission.text.contains("settled"), "{told:#?}");
    drop(fixture);
}

/// The children that have a stored reminder.
fn remembered(root: &Path) -> Vec<SessionId> {
    let stored = child_outcome_reminders::others(root, &BTreeSet::new());
    stored
        .into_iter()
        .map(|reminder| reminder.child_id)
        .collect()
}

/// The store of a daemon that stopped before it could tell a parent about its child.
async fn stopped_too_early() -> (tempfile::TempDir, SessionId, SessionId) {
    let fixture = Fixture::new().await;
    let (parent, child) = untold(&fixture).await;
    assert_eq!(remembered(fixture.root.path()), [child]);
    fixture.state.request_shutdown();
    (fixture.root, parent, child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_daemon_did_not_get_to_tell_is_told_once_by_the_next() {
    let (root, parent, child) = Box::pin(stopped_too_early()).await;
    let next = Fixture::at(root).await;
    for _ in 0..2 {
        child_outcome_notifications::recover(&next.state).await;
        let told = notifications(&next.state, parent).await;
        assert_eq!(told.len(), 1, "{told:#?}");
        assert!(told[0].submission.text.contains(&child.to_string()));
        assert!(told[0].submission.text.contains("settled"));
    }
    assert_eq!(remembered(next.root.path()), []);
    drop(next);
}

/// Children whose agent works in a harness.
#[path = "harness_child_outcome_tests.rs"]
mod harness_children;

/// Parents whose agent works in a harness.
#[path = "harness_parent_notices_tests.rs"]
mod harness_parents;
