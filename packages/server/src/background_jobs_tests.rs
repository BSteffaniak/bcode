//! Background-job exit notifications, with a fake provider and a fake plugin whose jobs the
//! tests start, finish and forget.

use super::*;
use crate::tests::{load_test_plugins, shared_test_plugin, test_server_state};
use crate::{SessionManager, TurnCancelState, native_delegation};
use bcode_plugin_sdk::background_job::{Notification, TerminateResponse};
use bcode_session_models::delegation::{
    NativeDelegateRequest, NativeDelegationLimits, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;
use bcode_session_models::{SessionEventKind, SubmissionRecord};
use std::collections::BTreeSet;

const PLUGIN: &str = "bcode.fake-jobs";
const MANIFEST: &str = "id='bcode.fake-jobs'\nname='Jobs'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='background-job/v1'\nname='Jobs'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// The fake plugin's jobs, by identifier: what `status` answers.
static JOBS: Mutex<BTreeMap<String, StatusResponse>> = Mutex::new(BTreeMap::new());
/// Jobs the host asked the fake plugin to terminate.
static TERMINATED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The artifact directory the host named in its latest request about each job.
static ARTIFACT_ROOTS: Mutex<BTreeMap<String, Option<std::path::PathBuf>>> =
    Mutex::new(BTreeMap::new());

fn set_job(job_id: &str, status: StatusResponse) {
    JOBS.lock().unwrap().insert(job_id.to_owned(), status);
}

fn exited(text: &str) -> StatusResponse {
    StatusResponse::Exited {
        notification: Some(Notification {
            text: text.to_owned(),
            display_label: "Background command".to_owned(),
        }),
    }
}

#[derive(Default)]
struct FakeJobs;

impl bcode_plugin_sdk::RustPlugin for FakeJobs {
    fn invoke_service(
        &mut self,
        context: bcode_plugin_sdk::NativeServiceContext,
    ) -> bcode_plugin_sdk::ServiceResponse {
        use bcode_plugin_sdk::{decode_endpoint_request, endpoint_response};
        use contract::client::{StatusEndpoint, TerminateEndpoint};
        let terminate = context.request.operation == contract::OP_TERMINATE.as_str();
        let request = if terminate {
            decode_endpoint_request::<TerminateEndpoint>(&context.request)
                .unwrap()
                .request
        } else {
            decode_endpoint_request::<StatusEndpoint>(&context.request)
                .unwrap()
                .request
        };
        ARTIFACT_ROOTS.lock().unwrap().insert(
            request.job_id.clone(),
            request.artifact_root.clone().map(std::path::PathBuf::from),
        );
        if terminate {
            TERMINATED.lock().unwrap().push(request.job_id.clone());
            let known = JOBS.lock().unwrap().remove(&request.job_id).is_some();
            return endpoint_response::<TerminateEndpoint>(&TerminateResponse { known });
        }
        let status = JOBS
            .lock()
            .unwrap()
            .get(&request.job_id)
            .cloned()
            .unwrap_or(StatusResponse::Unknown);
        endpoint_response::<StatusEndpoint>(&status)
    }
}

struct Fixture {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    session: SessionId,
}

impl Fixture {
    /// A session that ran one real turn (a delegated child of a root session), so a
    /// notification can start a follow-up with its execution context.
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("session root");
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        let mut state = test_server_state(sessions);
        state.plugins = load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["bcode.fake-provider".into(), PLUGIN.into()]),
                disabled: BTreeSet::new(),
            },
            &[
                shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
                    bcode_plugin_sdk::definition::rust_plugin_definition_from_manifest::<FakeJobs>(
                        MANIFEST,
                        <FakeJobs as bcode_plugin_sdk::RustPlugin>::component_registrations(),
                    )
                    .expect("fixture definition")
                }),
            ],
        )
        .expect("load fixture plugins");
        let state = Arc::new(state);
        state.share(&state);
        let parent = state
            .sessions
            .create_session(Some("root".into()), std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        let session = SessionId::new();
        let cancel_state = TurnCancelState::default();
        let call = |operation: &str, payload: serde_json::Value| {
            native_delegation::invocation(
                &state,
                native_delegation::Caller {
                    session_id: parent,
                    plugin_id: "bcode.harness",
                    invocation_id: "setup",
                    cancel_state: &cancel_state,
                },
                ToolInvocationServiceRequest {
                    request_id: "setup".into(),
                    invocation_id: "setup".into(),
                    route_id: Some(native_delegation_contract::INTERFACE_ID_STR.into()),
                    interface_id: native_delegation_contract::INTERFACE_ID_STR.into(),
                    operation: operation.into(),
                    payload: serde_json::json!({ "request": payload }),
                },
            )
        };
        let request = NativeDelegateRequest {
            child_id: session,
            title: Some("worker".into()),
            prompt: "echo-all work".into(),
            agent: None,
            model: None,
            working_directory: None,
            worktree: false,
            create_worktree: None,
            permissions: SessionDelegationPermissions::Inherit,
            cancel_with_turn: false,
            notify_parent: false,
            limits: NativeDelegationLimits::default(),
        };
        let delegated = call(
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(request).unwrap(),
        )
        .await;
        assert!(
            matches!(delegated, ToolInvocationServiceResolution::Responded { .. }),
            "{delegated:?}"
        );
        let waited = call(
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": [session],
                "until": NativeWaitUntil::All,
                "timeout_ms": 30_000,
            }),
        )
        .await;
        assert!(
            matches!(waited, ToolInvocationServiceResolution::Responded { .. }),
            "{waited:?}"
        );
        Self {
            root,
            state,
            session,
        }
    }

    fn register(&self, job_id: &str) -> ToolInvocationServiceResolution {
        self.register_holding(job_id, None)
    }

    fn register_holding(
        &self,
        job_id: &str,
        holds_turn: Option<bool>,
    ) -> ToolInvocationServiceResolution {
        register(
            &self.state,
            self.session,
            PLUGIN,
            &ToolInvocationServiceRequest {
                invocation_id: "call".into(),
                request_id: format!("register-{job_id}"),
                route_id: None,
                interface_id: host_contract::INTERFACE_ID_STR.into(),
                operation: host_contract::OP_REGISTER.as_str().into(),
                payload: serde_json::json!({
                    "request": { "job_id": job_id, "holds_turn": holds_turn }
                }),
            },
        )
    }

    fn registry(&self) -> std::path::PathBuf {
        self.root.path().join(REGISTRY_DIR)
    }

    fn registration_path(&self, job_id: &str) -> std::path::PathBuf {
        self.registry().join(Claim::file_name(PLUGIN, job_id))
    }

    /// Write the registration of `job_id` for `session`, as an earlier daemon left it.
    fn left_registration(&self, job_id: &str, session: SessionId) {
        Claim::create(
            &self.registry(),
            &Registration {
                version: REGISTRATION_VERSION,
                plugin_id: PLUGIN.into(),
                job_id: job_id.into(),
                session_id: session,
                holds_turn: true,
            },
        )
        .unwrap();
    }

    /// Forget the followed jobs as a stopping daemon does, keeping their registrations.
    fn stop_daemon(&self, job_id: &str) {
        self.state.background_jobs.release(PLUGIN, job_id, false);
    }

    async fn until_unfollowed(&self, job_id: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.state.background_jobs.owner(PLUGIN, job_id).is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the job is no longer followed");
    }
}

/// Background-job notifications accepted by `session_id`, oldest first.
async fn notifications(state: &ServerState, session_id: SessionId) -> Vec<SubmissionRecord> {
    let mut records = Vec::new();
    for event in state.sessions.session_history(session_id).await.unwrap() {
        if let SessionEventKind::SubmissionAccepted { submission } = event.kind
            && submission
                .admission
                .origin
                .as_ref()
                .is_some_and(|origin| origin.producer == PLUGIN)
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

fn responded(resolution: &ToolInvocationServiceResolution) -> bool {
    matches!(
        resolution,
        ToolInvocationServiceResolution::Responded { .. }
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exit_is_delivered_once_to_the_session_that_owns_the_job() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-exit", StatusResponse::Running);
    assert!(responded(&fixture.register("job-exit")));
    assert_eq!(fixture.state.background_jobs.active_count(), 1);
    // A running job is followed, not reported.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        0
    );

    set_job("job-exit", exited("job-exit exited with status 0"));
    fixture.until_unfollowed("job-exit").await;
    let records = notifications(&fixture.state, fixture.session).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let origin = records[0].submission.admission.origin.as_ref().unwrap();
    assert_eq!(origin.correlation_id.as_deref(), Some("job:job-exit:exit"));
    assert_eq!(origin.display_label.as_deref(), Some("Background command"));
    assert!(records[0].submission.text.contains("status 0"));

    // Reporting the same exit again (as a repeated registration would) delivers nothing new.
    assert!(responded(&fixture.register("job-exit")));
    fixture.until_unfollowed("job-exit").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        1
    );
    assert_eq!(fixture.state.background_jobs.active_count(), 0);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_and_already_reported_jobs_send_nothing() {
    let fixture = Box::pin(Fixture::new()).await;
    // Not known to the plugin, as after a daemon restart.
    assert!(responded(&fixture.register("job-forgotten")));
    // Exited, but the plugin declines because the session already learned of the exit.
    set_job(
        "job-reported",
        StatusResponse::Exited { notification: None },
    );
    assert!(responded(&fixture.register("job-reported")));
    fixture.until_unfollowed("job-forgotten").await;
    fixture.until_unfollowed("job-reported").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        0
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_the_session_terminates_its_jobs() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-owned", StatusResponse::Running);
    assert!(responded(&fixture.register("job-owned")));
    // Another session's job is left alone.
    let other = SessionId::new();
    set_job("job-other", StatusResponse::Running);
    fixture
        .state
        .background_jobs
        .bind(PLUGIN, "job-other", other, true, None)
        .unwrap();

    end_session(&fixture.state, fixture.session).await;
    assert!(TERMINATED.lock().unwrap().contains(&"job-owned".to_owned()));
    assert!(!TERMINATED.lock().unwrap().contains(&"job-other".to_owned()));
    assert_eq!(
        fixture.state.background_jobs.owner(PLUGIN, "job-owned"),
        None
    );
    assert_eq!(
        fixture.state.background_jobs.owner(PLUGIN, "job-other"),
        Some(other)
    );
    fixture
        .state
        .background_jobs
        .release(PLUGIN, "job-other", true);
    drop(fixture);
}

#[test]
fn registrations_are_unique_and_bounded() {
    let jobs = BackgroundJobs::default();
    let session = SessionId::new();
    jobs.bind(PLUGIN, "job", session, true, None).unwrap();
    assert!(
        jobs.bind(PLUGIN, "job", SessionId::new(), true, None)
            .is_err()
    );
    // The same identifier from another plugin is a different job.
    jobs.bind("bcode.other", "job", session, true, None)
        .unwrap();
    for index in 2..MAX_FOLLOWED_JOBS {
        jobs.bind(PLUGIN, &format!("job-{index}"), session, true, None)
            .unwrap();
    }
    assert_eq!(jobs.active_count(), MAX_FOLLOWED_JOBS);
    assert!(
        jobs.bind(PLUGIN, "one-too-many", session, true, None)
            .is_err()
    );
    assert_eq!(jobs.take_session(session).len(), MAX_FOLLOWED_JOBS);
    assert_eq!(jobs.active_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registrations_survive_a_restart_and_an_exit_is_delivered_once() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-durable", StatusResponse::Running);
    assert!(responded(&fixture.register("job-durable")));
    let registration = fixture.registration_path("job-durable");
    assert!(registration.exists());
    // Requests name the session's artifact directory, where the plugin keeps the job.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !ARTIFACT_ROOTS.lock().unwrap().contains_key("job-durable") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        ARTIFACT_ROOTS.lock().unwrap()["job-durable"],
        Some(
            fixture
                .root
                .path()
                .join("session-artifacts")
                .join(fixture.session.to_string())
        )
    );

    // The daemon stops while the job runs; the job exits before the next one starts.
    fixture.stop_daemon("job-durable");
    assert_eq!(fixture.state.background_jobs.active_count(), 0);
    assert!(registration.exists());
    set_job("job-durable", exited("job-durable exited with status 0"));
    recover(&fixture.state).await;
    fixture.until_unfollowed("job-durable").await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        1
    );
    assert!(!registration.exists());

    // A daemon that delivered the exit but died before removing the registration: the next one
    // finds the delivery recorded and delivers nothing new.
    fixture.left_registration("job-durable", fixture.session);
    recover(&fixture.state).await;
    fixture.until_unfollowed("job-durable").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let records = notifications(&fixture.state, fixture.session).await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(!registration.exists());
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registration_another_daemon_holds_is_left_to_it() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-held", StatusResponse::Running);
    // Another live daemon follows this job: it holds the registration's lock.
    let held = Claim::create(
        &fixture.registry(),
        &Registration {
            version: REGISTRATION_VERSION,
            plugin_id: PLUGIN.into(),
            job_id: "job-held".into(),
            session_id: fixture.session,
            holds_turn: true,
        },
    )
    .unwrap();
    recover(&fixture.state).await;
    assert_eq!(
        fixture.state.background_jobs.owner(PLUGIN, "job-held"),
        None
    );
    // Once that daemon is gone, the next startup takes the job over.
    drop(held);
    recover(&fixture.state).await;
    assert_eq!(
        fixture.state.background_jobs.owner(PLUGIN, "job-held"),
        Some(fixture.session)
    );
    fixture
        .state
        .background_jobs
        .release(PLUGIN, "job-held", true);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jobs_of_sessions_deleted_while_down_are_terminated_at_startup() {
    let fixture = Box::pin(Fixture::new()).await;
    let deleted = SessionId::new();
    let artifacts = fixture
        .root
        .path()
        .join("session-artifacts")
        .join(deleted.to_string());
    std::fs::create_dir_all(artifacts.join("shell-jobs")).unwrap();
    std::fs::write(artifacts.join("shell-jobs").join("job-orphan.log"), b"x").unwrap();
    set_job("job-orphan", StatusResponse::Running);
    fixture.left_registration("job-orphan", deleted);

    recover(&fixture.state).await;
    assert!(
        TERMINATED
            .lock()
            .unwrap()
            .contains(&"job-orphan".to_owned())
    );
    assert_eq!(
        ARTIFACT_ROOTS.lock().unwrap()["job-orphan"],
        Some(artifacts.clone())
    );
    assert!(!artifacts.exists());
    assert!(!fixture.registration_path("job-orphan").exists());
    assert_eq!(
        fixture.state.background_jobs.owner(PLUGIN, "job-orphan"),
        None
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_the_session_removes_the_registrations_of_its_jobs() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-registered", StatusResponse::Running);
    assert!(responded(&fixture.register("job-registered")));
    assert!(fixture.registration_path("job-registered").exists());
    end_session(&fixture.state, fixture.session).await;
    assert!(!fixture.registration_path("job-registered").exists());
    drop(fixture);
}

/// Submit `text` to the fixture session, steering its live turn or as a turn of its own.
async fn submit(fixture: &Fixture, text: &str, steer: bool) {
    crate::enqueue_prompt_submission(
        &fixture.state,
        fixture.session,
        bcode_session_models::ClientId::new(),
        bcode_session_models::SubmissionId(format!("test-{}", SessionId::new())),
        text.into(),
        if steer {
            bcode_session_models::SubmissionPlacement::Steer
        } else {
            bcode_session_models::SubmissionPlacement::FollowUp
        },
        false,
        bcode_session_models::TurnAdmissionMetadata::default(),
    )
    .await
    .expect("accepted");
}

/// Provider answers and finished turns of the session so far.
async fn answers_and_finished(fixture: &Fixture) -> (usize, usize) {
    let history = fixture
        .state
        .sessions
        .session_history(fixture.session)
        .await
        .unwrap();
    let count = |matches: fn(&SessionEventKind) -> bool| {
        history.iter().filter(|event| matches(&event.kind)).count()
    };
    (
        count(|kind| {
            matches!(
                kind,
                SessionEventKind::PositionedAssistantResponseSegment { .. }
            )
        }),
        count(|kind| matches!(kind, SessionEventKind::ModelTurnFinished { .. })),
    )
}

async fn until(fixture: &Fixture, what: &str, expected: (usize, usize)) {
    let reached = tokio::time::timeout(Duration::from_secs(30), async {
        while answers_and_finished(fixture).await != expected {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "{what}: expected {expected:?}, got {:?}",
        answers_and_finished(fixture).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_sleeps_until_its_job_reports_and_wakes_for_the_user() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    set_job("job-sleep", StatusResponse::Running);
    assert!(responded(&fixture.register("job-sleep")));
    submit(&fixture, "echo-all start", false).await;
    until(&fixture, "the model answers", (answers + 1, finished)).await;
    // The turn stays open and asks the model nothing.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        answers_and_finished(&fixture).await,
        (answers + 1, finished)
    );

    // A message from the user wakes the same turn, which then sleeps again.
    submit(&fixture, "echo-all how is it going", true).await;
    until(&fixture, "the user is answered", (answers + 2, finished)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        answers_and_finished(&fixture).await,
        (answers + 2, finished)
    );

    // The exit wakes it once more; nothing is open then, so it ends.
    set_job("job-sleep", exited("job-sleep exited with status 0"));
    until(&fixture, "the turn ends", (answers + 3, finished + 1)).await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        1
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_left_running_does_not_hold_the_turn() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    set_job("job-server", StatusResponse::Running);
    assert!(responded(&fixture.register("job-server")));
    submit(&fixture, "echo-all start", false).await;
    until(&fixture, "the model answers", (answers + 1, finished)).await;
    // Released while the turn sleeps on it.
    assert!(responded(
        &fixture.register_holding("job-server", Some(false))
    ));
    until(&fixture, "the turn ends", (answers + 1, finished + 1)).await;
    assert!(
        fixture
            .state
            .background_jobs
            .owner(PLUGIN, "job-server")
            .is_some()
    );
    set_job("job-server", StatusResponse::Unknown);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_input_runs_while_the_job_continues() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    set_job("job-queued", StatusResponse::Running);
    assert!(responded(&fixture.register("job-queued")));
    submit(&fixture, "echo-all first", false).await;
    until(&fixture, "the model answers", (answers + 1, finished)).await;
    submit(&fixture, "echo-all second", false).await;
    // The first turn makes room; the second sleeps on the same job.
    until(&fixture, "the second runs", (answers + 2, finished + 1)).await;
    set_job("job-queued", exited("job-queued exited"));
    until(&fixture, "the second ends", (answers + 3, finished + 2)).await;
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_ledger_item_continues_the_turn_until_it_pauses_visibly() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    let cancel_state = TurnCancelState::default();
    let recorded = native_delegation::invocation(
        &fixture.state,
        native_delegation::Caller {
            session_id: fixture.session,
            plugin_id: "bcode.harness",
            invocation_id: "ledger",
            cancel_state: &cancel_state,
        },
        ToolInvocationServiceRequest {
            request_id: "ledger".into(),
            invocation_id: "ledger".into(),
            route_id: Some(native_delegation_contract::INTERFACE_ID_STR.into()),
            interface_id: native_delegation_contract::INTERFACE_ID_STR.into(),
            operation: native_delegation_contract::OP_LEDGER.as_str().into(),
            payload: serde_json::json!({ "request": {
                "changes": [{"action": "add", "id": "docs", "text": "write the docs"}],
            }}),
        },
    )
    .await;
    assert!(responded(&recorded), "{recorded:?}");
    submit(&fixture, "echo-all start", false).await;
    // The first answer and three continuations, all in one turn.
    until(&fixture, "the turn pauses", (answers + 4, finished + 1)).await;
    let history = fixture
        .state
        .sessions
        .session_history(fixture.session)
        .await
        .unwrap();
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::SystemMessage { text, .. }
            if text.contains("Paused with unfinished work") && text.contains("write the docs")
    )));
    // No message was invented on the user's behalf.
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(
                &event.kind,
                SessionEventKind::UserMessage { .. } | SessionEventKind::SubmissionAccepted { .. }
            ))
            .count(),
        2
    );
    drop(fixture);
}
