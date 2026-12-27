//! A person's operations on background jobs, over real IPC with the fake plugin's jobs.

use super::*;
use bcode_client::{BcodeClient, ClientError};
use bcode_session_models::{
    BackgroundJobReadRequest, BackgroundJobRef, BackgroundJobState, BackgroundJobStopCause,
    MAX_BACKGROUND_JOB_READ_BYTES, MAX_LISTED_BACKGROUND_JOBS,
};

/// One job of the fake plugin as a person sees it.
struct Shown {
    session: String,
    view: view_contract::JobView,
    log: String,
}

static SHOWN: Mutex<BTreeMap<String, Shown>> = Mutex::new(BTreeMap::new());
/// Sessions about which the fake plugin fails to answer.
static SILENT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// Jobs whose stop began and waits until the test removes them.
static STOPPING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn view(job_id: &str, state: view_contract::JobState, log: &str) -> view_contract::JobView {
    view_contract::JobView {
        job_id: job_id.to_owned(),
        command: format!("make {job_id}"),
        state,
        started_at_ms: 10,
        runtime_ms: Some(5),
        exit_code: None,
        signal: None,
        timed_out: false,
        stopped_by_user: false,
        remaining_processes: 0,
        error: None,
        output_bytes: log.len() as u64,
        output_truncated: false,
    }
}

fn show(session: SessionId, job_id: &str, log: &str) {
    SHOWN.lock().unwrap().insert(
        job_id.to_owned(),
        Shown {
            session: session.to_string(),
            view: view(job_id, view_contract::JobState::Running, log),
            log: log.to_owned(),
        },
    );
}

fn shown<T>(session: &str, job_id: &str, read: impl FnOnce(&mut Shown) -> T) -> Option<T> {
    SHOWN
        .lock()
        .unwrap()
        .get_mut(job_id)
        .filter(|job| job.session == session)
        .map(read)
}

impl view_contract::v1::BackgroundJobView for FakeJobs {
    fn list(
        &self,
        _cx: &Call,
        request: view_contract::ListRequest,
    ) -> impl Future<Output = author::Result<view_contract::ListResponse>> + Send {
        let silent = SILENT.lock().unwrap().contains(&request.session_id);
        let jobs = SHOWN
            .lock()
            .unwrap()
            .values()
            .filter(|job| job.session == request.session_id)
            .map(|job| job.view.clone())
            .collect();
        std::future::ready(if silent {
            Err(author::Error::new(1, "no answer"))
        } else {
            // More than asked for, which the host cuts.
            Ok(view_contract::ListResponse { jobs, more: false })
        })
    }

    fn read(
        &self,
        _cx: &Call,
        request: view_contract::ReadRequest,
    ) -> impl Future<Output = author::Result<view_contract::ReadResponse>> + Send {
        let output = shown(&request.session_id, &request.job_id, |job| {
            let size = job.log.len();
            let length = usize::try_from(request.max_bytes).unwrap();
            let start = request.offset.map_or_else(
                || size.saturating_sub(length),
                |offset| usize::try_from(offset).unwrap().min(size),
            );
            let end = (start + length).min(size);
            view_contract::Output {
                job: job.view.clone(),
                offset: start as u64,
                next_offset: end as u64,
                text: job.log[start..end].to_owned(),
            }
        });
        std::future::ready(Ok(view_contract::ReadResponse { output }))
    }

    async fn stop(
        &self,
        _cx: &Call,
        request: view_contract::StopRequest,
    ) -> author::Result<view_contract::StopResponse> {
        if request.job_id == "job-refused" {
            return Ok(view_contract::StopResponse {
                job: shown(&request.session_id, &request.job_id, |job| job.view.clone()),
                stopped: false,
                refused: Some("the disk is full".to_owned()),
            });
        }
        STOPPING.lock().unwrap().insert(request.job_id.clone());
        while STOPPING.lock().unwrap().contains(&request.job_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let job = shown(&request.session_id, &request.job_id, |job| {
            job.view.state = view_contract::JobState::Exited;
            job.view.signal = Some(15);
            job.view.stopped_by_user = true;
            job.view.clone()
        });
        Ok(view_contract::StopResponse {
            stopped: job.is_some(),
            job,
            refused: None,
        })
    }
}

fn reference(job_id: &str) -> BackgroundJobRef {
    BackgroundJobRef {
        plugin_id: PLUGIN.to_owned(),
        job_id: job_id.to_owned(),
    }
}

/// A daemon on a socket for the fixture's state.
struct Daemon {
    endpoint: bcode_ipc::IpcEndpoint,
    server: tokio::task::JoinHandle<()>,
    _socket: tempfile::TempDir,
}

impl Daemon {
    fn new(state: &Arc<ServerState>) -> Self {
        let socket = crate::tests::test_socket_dir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.path().join("jobs.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let state = Arc::clone(state);
        let server = tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = crate::handle_client(stream, state).await;
                });
            }
        });
        Self {
            endpoint,
            server,
            _socket: socket,
        }
    }

    fn client(&self) -> BcodeClient {
        BcodeClient::new(self.endpoint.clone())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn until_shown(what: &str, done: impl Fn() -> bool + Send + Sync) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn code(error: &ClientError) -> String {
    match error {
        ClientError::Server { code, .. } => code.clone(),
        other => panic!("unexpected error {other}"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_see_read_and_release_the_same_job() {
    let fixture = Box::pin(Fixture::new()).await;
    let daemon = Daemon::new(&fixture.state);
    let (first, second) = (daemon.client(), daemon.client());
    show(fixture.session, "job-seen", "one\ntwo\u{1b}\nthree\n");
    set_job("job-seen", StatusResponse::Running);
    assert!(responded(&fixture.register("job-seen")));

    for client in [&first, &second] {
        let list = client.list_background_jobs(fixture.session).await.unwrap();
        assert_eq!(list.jobs.len(), 1);
        assert_eq!(list.jobs[0].job, reference("job-seen"));
        assert_eq!(list.jobs[0].command, "make job-seen");
        assert!(list.jobs[0].holds_turn);
        assert_eq!(list.unavailable_plugins, Vec::<String>::new());
    }
    let read = |offset, max_bytes| BackgroundJobReadRequest {
        session_id: fixture.session,
        job: reference("job-seen"),
        offset,
        max_bytes,
    };
    // Each reads from its own offset.
    let part = first.read_background_job(read(Some(0), 4)).await.unwrap();
    assert_eq!((part.text.as_str(), part.next_offset), ("one\n", 4));
    let part = second.read_background_job(read(Some(4), 5)).await.unwrap();
    assert_eq!(part.text, "two\n", "control characters are dropped");
    let part = first
        .read_background_job(read(Some(part.next_offset), u32::MAX))
        .await
        .unwrap();
    assert_eq!(part.text, "three\n");
    assert!(!part.is_complete(), "it still runs");

    first
        .leave_background_job_running(fixture.session, reference("job-seen"))
        .await
        .unwrap();
    let list = second.list_background_jobs(fixture.session).await.unwrap();
    assert!(!list.jobs[0].holds_turn);

    // A later daemon that has not taken the job up yet still shows it.
    fixture.stop_daemon("job-seen");
    let list = second.list_background_jobs(fixture.session).await.unwrap();
    assert_eq!(list.jobs[0].state, BackgroundJobState::Running);
    let error = first
        .leave_background_job_running(fixture.session, reference("job-seen"))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "background_job_not_running");
    drop((daemon, fixture));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_session_ends_what_its_ended_jobs_left() {
    let fixture = Box::pin(Fixture::new()).await;
    // Their ends were reported, so nobody follows them any more.
    for (job_id, left) in [("job-left", 1), ("job-over", 0)] {
        show(fixture.session, job_id, "");
        shown(&fixture.session.to_string(), job_id, |job| {
            job.view.state = view_contract::JobState::Exited;
            job.view.remaining_processes = left;
        });
    }
    let other = SessionId::new();
    show(other, "job-elsewhere", "");
    crate::session_operations::delete(&fixture.state, fixture.session)
        .await
        .unwrap();
    assert_eq!(*TERMINATED.lock().unwrap(), ["job-left"]);
    assert!(ARTIFACT_ROOTS.lock().unwrap()["job-left"].is_some());

    // The same for a session that was deleted while no daemon followed its jobs.
    set_job("job-orphan", StatusResponse::Running);
    fixture.left_registration("job-orphan", other);
    recover(&fixture.state).await;
    let terminated = TERMINATED.lock().unwrap().clone();
    assert!(
        terminated.contains(&"job-elsewhere".to_owned()),
        "{terminated:?}"
    );
    drop(fixture);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_goes_on_when_its_client_disconnects() {
    let fixture = Box::pin(Fixture::new()).await;
    let daemon = Daemon::new(&fixture.state);
    let (leaving, staying) = (daemon.client(), daemon.client());
    show(fixture.session, "job-stopped", "");
    let session = fixture.session;
    let stop = tokio::spawn(async move {
        leaving
            .stop_background_job(session, reference("job-stopped"))
            .await
    });
    until_shown("the plugin was asked", || {
        STOPPING.lock().unwrap().contains("job-stopped")
    })
    .await;
    stop.abort();
    assert!(stop.await.unwrap_err().is_cancelled());
    // The other client is served meanwhile, and sees the stop end.
    let list = staying.list_background_jobs(session).await.unwrap();
    assert!(list.jobs[0].is_running());
    STOPPING.lock().unwrap().remove("job-stopped");
    until_shown("the job was stopped", || {
        shown(&session.to_string(), "job-stopped", |job| {
            job.view.stopped_by_user
        })
        .unwrap()
    })
    .await;
    let list = staying.list_background_jobs(session).await.unwrap();
    assert_eq!(list.jobs[0].stop_cause, Some(BackgroundJobStopCause::User));
    assert_eq!(list.jobs[0].state_text(), "stopped by user");
    drop((daemon, fixture));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_are_bounded_and_foreign_or_unknown_jobs_are_refused() {
    let fixture = Box::pin(Fixture::new()).await;
    let daemon = Daemon::new(&fixture.state);
    let client = daemon.client();
    let other = SessionId::new();
    show(other, "job-foreign", "secret");
    for job in [
        reference("job-foreign"),
        reference("job-none"),
        reference("../escape"),
        BackgroundJobRef {
            plugin_id: "bcode.fake-provider".to_owned(),
            job_id: "job-foreign".to_owned(),
        },
    ] {
        let error = client
            .read_background_job(BackgroundJobReadRequest {
                session_id: fixture.session,
                job: job.clone(),
                offset: None,
                max_bytes: 10,
            })
            .await
            .unwrap_err();
        assert_eq!(code(&error), "background_job_not_found", "{job:?}");
    }

    let log = "x".repeat(3 * MAX_BACKGROUND_JOB_READ_BYTES as usize);
    for index in 0..=MAX_LISTED_BACKGROUND_JOBS {
        show(fixture.session, &format!("job-many-{index}"), &log);
    }
    let list = client.list_background_jobs(fixture.session).await.unwrap();
    assert_eq!(list.jobs.len(), MAX_LISTED_BACKGROUND_JOBS);
    assert!(list.more);
    let output = client
        .read_background_job(BackgroundJobReadRequest {
            session_id: fixture.session,
            job: reference("job-many-0"),
            offset: None,
            max_bytes: u32::MAX,
        })
        .await
        .unwrap();
    assert_eq!(output.text.len(), MAX_BACKGROUND_JOB_READ_BYTES as usize);
    assert_eq!(
        output.next_offset,
        log.len() as u64,
        "the end of the output"
    );

    // A plugin that fails is named instead of looking like a session without jobs.
    SILENT.lock().unwrap().insert(fixture.session.to_string());
    let list = client.list_background_jobs(fixture.session).await.unwrap();
    assert_eq!(list.jobs.len(), 0);
    assert_eq!(list.unavailable_plugins, [PLUGIN]);
    drop((daemon, fixture));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_stop_and_a_disguised_command_are_shown_as_they_are() {
    let fixture = Box::pin(Fixture::new()).await;
    let daemon = Daemon::new(&fixture.state);
    let client = daemon.client();
    show(fixture.session, "job-refused", "");
    shown(&fixture.session.to_string(), "job-refused", |job| {
        job.view.command = "make \u{202e}gnol\u{2066}\u{2028}clean\u{200f}".to_owned();
        job.view.remaining_processes = 3;
    });
    let list = client.list_background_jobs(fixture.session).await.unwrap();
    assert_eq!(list.jobs[0].command, "make gnol clean");
    assert_eq!(list.jobs[0].remaining_processes, 3);
    let error = client
        .stop_background_job(fixture.session, reference("job-refused"))
        .await
        .unwrap_err();
    assert_eq!(code(&error), "background_job_not_stopped");
    assert!(error.to_string().contains("the disk is full"), "{error}");
    drop((daemon, fixture));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leaving_a_job_running_ends_the_turn_that_waits_for_it() {
    let fixture = Box::pin(Fixture::new()).await;
    let daemon = Daemon::new(&fixture.state);
    let client = daemon.client();
    show(fixture.session, "job-server", "");
    set_job("job-server", StatusResponse::Running);
    assert!(responded(&fixture.register("job-server")));
    let finished = async || {
        fixture
            .state
            .sessions
            .session_history(fixture.session)
            .await
            .unwrap()
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
            .count()
    };
    let before = finished().await;
    client
        .send_user_message(
            fixture.session,
            "echo-all start the server".to_owned(),
            bcode_session_models::PromptPlacement::Steering,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let history = fixture
                .state
                .sessions
                .session_history(fixture.session)
                .await
                .unwrap();
            if history.iter().any(|event| {
                matches!(&event.kind, SessionEventKind::RuntimeWorkProgress { message, .. }
                    if bcode_session_models::waits_for_background_jobs(message))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the turn waits for the job");
    assert_eq!(finished().await, before, "the turn is still open");

    client
        .leave_background_job_running(fixture.session, reference("job-server"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while finished().await == before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the turn ends");
    let list = client.list_background_jobs(fixture.session).await.unwrap();
    assert!(list.jobs[0].is_running(), "the job goes on");
    fixture.stop_daemon("job-server");
    drop((daemon, fixture));
}
