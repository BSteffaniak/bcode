//! Background-job exit notifications, with a fake provider and a fake plugin whose jobs the
//! tests start, finish and forget.

use super::*;
use crate::tests::{load_test_plugins, shared_test_plugin, test_server_state};
use crate::{SessionManager, TurnCancelState, native_delegation};
use bcode_plugin_sdk::background_job::{Notification, TerminateResponse, view_contract};
use bcode_plugin_sdk::notifications::{self, NotificationFeed};
use bcode_session_models::delegation::{
    NativeDelegateRequest, NativeDelegationLimits, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;
use bcode_session_models::{SessionEventKind, SubmissionRecord};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::LazyLock;

const PLUGIN: &str = "bcode.fake-jobs";
const MANIFEST: &str = "id='bcode.fake-jobs'\nname='Jobs'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='background-job/v1'\nname='Jobs'\n[[services]]\nclass='control'\ninterface_id='background-job-view/v1'\nname='Job view'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// The same jobs from a plugin that tells of them.
const TELLING: &str = "bcode.telling-jobs";
/// And from one that says that it does, but whose notices always break off.
const BROKEN: &str = "bcode.broken-jobs";

fn telling_manifest<const BREAKS: bool>() -> &'static str {
    static MANIFESTS: LazyLock<[String; 2]> = LazyLock::new(|| {
        [TELLING, BROKEN].map(|id| {
            format!(
                "id='{id}'\nname='Jobs'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='background-job/v1'\nname='Jobs'\n[[services]]\nclass='query'\ninterface_id='plugin-notification/v1'\nname='Notices'\n[concurrency]\ntype='concurrent'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n"
            )
        })
    });
    &MANIFESTS[usize::from(BREAKS)]
}

/// What the telling plugin tells.
static FEED: LazyLock<NotificationFeed> = LazyLock::new(NotificationFeed::new);
/// How often the host asked about each job.
static ASKED: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn asked(job_id: &str) -> usize {
    ASKED.lock().unwrap().get(job_id).copied().unwrap_or(0)
}

/// The fake plugins' jobs, by identifier: what `status` answers.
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

impl Plugin for FakeJobs {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::BackgroundJob>();
        d.provide::<dyn view_contract::v1::BackgroundJobView>();
    }
}

/// Answers as [`FakeJobs`] and tells of its jobs, unless its notices break off.
#[derive(Default)]
struct TellingJobs<const BREAKS: bool>(FakeJobs);

impl<const BREAKS: bool> Plugin for TellingJobs<BREAKS> {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::BackgroundJob>();
        d.provide::<dyn notifications::contract::v1::PluginNotificationProvider>();
    }
}

impl<const BREAKS: bool> contract::v1::BackgroundJob for TellingJobs<BREAKS> {
    fn status(
        &self,
        cx: &Call,
        request: contract::JobRequest,
    ) -> impl Future<Output = author::Result<StatusResponse>> + Send {
        self.0.status(cx, request)
    }

    fn terminate(
        &self,
        cx: &Call,
        request: contract::JobRequest,
    ) -> impl Future<Output = author::Result<TerminateResponse>> + Send {
        self.0.terminate(cx, request)
    }
}

impl<const BREAKS: bool> notifications::contract::v1::PluginNotificationProvider
    for TellingJobs<BREAKS>
{
    fn watch(
        &self,
        _cx: &Call,
        request: notifications::WatchSubject,
        events: TypedServiceEventSink<notifications::PluginNotification>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        assert_eq!(request.interface_id, contract::INTERFACE_ID_STR);
        let cancellation = if BREAKS {
            // It tells once that it is there.
            let ended = ServiceCancellation::default();
            ended.cancel();
            ended
        } else {
            ServiceCancellation::from_shared(cancellation)
        };
        FEED.serve(&events, &cancellation);
        std::future::ready(Ok(()))
    }
}

fn telling_plugin<const BREAKS: bool>() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(telling_manifest::<BREAKS>(), || {
        fixture_definition!(
            TellingJobs<BREAKS>,
            telling_manifest::<BREAKS>(),
            [
                (
                    contract::SERVICE_DESCRIPTOR,
                    bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES
                ),
                (
                    notifications::contract::SERVICE_DESCRIPTOR,
                    bcode_plugin_models::notification::bpdl::SERVICE_PACKAGES
                )
            ]
        )
    })
}

fn record_artifact_root(request: &contract::JobRequest) {
    ARTIFACT_ROOTS.lock().unwrap().insert(
        request.job_id.clone(),
        request.artifact_root.clone().map(std::path::PathBuf::from),
    );
}

impl contract::v1::BackgroundJob for FakeJobs {
    fn status(
        &self,
        _cx: &Call,
        request: contract::JobRequest,
    ) -> impl Future<Output = author::Result<StatusResponse>> + Send {
        record_artifact_root(&request);
        *(ASKED.lock().unwrap())
            .entry(request.job_id.clone())
            .or_default() += 1;
        let status = JOBS
            .lock()
            .unwrap()
            .get(&request.job_id)
            .cloned()
            .unwrap_or(StatusResponse::Unknown);
        std::future::ready(Ok(status))
    }

    fn terminate(
        &self,
        _cx: &Call,
        request: contract::JobRequest,
    ) -> impl Future<Output = author::Result<TerminateResponse>> + Send {
        record_artifact_root(&request);
        let known = JOBS.lock().unwrap().remove(&request.job_id).is_some();
        TERMINATED.lock().unwrap().push(request.job_id);
        std::future::ready(Ok(TerminateResponse { known }))
    }
}

fn fake_jobs_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(MANIFEST, || {
        fixture_definition!(
            FakeJobs,
            MANIFEST,
            [
                (
                    contract::SERVICE_DESCRIPTOR,
                    bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES
                ),
                (
                    view_contract::SERVICE_DESCRIPTOR,
                    bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES
                )
            ]
        )
    })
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
                enabled: BTreeSet::from(
                    ["bcode.fake-provider", PLUGIN, TELLING, BROKEN].map(Into::into),
                ),
                disabled: BTreeSet::new(),
            },
            &[
                shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                fake_jobs_plugin(),
                telling_plugin::<false>(),
                telling_plugin::<true>(),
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
            native_delegation::by_name::invocation(
                &state,
                native_delegation::Caller {
                    session_id: parent,
                    plugin_id: "bcode.harness",
                    invocation_id: "setup",
                    cancel_state: &cancel_state,
                },
                operation.to_owned(),
                payload,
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
            matches!(
                delegated,
                native_delegation::by_name::Answer::Responded { .. }
            ),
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
            matches!(waited, native_delegation::by_name::Answer::Responded { .. }),
            "{waited:?}"
        );
        Self {
            root,
            state,
            session,
        }
    }

    fn register(&self, job_id: &str) -> bool {
        self.register_holding(job_id, None)
    }

    /// Register jobs of another fake plugin.
    fn register_with(&self, plugin_id: &str, job_ids: &[String]) {
        for job_id in job_ids {
            let request = RegisterRequest {
                job_id: job_id.clone(),
                holds_turn: None,
            };
            register(&self.state, self.session, plugin_id, request).expect("registered");
        }
    }

    /// Returns when no job is followed any more.
    async fn until_none_is_followed(&self) {
        let none = async {
            while self.state.background_jobs.active_count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), none)
            .await
            .expect("every end was noticed");
    }

    fn register_holding(&self, job_id: &str, holds_turn: Option<bool>) -> bool {
        let request = RegisterRequest {
            job_id: job_id.into(),
            holds_turn,
        };
        register(&self.state, self.session, PLUGIN, request).is_ok()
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
                .is_some_and(|origin| [PLUGIN, TELLING, BROKEN].contains(&&*origin.producer))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exit_is_delivered_once_to_the_session_that_owns_the_job() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-exit", StatusResponse::Running);
    assert!(fixture.register("job-exit"));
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
    assert!(fixture.register("job-exit"));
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
async fn a_plugin_that_tells_of_its_jobs_is_not_asked_again_and_again() {
    let fixture = Box::pin(Fixture::new()).await;
    // More than the notices remember, so that ends at once can only be told as "anything".
    let jobs = (0..100).map(|job| format!("told-{job}"));
    let jobs: Vec<_> = jobs.collect();
    for job in &jobs {
        set_job(job, StatusResponse::Running);
    }
    fixture.register_with(TELLING, &jobs);
    let quiet = async {
        while jobs.iter().any(|job| asked(job) == 0) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), quiet)
        .await
        .expect("each is asked about once");
    tokio::time::sleep(POLL_INTERVAL * 4).await;
    let before: Vec<_> = jobs.iter().map(|job| asked(job)).collect();
    tokio::time::sleep(POLL_INTERVAL * 20).await;
    // Notices of other jobs change nothing.
    FEED.notify(["told-by-nobody"]);
    tokio::time::sleep(POLL_INTERVAL * 4).await;
    let after: Vec<_> = jobs.iter().map(|job| asked(job)).collect();
    assert_eq!(after, before);

    // One ends, and the others are left alone.
    set_job(&jobs[0], exited("told-0 ended"));
    FEED.notify([&*jobs[0]]);
    let one = async {
        while fixture.state.background_jobs.active_count() == jobs.len() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), one)
        .await
        .expect("its end is noticed");
    assert_eq!(asked(&jobs[1]), after[1]);

    // The others end together.
    for job in &jobs[1..] {
        set_job(job, exited(&format!("{job} ended")));
        FEED.notify([&**job]);
    }
    fixture.until_none_is_followed().await;
    let records = notifications(&fixture.state, fixture.session).await;
    assert_eq!(records.len(), jobs.len());
    // Nobody listens any more.
    let left = async {
        while fixture.state.plugin_notifications.feed_count() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), left)
        .await
        .expect("the notices are given back");
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_that_no_notice_names_is_found() {
    let fixture = Box::pin(Fixture::new()).await;
    // It ended before anybody listened, as while no daemon ran.
    let early = "told-early".to_owned();
    set_job(&early, exited("told-early ended"));
    fixture.register_with(TELLING, &[early]);
    fixture.until_none_is_followed().await;
    // The notices break off again and again.
    let broken = "told-broken".to_owned();
    set_job(&broken, StatusResponse::Running);
    fixture.register_with(BROKEN, std::slice::from_ref(&broken));
    tokio::time::sleep(POLL_INTERVAL * 10).await;
    assert!(asked(&broken) > 4, "{}", asked(&broken));
    set_job(&broken, exited("told-broken ended"));
    fixture.until_none_is_followed().await;
    let records = notifications(&fixture.state, fixture.session).await;
    assert_eq!(records.len(), 2);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_listens_for_the_jobs_of_an_ended_session() {
    let fixture = Box::pin(Fixture::new()).await;
    let job = "told-ended".to_owned();
    set_job(&job, StatusResponse::Running);
    fixture.register_with(TELLING, std::slice::from_ref(&job));
    let asks = async {
        while asked(&job) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), asks)
        .await
        .expect("it is followed");
    end_session(&fixture.state, fixture.session).await;
    assert!(TERMINATED.lock().unwrap().contains(&job));
    let left = async {
        while fixture.state.plugin_notifications.feed_count() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), left)
        .await
        .expect("the notices are given back");
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_and_already_reported_jobs_send_nothing() {
    let fixture = Box::pin(Fixture::new()).await;
    // Not known to the plugin, as after a daemon restart.
    assert!(fixture.register("job-forgotten"));
    // Exited, but the plugin declines because the session already learned of the exit.
    set_job(
        "job-reported",
        StatusResponse::Exited { notification: None },
    );
    assert!(fixture.register("job-reported"));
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
    assert!(fixture.register("job-owned"));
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
    assert!(fixture.register("job-durable"));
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
    assert!(fixture.register("job-registered"));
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
    assert!(fixture.register("job-sleep"));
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
async fn two_jobs_report_once_each_while_the_user_steers() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    for id in ["job-first", "job-second"] {
        set_job(id, StatusResponse::Running);
        assert!(fixture.register(id));
    }
    submit(&fixture, "echo-all start", false).await;
    until(&fixture, "sleep on both jobs", (answers + 1, finished)).await;
    set_job("job-second", exited("job-second exited"));
    submit(&fixture, "echo-all progress?", true).await;
    fixture.until_unfollowed("job-second").await;
    set_job("job-first", exited("job-first exited"));
    fixture.until_unfollowed("job-first").await;
    let reports = notifications(&fixture.state, fixture.session).await;
    drop(fixture);
    assert_eq!(reports.len(), 2);
    for id in ["job-first", "job-second"] {
        assert!(
            reports
                .iter()
                .any(|record| record.submission.text.contains(id))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_left_running_does_not_hold_the_turn() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    set_job("job-server", StatusResponse::Running);
    assert!(fixture.register("job-server"));
    submit(&fixture, "echo-all start", false).await;
    until(&fixture, "the model answers", (answers + 1, finished)).await;
    // Released while the turn sleeps on it.
    assert!(fixture.register_holding("job-server", Some(false)));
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
    assert!(fixture.register("job-queued"));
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
async fn a_blocked_ledger_does_not_repeat_answers() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    let recorded = native_delegation::by_name::invocation(
        &fixture.state,
        native_delegation::Caller {
            session_id: fixture.session,
            plugin_id: "bcode.harness",
            invocation_id: "ledger",
            cancel_state: &TurnCancelState::default(),
        },
        native_delegation_contract::OP_LEDGER.as_str(),
        serde_json::json!({"changes": [
            {"action":"add", "id":"access", "text":"check access", "state":"blocked", "reason":"needs user approval"}
        ]}),
    ).await;
    assert!(
        matches!(
            recorded,
            native_delegation::by_name::Answer::Responded { .. }
        ),
        "{recorded:?}"
    );
    submit(&fixture, "echo-all start", false).await;
    until(&fixture, "first answer", (answers + 1, finished + 1)).await;
    submit(&fixture, "echo-all follow-up", false).await;
    until(&fixture, "follow-up answer", (answers + 2, finished + 2)).await;
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_ledger_item_continues_the_turn_until_it_pauses_visibly() {
    let fixture = Box::pin(Fixture::new()).await;
    let (answers, finished) = answers_and_finished(&fixture).await;
    let cancel_state = TurnCancelState::default();
    let recorded = native_delegation::by_name::invocation(
        &fixture.state,
        native_delegation::Caller {
            session_id: fixture.session,
            plugin_id: "bcode.harness",
            invocation_id: "ledger",
            cancel_state: &cancel_state,
        },
        native_delegation_contract::OP_LEDGER.as_str(),
        serde_json::json!({
            "changes": [{"action": "add", "id": "docs", "text": "write the docs"}],
        }),
    )
    .await;
    assert!(
        matches!(
            recorded,
            native_delegation::by_name::Answer::Responded { .. }
        ),
        "{recorded:?}"
    );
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

/// System messages of the fixture session that name `job_id`.
async fn shown(fixture: &Fixture, job_id: &str) -> Vec<String> {
    fixture
        .state
        .sessions
        .session_history(fixture.session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::SystemMessage { text, .. } if text.contains(job_id) => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exit_whose_delivery_failed_is_delivered_once_by_the_same_daemon() {
    let fixture = Box::pin(Fixture::new()).await;
    // Delivery refuses an empty notification.
    set_job("job-retry", exited(" "));
    assert!(fixture.register("job-retry"));
    fixture.until_unfollowed("job-retry").await;
    let registration = fixture.registration_path("job-retry");
    assert!(registration.exists(), "a released job stays registered");
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        0
    );

    set_job("job-retry", exited("job-retry exited with status 0"));
    start(&fixture.state);
    tokio::time::timeout(Duration::from_secs(20), async {
        while registration.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the running daemon finds the job again");
    // Later sweeps find nothing to deliver.
    tokio::time::sleep(4 * SWEEP_INTERVAL).await;
    let records = notifications(&fixture.state, fixture.session).await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(shown(&fixture, "job-retry").await.len(), 0);
    fixture.state.request_shutdown();
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_daemon_takes_over_the_job_of_one_that_ended() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-orphaned", exited("job-orphaned exited"));
    let held = Claim::create(
        &fixture.registry(),
        &Registration {
            version: REGISTRATION_VERSION,
            plugin_id: PLUGIN.into(),
            job_id: "job-orphaned".into(),
            session_id: fixture.session,
            holds_turn: true,
        },
    )
    .unwrap();
    start(&fixture.state);
    tokio::time::sleep(4 * SWEEP_INTERVAL).await;
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        0,
        "the other daemon still follows the job"
    );
    drop(held);
    let registration = fixture.registration_path("job-orphaned");
    tokio::time::timeout(Duration::from_secs(20), async {
        while registration.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the surviving daemon takes the job over");
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        1
    );
    fixture.state.request_shutdown();
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_that_can_never_be_reported_is_shown_in_its_session() {
    let fixture = Box::pin(Fixture::new()).await;
    set_job("job-undeliverable", exited(" "));
    assert!(fixture.register("job-undeliverable"));
    // No plugin answers for this one.
    let silent = Registration {
        version: REGISTRATION_VERSION,
        plugin_id: "bcode.not-loaded".into(),
        job_id: "job-silent".into(),
        session_id: fixture.session,
        holds_turn: true,
    };
    drop(Claim::create(&fixture.registry(), &silent).unwrap());
    start(&fixture.state);
    let files = [
        fixture.registration_path("job-undeliverable"),
        fixture
            .registry()
            .join(Claim::file_name(&silent.plugin_id, &silent.job_id)),
    ];
    tokio::time::timeout(Duration::from_secs(60), async {
        while files.iter().any(|file| file.exists()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("following stops for good");
    tokio::time::sleep(4 * SWEEP_INTERVAL).await;
    for (job, says) in [
        ("job-undeliverable", "could not be notified"),
        ("job-silent", "does not answer"),
    ] {
        let messages = shown(&fixture, job).await;
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains(says), "{messages:?}");
    }
    assert_eq!(
        notifications(&fixture.state, fixture.session).await.len(),
        0
    );
    assert_eq!(fixture.state.background_jobs.active_count(), 0);
    assert_eq!(fixture.state.background_jobs.paused().len(), 0);
    fixture.state.request_shutdown();
    drop(fixture);
}

#[test]
fn released_jobs_wait_longer_after_every_failed_round() {
    let jobs = BackgroundJobs::default();
    let mut last = Duration::ZERO;
    for round in 1..=4 {
        let before = Instant::now();
        assert_eq!(jobs.pause(PLUGIN, "job"), round);
        let name = Claim::file_name(PLUGIN, "job");
        let pause = jobs.paused()[&name].until - before;
        assert!(pause > last, "{pause:?} after {last:?}");
        last = pause;
        assert!(jobs.not_due().contains(&name));
    }
    jobs.answered(PLUGIN, "job");
    assert_eq!(jobs.pause(PLUGIN, "job"), 1);
}

#[test]
fn successive_sweeps_reach_every_registration() {
    let dir = tempfile::tempdir().unwrap();
    let total = MAX_SCANNED_REGISTRATIONS + 3;
    for index in 0..total {
        std::fs::write(dir.path().join(format!("{index:05}.json")), b"").unwrap();
    }
    std::fs::write(dir.path().join("other.txt"), b"").unwrap();
    let skip = BTreeSet::from(["00000.json".to_owned()]);
    let (first, more) = sweep_page(dir.path(), None, &skip);
    assert!(more);
    assert_eq!(first.len(), MAX_SCANNED_REGISTRATIONS);
    assert_eq!(first[0], "00001.json");
    let (rest, more) = sweep_page(dir.path(), first.last().map(String::as_str), &skip);
    assert!(!more);
    assert_eq!(rest, ["01025.json", "01026.json"]);
}

#[path = "background_job_operations_tests.rs"]
mod operations;

#[test]
fn a_registration_being_rewritten_still_counts_as_followed() {
    let directory = tempfile::tempdir().unwrap();
    let registration = Registration {
        version: REGISTRATION_VERSION,
        plugin_id: "test.jobs".to_owned(),
        job_id: "job-1".to_owned(),
        session_id: SessionId::new(),
        holds_turn: true,
    };
    let mut claim = Claim::create(directory.path(), &registration).unwrap();
    let followed = BTreeMap::from([(registration.session_id, Registered::Followed)]);
    assert_eq!(stored_sessions(directory.path()).unwrap(), followed);

    // The reader comes between the truncation and the write.
    claim.file.set_len(0).unwrap();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| stored_sessions(directory.path()));
        std::thread::sleep(REREAD_PAUSE * 4);
        claim.write(&registration).unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), followed);
    });

    // The writer stops in the middle of it: the job is followed, but nobody can say whose it is.
    claim.file.set_len(10).unwrap();
    assert!(stored_sessions(directory.path()).is_err());

    // Without a holder it is damaged and must not get in the way for ever.
    drop(claim);
    assert_eq!(stored_sessions(directory.path()).unwrap(), BTreeMap::new());
}
