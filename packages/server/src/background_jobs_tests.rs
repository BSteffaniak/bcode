//! Background-job exit notifications, with a fake provider and a fake plugin whose jobs the
//! tests start, finish and forget.

use super::*;
use crate::tests::{load_test_plugins, shared_test_plugin, test_server_state};
use crate::{SessionManager, TurnCancelState, native_delegation};
use bcode_plugin_sdk::background_job::{HOST_INTERFACE_ID, Notification, OP_REGISTER};
use bcode_session_models::delegation::{
    NATIVE_DELEGATION_DELEGATE_OPERATION, NATIVE_DELEGATION_INTERFACE_ID,
    NATIVE_DELEGATION_WAIT_OPERATION, NativeDelegateRequest, NativeDelegationLimits,
    NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::{SessionEventKind, SubmissionRecord};
use std::collections::BTreeSet;

const PLUGIN: &str = "bcode.fake-jobs";
const MANIFEST: &str = "id='bcode.fake-jobs'\nname='Jobs'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='bcode.background-job/v1'\nname='Jobs'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// The fake plugin's jobs, by identifier: what `status` answers.
static JOBS: Mutex<BTreeMap<String, StatusResponse>> = Mutex::new(BTreeMap::new());
/// Jobs the host asked the fake plugin to terminate.
static TERMINATED: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
        let request: JobRequest = context.request.payload_json().unwrap();
        if context.request.operation == OP_TERMINATE {
            TERMINATED.lock().unwrap().push(request.job_id.clone());
            let known = JOBS.lock().unwrap().remove(&request.job_id).is_some();
            return bcode_plugin_sdk::ServiceResponse::json(&TerminateResponse { known }).unwrap();
        }
        let status = JOBS
            .lock()
            .unwrap()
            .get(&request.job_id)
            .cloned()
            .unwrap_or(StatusResponse::Unknown);
        bcode_plugin_sdk::ServiceResponse::json(&status).unwrap()
    }
}

struct Fixture {
    _root: tempfile::TempDir,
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
                    route_id: Some(NATIVE_DELEGATION_INTERFACE_ID.into()),
                    interface_id: NATIVE_DELEGATION_INTERFACE_ID.into(),
                    operation: operation.into(),
                    payload,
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
            NATIVE_DELEGATION_DELEGATE_OPERATION,
            serde_json::to_value(request).unwrap(),
        )
        .await;
        assert!(
            matches!(delegated, ToolInvocationServiceResolution::Responded { .. }),
            "{delegated:?}"
        );
        let waited = call(
            NATIVE_DELEGATION_WAIT_OPERATION,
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
            _root: root,
            state,
            session,
        }
    }

    fn register(&self, job_id: &str) -> ToolInvocationServiceResolution {
        register(
            &self.state,
            self.session,
            PLUGIN,
            &ToolInvocationServiceRequest {
                invocation_id: "call".into(),
                request_id: format!("register-{job_id}"),
                route_id: None,
                interface_id: HOST_INTERFACE_ID.into(),
                operation: OP_REGISTER.into(),
                payload: serde_json::json!({ "job_id": job_id }),
            },
        )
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
        .bind(PLUGIN, "job-other", other)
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
    fixture.state.background_jobs.release(PLUGIN, "job-other");
    drop(fixture);
}

#[test]
fn registrations_are_unique_and_bounded() {
    let jobs = BackgroundJobs::default();
    let session = SessionId::new();
    jobs.bind(PLUGIN, "job", session).unwrap();
    assert!(jobs.bind(PLUGIN, "job", SessionId::new()).is_err());
    // The same identifier from another plugin is a different job.
    jobs.bind("bcode.other", "job", session).unwrap();
    for index in 2..MAX_FOLLOWED_JOBS {
        jobs.bind(PLUGIN, &format!("job-{index}"), session).unwrap();
    }
    assert_eq!(jobs.active_count(), MAX_FOLLOWED_JOBS);
    assert!(jobs.bind(PLUGIN, "one-too-many", session).is_err());
    assert_eq!(jobs.take_session(session).len(), MAX_FOLLOWED_JOBS);
    assert_eq!(jobs.active_count(), 0);
}
