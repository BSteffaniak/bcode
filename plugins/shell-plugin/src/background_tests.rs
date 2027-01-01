use super::*;

/// File in a fixture's artifact directory that, while it exists, is the supervisors' clock
/// (milliseconds since the Unix epoch) for that fixture's job deadlines.
const SUPERVISOR_CLOCK: &str = "supervisor-clock";

/// Runs the job supervisor when this test binary is started as one (see [`Fixture::new`]).
#[test]
fn supervisor_process() {
    if let Some(record) = std::env::var_os(supervisor::RECORD_ENV) {
        let record = PathBuf::from(record);
        // The record is `<artifacts>/shell-jobs/<id>.json`.
        let clock_file = record
            .parent()
            .and_then(Path::parent)
            .map(|artifacts| artifacts.join(SUPERVISOR_CLOCK));
        let clock = || {
            clock_file
                .as_deref()
                .and_then(|file| std::fs::read_to_string(file).ok())
                .and_then(|text| text.trim().parse().ok())
                .unwrap_or_else(supervisor::now_ms)
        };
        std::process::exit(supervisor::supervise_with_clock(&record, &clock));
    }
}

/// Accepts (or refuses) and records job identifiers.
#[derive(Debug, Default)]
struct FakeHost {
    refuse: bool,
    registered: Mutex<Vec<String>>,
    /// Jobs the session's turn does not wait for.
    released: Mutex<Vec<String>>,
    /// A message waits for the invoking turn.
    message_waiting: std::sync::atomic::AtomicBool,
}

impl JobHost for FakeHost {
    fn register(&self, job_id: &str, holds_turn: bool) -> Result<(), String> {
        if self.refuse {
            return Err("the host refused the background job: too many jobs".to_owned());
        }
        if !holds_turn {
            self.released.lock().unwrap().push(job_id.to_owned());
        }
        self.registered.lock().unwrap().push(job_id.to_owned());
        Ok(())
    }

    fn input_waiting(&self) -> bool {
        self.message_waiting
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: FakeHost,
    /// The job table of the current "daemon"; [`Fixture::restart`] replaces it.
    jobs: BackgroundJobs,
    supervisor: PathBuf,
}

const LIMITS: Limits = Limits {
    per_session: 4,
    total: 8,
    max_log_bytes: 1024 * 1024,
};

const fn never() -> bool {
    false
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A supervisor that runs this test binary's `supervisor_process` test, standing in for the Bcode
/// executable.
///
/// A job starts `<supervisor> __bcode-shell-job-supervisor` in its working directory, which is the
/// fixture's: `/bin/sh` reads the script of that name there. The script is not itself an
/// executable, because macOS checks a new executable before its first run, and while it checks
/// others (a build's fresh binaries) that takes longer than a supervisor may take to start.
fn supervisor_shell(dir: &Path) -> PathBuf {
    std::fs::write(
        dir.join(supervisor::PROCESS_MARKER),
        format!(
            "exec '{}' --exact background::tests::supervisor_process --nocapture --test-threads=1 -q\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    PathBuf::from("/bin/sh")
}

impl Fixture {
    fn new() -> Self {
        Self::with_host(FakeHost::default())
    }

    fn with_host(host: FakeHost) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = supervisor_shell(dir.path());
        Self {
            dir,
            host,
            jobs: BackgroundJobs::default(),
            supervisor,
        }
    }

    fn artifacts(&self) -> &Path {
        self.dir.path()
    }

    /// Forget everything in memory, as a daemon restart does; jobs keep running.
    fn restart(&mut self) {
        self.jobs = BackgroundJobs::default();
    }

    fn spawn(&self, command: &str, timeout_ms: Option<u64>) -> Spawn {
        Spawn {
            command: command.to_owned(),
            program: "bash".to_owned(),
            args: vec![
                "-o".into(),
                "pipefail".into(),
                "-c".into(),
                command.to_owned(),
            ],
            cwd: Some(self.dir.path().to_path_buf()),
            remove_env: Vec::new(),
            set_env: Vec::new(),
            environment_notice: None,
            direnv: None,
            timeout_ms,
            moved_from_foreground: false,
            supervisor: self.supervisor.clone(),
        }
    }

    fn start_spawn(
        &self,
        session: &str,
        spawn: &Spawn,
        limits: Limits,
        cancelled: &dyn Fn() -> bool,
    ) -> (serde_json::Value, bool) {
        let response = self.jobs.start(
            &Owner {
                session_id: session,
                host: &self.host,
                artifact_dir: self.dir.path(),
                holds_turn: true,
            },
            spawn,
            limits,
            cancelled,
        );
        let value = serde_json::from_str(&response.output)
            .unwrap_or_else(|_| serde_json::Value::String(response.output.clone()));
        (value, response.is_error)
    }

    fn start_in(
        &self,
        session: &str,
        command: &str,
        limits: Limits,
        cancelled: &dyn Fn() -> bool,
    ) -> (serde_json::Value, bool) {
        self.start_spawn(session, &self.spawn(command, None), limits, cancelled)
    }

    fn start(&self, command: &str) -> serde_json::Value {
        let (value, is_error) = self.start_in("session-a", command, LIMITS, &never);
        assert!(!is_error, "{value}");
        value
    }

    fn start_with_timeout(&self, command: &str, timeout_ms: u64) -> serde_json::Value {
        let (value, is_error) = self.start_spawn(
            "session-a",
            &self.spawn(command, Some(timeout_ms)),
            LIMITS,
            &never,
        );
        assert!(!is_error, "{value}");
        value
    }

    fn job(&self, session: &str, arguments: serde_json::Value) -> serde_json::Value {
        let arguments: JobArguments = serde_json::from_value(arguments).unwrap();
        let response = self.jobs.job_tool(
            session,
            Some(self.artifacts()),
            &self.host,
            &arguments,
            &never,
        );
        serde_json::from_str(&response.output).unwrap()
    }

    fn wait(&self, job_id: &str) -> serde_json::Value {
        self.job(
            "session-a",
            json!({"job_id": job_id, "action": "wait", "timeout_ms": 20_000}),
        )
    }

    /// The host's status request, which names the session's artifacts.
    fn request(&self, job_id: &str) -> JobRequest {
        JobRequest {
            job_id: job_id.to_owned(),
            artifact_root: Some(self.artifacts().display().to_string()),
        }
    }

    /// Ask for the job's status until it is no longer running.
    fn until_finished(&self, job_id: &str) -> StatusResponse {
        let request = self.request(job_id);
        let mut status = StatusResponse::Running;
        until("the job finishes", || {
            status = self.jobs.status(&request);
            status != StatusResponse::Running
        });
        status
    }

    fn files(&self, job_id: &str) -> JobFiles {
        JobFiles::new(&jobs_dir(self.artifacts()), job_id).unwrap()
    }

    /// Set the clock the fixture's job supervisors judge deadlines by.
    fn set_supervisor_clock(&self, now_ms: u64) {
        let staged = self.dir.path().join(format!("{SUPERVISOR_CLOCK}.new"));
        std::fs::write(&staged, now_ms.to_string()).unwrap();
        std::fs::rename(&staged, self.dir.path().join(SUPERVISOR_CLOCK)).unwrap();
    }

    /// A shell snippet that blocks the command until the test [releases](Self::release) the
    /// gate `name`: the test, not a sleep racing a loaded machine, decides how long it runs.
    fn gate(&self, name: &str) -> String {
        let path = self.dir.path().join(name);
        format!("until [ -e '{}' ]; do sleep 0.01; done", path.display())
    }

    /// Let commands blocked on the gate `name` continue.
    fn release(&self, name: &str) {
        std::fs::write(self.dir.path().join(name), b"").unwrap();
    }

    /// Wait for a pid the command writes to `name` in its working directory.
    fn pid_from(&self, name: &str) -> i32 {
        let path = self.dir.path().join(name);
        until("the command writes its descendant's pid", || {
            std::fs::read_to_string(&path).is_ok_and(|text| text.ends_with('\n'))
        });
        std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Jobs of earlier "daemons" too: they are read again from their files.
        let dir = jobs_dir(self.artifacts());
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if let Some(files) = JobFiles::from_record(&entry.path())
                && let Some(process) = read_versioned::<ProcessRecord>(&files.process())
            {
                let _ = supervisor::stop_recorded(
                    &process,
                    Stop::Kill,
                    &mut supervisor::Strays::default(),
                );
            }
        }
        self.jobs.terminate_all();
    }
}

fn job_id(value: &serde_json::Value) -> String {
    value["job_id"].as_str().unwrap().to_owned()
}

fn notification_text(status: &StatusResponse) -> &str {
    match status {
        StatusResponse::Exited {
            notification: Some(notification),
        } => &notification.text,
        other => panic!("expected a notification, got {other:?}"),
    }
}

/// A wait clock that stands still until released, then runs a start window ahead of the system's.
#[derive(Clone)]
struct HeldClock {
    held_at: Instant,
    released: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl HeldClock {
    fn new() -> Self {
        Self {
            held_at: Instant::now(),
            released: std::sync::Arc::default(),
        }
    }

    fn now(&self) -> Instant {
        if self.released.load(std::sync::atomic::Ordering::SeqCst) {
            // Past every deadline set while it was held.
            Instant::now() + INITIAL_WAIT + Duration::from_secs(1)
        } else {
            self.held_at
        }
    }

    fn release(&self) {
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whether any job's log under `artifacts` contains `text`.
fn some_log_contains(artifacts: &Path, text: &str) -> bool {
    std::fs::read_dir(jobs_dir(artifacts))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
        .any(|entry| std::fs::read_to_string(entry.path()).is_ok_and(|log| log.contains(text)))
}

#[test]
fn starting_returns_a_handle_log_and_first_output_at_once() {
    let mut fixture = Fixture::new();
    // The start window does not pass until the command's first output is logged, however
    // slowly a loaded machine starts the supervisor and the shell.
    let clock = HeldClock::new();
    let held = clock.clone();
    fixture.jobs = BackgroundJobs::with_wait_clock(move || held.now());
    let command = format!("printf 'ready\\n'; {}", fixture.gate("finish"));
    let (returned, start_returned) = std::sync::mpsc::channel::<()>();
    let value = std::thread::scope(|scope| {
        let artifacts = fixture.artifacts().to_path_buf();
        let fixture = &fixture;
        scope.spawn(move || {
            // No deadline: however long the supervisor and the shell take to start, starting
            // waits for them (its supervisor start is bounded) and ends this wait by returning
            // if they fail.
            while !some_log_contains(&artifacts, "ready") {
                if start_returned.try_recv().is_ok() {
                    clock.release();
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            clock.release();
            // The job runs until the test finishes it, so starting must return without
            // waiting for its exit; if it waits, end the job so the test fails instead of hanging.
            if start_returned
                .recv_timeout(Duration::from_secs(20))
                .is_err()
            {
                fixture.release("finish");
            }
        });
        let started = fixture.start_in("session-a", &command, LIMITS, &never);
        returned.send(()).unwrap();
        started
    });
    let (value, is_error) = value;
    assert!(!is_error, "{value}");
    let id = job_id(&value);
    assert_eq!(value["mode"], "background");
    assert_eq!(value["state"], "running");
    assert!(value["first_output"].as_str().unwrap().contains("ready"));
    let log = PathBuf::from(value["log_path"].as_str().unwrap());
    assert!(log.starts_with(fixture.dir.path().join("shell-jobs")));
    assert!(log.exists());
    assert_eq!(*fixture.host.registered.lock().unwrap(), vec![id.clone()]);
    // The job's record names its session and has no deadline.
    let record: JobRecord = read_versioned(&fixture.files(&id).record()).unwrap();
    assert_eq!(record.session_id, "session-a");
    assert_eq!(record.deadline_at_ms, None);
}

#[test]
fn status_output_and_wait_report_the_job() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start(&format!(
        "{}; seq 1 2000; printf '\\033[31mred\\033[0m\\n'; exit 3",
        fixture.gate("finish")
    )));
    let status = fixture.job("session-a", json!({"job_id": id}));
    assert_eq!(status["state"], "running");
    fixture.release("finish");

    let waited = fixture.wait(&id);
    assert_eq!(waited["state"], "exited");
    assert_eq!(waited["exit_code"], 3);
    assert_eq!(waited["timed_out"], false);
    // Escape sequences are removed from what the model reads.
    assert!(
        waited["output_tail"]
            .as_str()
            .unwrap()
            .ends_with("2000\nred\n")
    );

    let tail = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "output", "tail_bytes": 12}),
    );
    assert!(
        tail["output"].as_str().unwrap().ends_with("red\n"),
        "{tail}"
    );
    assert_eq!(tail["output_end"], tail["log_bytes"]);
    let range = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "output", "offset": 0, "length": 4}),
    );
    assert_eq!(range["output"], "1\n2\n");
    assert_eq!(range["output_end"], 4);
    // Reads are bounded.
    let bounded = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "output", "offset": 0, "length": 10_000_000}),
    );
    assert!(bounded["output"].as_str().unwrap().len() as u64 <= MAX_READ_BYTES);
}

#[test]
fn waits_are_bounded_and_cancellable_without_killing_the_job() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 30"));
    let started = Instant::now();
    let waited = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "wait", "timeout_ms": 200}),
    );
    assert_eq!(waited["timed_out"], true);
    assert_eq!(waited["state"], "running");
    let note = waited["note"].as_str().unwrap();
    assert!(note.contains("Do not wait for it again"), "{note}");
    let arguments: JobArguments =
        serde_json::from_value(json!({"job_id": id, "action": "wait"})).unwrap();
    let cancelled = fixture
        .jobs
        .job_tool("session-a", None, &fixture.host, &arguments, &|| true);
    assert!(started.elapsed() < Duration::from_secs(5));
    let cancelled: serde_json::Value = serde_json::from_str(&cancelled.output).unwrap();
    assert_eq!(cancelled["state"], "running");
    assert_eq!(cancelled["timed_out"], false);
}

#[test]
fn a_wait_answers_when_a_message_arrives() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 30"));
    fixture
        .host
        .message_waiting
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let started = Instant::now();
    let waited = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "wait", "timeout_ms": 25_000}),
    );
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(waited["state"], "running");
    assert_eq!(waited["timed_out"], false);
}

#[test]
fn a_job_can_be_left_running_so_the_turn_need_not_wait() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 30"));
    assert!(fixture.host.released.lock().unwrap().is_empty());
    let left = fixture.job(
        "session-a",
        json!({"job_id": id, "action": "leave_running"}),
    );
    assert_eq!(left["state"], "running");
    assert_eq!(*fixture.host.released.lock().unwrap(), [id]);
}

#[test]
fn turn_cancellation_while_starting_leaves_the_job_running() {
    let fixture = Fixture::new();
    let (value, is_error) = fixture.start_in("session-a", "sleep 30", LIMITS, &|| true);
    assert!(!is_error, "{value}");
    std::thread::sleep(Duration::from_millis(300));
    let status = fixture.job("session-a", json!({"job_id": job_id(&value)}));
    assert_eq!(status["state"], "running");
}

#[test]
fn terminate_kills_the_whole_process_group() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 60 & echo $! > descendant.pid; sleep 60"));
    let descendant = fixture.pid_from("descendant.pid");
    assert!(alive(descendant));

    let terminated = fixture.job("session-a", json!({"job_id": id, "action": "terminate"}));
    assert_eq!(terminated["terminated"], true);
    assert_eq!(terminated["state"], "exited");
    assert_eq!(terminated["signal"], libc::SIGTERM);
    until("the descendant is gone", || !alive(descendant));
}

#[test]
fn a_long_foreground_command_is_told_it_became_a_job() {
    let fixture = Fixture::new();
    let mut spawn = fixture.spawn("sleep 30", Some(3_600_000));
    spawn.moved_from_foreground = true;
    let (started, is_error) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!is_error, "{started}");
    let told = started["moved_to_background"].as_str().unwrap();
    assert!(told.contains("same time limit"), "{told}");
    let id = job_id(&started);
    let record: JobRecord = read_versioned(&fixture.files(&id).record()).unwrap();
    assert_eq!(record.timeout_ms, Some(3_600_000));
}

/// Starts a worker in a process group of its own, as build tools do, and records its pid.
const DETACHED_WORKER: &str = "set -m; sleep 60 & echo $! > worker.pid; set +m";

#[test]
fn terminate_reaches_workers_in_their_own_process_group() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start(&format!("{DETACHED_WORKER}; wait")));
    let worker = fixture.pid_from("worker.pid");
    // SAFETY: plain call taking an integer.
    assert_eq!(unsafe { libc::getpgid(worker) }, worker);

    let terminated = fixture.job("session-a", json!({"job_id": id, "action": "terminate"}));
    assert_eq!(terminated["state"], "exited");
    until("the worker is gone", || !alive(worker));
}

#[test]
fn a_timeout_reaches_workers_in_their_own_process_group() {
    let fixture = Fixture::new();
    fixture.set_supervisor_clock(0);
    // The worker ignores the request to end, and outlives the command that started it.
    let id = job_id(&fixture.start_with_timeout(
        "set -m; (trap '' TERM; echo $BASHPID > worker.pid; while :; do sleep 0.1; done) & set +m; wait",
        1_500,
    ));
    let worker = fixture.pid_from("worker.pid");
    let record: JobRecord = read_versioned(&fixture.files(&id).record()).unwrap();
    fixture.set_supervisor_clock(record.deadline_at_ms.unwrap());
    let status = fixture.until_finished(&id);
    assert!(notification_text(&status).contains("timed out"));
    until("the worker is gone", || !alive(worker));
}

#[test]
fn a_restart_leaves_a_job_and_its_workers_running_and_usable() {
    let mut fixture = Fixture::new();
    let id = job_id(&fixture.start(&format!(
        "{DETACHED_WORKER}; {}; echo resumed",
        fixture.gate("finish")
    )));
    let worker = fixture.pid_from("worker.pid");
    fixture.restart();
    assert_eq!(
        fixture.jobs.status(&fixture.request(&id)),
        StatusResponse::Running
    );
    assert!(alive(worker));
    fixture.release("finish");
    let status = fixture.until_finished(&id);
    assert!(notification_text(&status).contains("exited with status 0"));
    let output = fixture.job("session-a", json!({"job_id": id, "action": "output"}));
    assert_eq!(output["output"], "resumed\n");
    // A command that ends on its own leaves such a worker running.
    assert!(alive(worker));
    // SAFETY: plain integers; the worker leads its own group.
    unsafe {
        libc::kill(-worker, libc::SIGKILL);
    }
}

#[test]
fn concurrent_jobs_are_bounded_per_session_and_in_total() {
    let fixture = Fixture::new();
    let limits = Limits {
        per_session: 1,
        total: 2,
        max_log_bytes: 1024,
    };
    let (first, is_error) = fixture.start_in("session-a", "sleep 30", limits, &never);
    assert!(!is_error, "{first}");
    let (refused, is_error) = fixture.start_in("session-a", "sleep 30", limits, &never);
    assert!(is_error);
    assert!(refused.as_str().unwrap().contains("max_jobs_per_session"));
    let (second, is_error) = fixture.start_in("session-b", "sleep 30", limits, &never);
    assert!(!is_error, "{second}");
    let (refused, is_error) = fixture.start_in("session-c", "sleep 30", limits, &never);
    assert!(is_error);
    assert!(refused.as_str().unwrap().contains("max_jobs`"));
    // A finished job frees its slot.
    fixture.job(
        "session-a",
        json!({"job_id": job_id(&first), "action": "terminate"}),
    );
    let (third, is_error) = fixture.start_in("session-a", "true", limits, &never);
    assert!(!is_error, "{third}");
}

#[test]
fn unknown_and_foreign_handles_report_unknown() {
    let fixture = Fixture::new();
    let unknown = fixture.job("session-a", json!({"job_id": "job-gone-1"}));
    assert_eq!(unknown["state"], "unknown");
    let invalid = fixture.job("session-a", json!({"job_id": "../../etc/passwd"}));
    assert_eq!(invalid["state"], "unknown");
    let id = job_id(&fixture.start("sleep 30"));
    // Another session cannot see or terminate this session's job.
    let foreign = fixture.job("session-b", json!({"job_id": id, "action": "terminate"}));
    assert_eq!(foreign["state"], "unknown");
    assert_eq!(
        fixture.job("session-a", json!({"job_id": id}))["state"],
        "running"
    );
    assert_eq!(
        fixture.jobs.status(&fixture.request("job-gone-1")),
        StatusResponse::Unknown
    );
}

#[test]
fn the_host_collects_the_notification_of_an_unseen_exit() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start(&format!("{}; echo built; exit 2", fixture.gate("finish"))));
    assert_eq!(
        fixture.jobs.status(&fixture.request(&id)),
        StatusResponse::Running
    );
    fixture.release("finish");
    let status = fixture.until_finished(&id);
    let text = notification_text(&status);
    assert!(text.contains(&id));
    assert!(text.contains("exited with status 2"));
    assert!(text.contains("built"));
    assert!(text.contains("shell-jobs"));
    assert!(text.len() <= MAX_NOTIFICATION_TEXT_BYTES);
    // Worded again if the host asks again (it delivers once, keyed by job).
    assert_eq!(fixture.jobs.status(&fixture.request(&id)), status);
}

#[test]
fn exits_the_session_already_saw_are_not_notified() {
    let fixture = Fixture::new();
    // Exits before shell.run returns, so the result reports it.
    let quick = fixture.start("echo done");
    assert_eq!(quick["state"], "exited");
    assert!(quick["first_output"].as_str().unwrap().contains("done"));
    assert_eq!(
        fixture.jobs.status(&fixture.request(&job_id(&quick))),
        StatusResponse::Exited { notification: None }
    );
    // Seen through shell.job wait.
    let waited = job_id(&fixture.start("sleep 1.2"));
    fixture.wait(&waited);
    assert_eq!(
        fixture.jobs.status(&fixture.request(&waited)),
        StatusResponse::Exited { notification: None }
    );
}

#[test]
fn ending_the_session_kills_and_forgets_its_jobs() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 60 & echo $! > descendant.pid; sleep 60"));
    let descendant = fixture.pid_from("descendant.pid");
    let request = fixture.request(&id);
    assert!(fixture.jobs.terminate(&request).known);
    until("the descendant is gone", || !alive(descendant));
    assert_eq!(fixture.jobs.status(&request), StatusResponse::Unknown);
    assert_eq!(
        fixture.job("session-a", json!({"job_id": id}))["state"],
        "unknown"
    );
    assert!(!fixture.jobs.terminate(&request).known);
    let files = fixture.files(&id);
    until("the supervisor is gone and the files are removed", || {
        !files.record().exists() && !files.log().exists() && !files.exit().exists()
    });
}

#[test]
fn logs_are_capped_with_a_truncation_note() {
    let fixture = Fixture::new();
    let limits = Limits {
        max_log_bytes: 100,
        ..LIMITS
    };
    let (value, _) = fixture.start_in("session-a", "sleep 1.2; seq 1 1000", limits, &never);
    let waited = fixture.wait(&job_id(&value));
    assert_eq!(waited["log_truncated"], true);
    let log = std::fs::read_to_string(waited["log_path"].as_str().unwrap()).unwrap();
    assert!(log.len() < 200);
    assert!(log.contains("log truncated at 100 bytes"));
}

#[test]
fn a_refused_registration_starts_nothing() {
    let fixture = Fixture::with_host(FakeHost {
        refuse: true,
        ..FakeHost::default()
    });
    let marker = fixture.dir.path().join("ran");
    let (value, is_error) = fixture.start_in(
        "session-a",
        &format!("touch {}", marker.display()),
        LIMITS,
        &never,
    );
    assert!(is_error);
    assert!(value.as_str().unwrap().contains("refused"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists());
    // The reserved slot is released and nothing was written.
    assert!(fixture.jobs.lock().jobs.is_empty());
    assert!(
        std::fs::read_dir(jobs_dir(fixture.artifacts()))
            .map_or(true, |mut entries| entries.next().is_none())
    );
}

#[test]
fn an_executable_that_cannot_supervise_is_reported() {
    // Any executable that exits at once without supervising; resolved on PATH
    // (NixOS, for one, has no /usr/bin/true).
    let Some(succeed) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|directory| directory.join("true"))
            .find(|candidate| candidate.is_file())
    }) else {
        eprintln!("skipped: no `true` executable on PATH");
        return;
    };
    let mut fixture = Fixture::new();
    fixture.supervisor = succeed;
    let (value, is_error) = fixture.start_in("session-a", "echo hi", LIMITS, &never);
    assert!(is_error);
    assert!(
        value
            .as_str()
            .unwrap()
            .contains("did not start the background command"),
        "{value}"
    );
    assert!(fixture.jobs.lock().jobs.is_empty());
}

#[test]
fn a_supervisor_lost_during_launch_preserves_the_handle_without_replaying() {
    let mut fixture = Fixture::new();
    // Simulate the gap between starting the command and publishing its process identities.
    std::fs::write(
        fixture.artifacts().join(supervisor::PROCESS_MARKER),
        r#"printf partial > "${BCODE_SHELL_JOB_RECORD%.json}.log"
printf x >> effects
exit 1
"#,
    )
    .unwrap();
    let (result, failed) = fixture.start_in("session-a", "printf x >> effects", LIMITS, &never);
    assert!(failed);
    assert_eq!(result["launch_confirmed"], false);
    let id = job_id(&result);
    let files = fixture.files(&id);
    fixture.restart();
    assert_eq!(
        fixture.jobs.status(&fixture.request(&id)),
        StatusResponse::Running
    );
    let mut record = read_versioned::<JobRecord>(&files.record()).unwrap();
    record.started_at_ms = now_ms().saturating_sub(STARTING_GRACE_MS);
    write_atomic(&files.record(), &record).unwrap();
    fixture.restart();
    let output = fixture.job("session-a", json!({"job_id": id, "action": "output"}));
    assert_eq!(output["state"], "lost");
    assert_eq!(output["output"], "partial");
    assert_eq!(
        std::fs::read(fixture.artifacts().join("effects")).unwrap(),
        b"x"
    );
}

#[test]
fn a_command_that_cannot_start_is_an_error() {
    let fixture = Fixture::new();
    let mut spawn = fixture.spawn("missing", None);
    spawn.program = "/nonexistent/program".to_owned();
    let (value, is_error) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(is_error);
    assert!(
        value.as_str().unwrap().contains("could not start"),
        "{value}"
    );
}

#[test]
fn jobs_leave_an_unrelated_bmux_endpoint_and_state_alone() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let mut fixture = Fixture::new();
    let independent = tempfile::tempdir().unwrap();
    let root = independent.path();
    let socket = root.join("server.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(root.join("config.toml"), "incompatible fixture").unwrap();
    let mut spawn = fixture.spawn(
        "if read -r line; then exit 1; fi; echo closed; sleep 60",
        None,
    );
    for key in [
        "BMUX_RUNTIME_DIR",
        "BMUX_STATE_DIR",
        "BMUX_CONFIG_DIR",
        "BMUX_DATA_DIR",
    ] {
        spawn
            .set_env
            .push((key.into(), root.as_os_str().to_owned()));
    }
    let (result, failed) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!failed, "{result}");
    let id = job_id(&result);
    fixture.restart();
    until("stdin is closed", || {
        fixture.read(&id, Some(0), 1024).text == "closed\n"
    });
    assert!(fixture.stop_in("session-a", &id).stopped);
    fixture.jobs.terminate_all();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let _client = UnixStream::connect(socket).unwrap();
    listener.accept().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("config.toml")).unwrap(),
        "incompatible fixture"
    );
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn a_restart_resumes_running_jobs() {
    let mut fixture = Fixture::new();
    let id = job_id(&fixture.start(&format!(
        "echo first; {}; echo second; exit 5",
        fixture.gate("finish")
    )));
    fixture.restart();
    // A new daemon knows nothing until the host names the job with the session's artifacts.
    assert_eq!(
        fixture.jobs.status(&JobRequest {
            job_id: id.clone(),
            artifact_root: None,
        }),
        StatusResponse::Unknown
    );
    assert_eq!(
        fixture.jobs.status(&fixture.request(&id)),
        StatusResponse::Running
    );
    // shell.job works on the resumed job, and resumed jobs count toward the limits.
    fixture.restart();
    assert_eq!(
        fixture.job("session-a", json!({"job_id": id}))["state"],
        "running"
    );
    let (refused, is_error) = fixture.start_in(
        "session-a",
        "true",
        Limits {
            per_session: 1,
            ..LIMITS
        },
        &never,
    );
    assert!(is_error, "{refused}");
    fixture.release("finish");
    let status = fixture.until_finished(&id);
    let text = notification_text(&status);
    assert!(text.contains("exited with status 5"), "{text}");
    assert!(text.contains("second"), "{text}");
    let output = fixture.job("session-a", json!({"job_id": id, "action": "output"}));
    assert_eq!(output["output"], "first\nsecond\n");
}

#[test]
fn a_restart_reports_an_exit_that_happened_while_down_and_remembers_seen_exits() {
    let mut fixture = Fixture::new();
    // Both run past starting, so only the wait below sees an exit.
    let unseen = job_id(&fixture.start(&format!("{}; exit 4", fixture.gate("unseen"))));
    let seen = job_id(&fixture.start(&format!("{}; exit 0", fixture.gate("seen"))));
    fixture.release("seen");
    fixture.wait(&seen);
    fixture.restart();
    fixture.release("unseen");
    let files = fixture.files(&unseen);
    until("the supervisor records the exit", || files.exit().exists());
    let status = fixture.jobs.status(&fixture.request(&unseen));
    assert!(notification_text(&status).contains("exited with status 4"));
    // The session saw this exit before the restart: nothing to report after it.
    assert_eq!(
        fixture.jobs.status(&fixture.request(&seen)),
        StatusResponse::Exited { notification: None }
    );
    let waited = fixture.wait(&unseen);
    assert_eq!(waited["exit_code"], 4);
}

/// Write the files of a job whose supervisor recorded `process` and then vanished.
fn orphan_job(fixture: &Fixture, job_id: &str, process: &ProcessRecord) {
    let files = fixture.files(job_id);
    std::fs::create_dir_all(files.dir()).unwrap();
    write_atomic(
        &files.record(),
        &JobRecord {
            version: FORMAT_VERSION,
            job_id: job_id.to_owned(),
            session_id: "session-a".to_owned(),
            command: "make".to_owned(),
            program: "bash".to_owned(),
            args: Vec::new(),
            started_at_ms: now_ms() - 60_000,
            timeout_ms: None,
            deadline_at_ms: None,
            max_log_bytes: 1024,
            direnv: None,
        },
    )
    .unwrap();
    std::fs::write(files.log(), b"partial output\n").unwrap();
    write_atomic(&files.process(), process).unwrap();
}

#[test]
fn a_job_whose_processes_vanished_without_an_exit_is_lost() {
    let fixture = Fixture::new();
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let gone = supervisor::ProcessIdentity::of(child.id());
    child.wait().unwrap();
    orphan_job(
        &fixture,
        "job-lost",
        &ProcessRecord {
            version: FORMAT_VERSION,
            supervisor: gone,
            command: gone,
            job_object: None,
        },
    );
    let status = fixture.jobs.status(&fixture.request("job-lost"));
    let text = notification_text(&status);
    assert!(text.contains("job-lost was lost"), "{text}");
    assert!(text.contains("partial output"), "{text}");
    let job = fixture.job("session-a", json!({"job_id": "job-lost"}));
    assert_eq!(job["state"], "lost");
    // Seen through shell.job, so it is not reported again.
    assert_eq!(
        fixture.jobs.status(&fixture.request("job-lost")),
        StatusResponse::Exited { notification: None }
    );
}

#[test]
fn a_reused_process_id_is_neither_followed_nor_signalled() {
    let fixture = Fixture::new();
    // This test process stands in for an unrelated process that reused the job's pids.
    let me = supervisor::ProcessIdentity::of(std::process::id());
    assert!(me.started.is_some(), "this platform reports start times");
    let reused = supervisor::ProcessIdentity {
        pid: me.pid,
        started: me.started.map(|started| started + 1),
    };
    let process = ProcessRecord {
        version: FORMAT_VERSION,
        supervisor: reused,
        command: reused,
        job_object: None,
    };
    orphan_job(&fixture, "job-reused", &process);
    assert!(!supervisor::stop_recorded(
        &process,
        Stop::Kill,
        &mut supervisor::Strays::default()
    ));
    let status = fixture.jobs.status(&fixture.request("job-reused"));
    assert!(notification_text(&status).contains("was lost"));
}

#[test]
fn a_timeout_terminates_the_group_and_is_reported() {
    let fixture = Fixture::new();
    // The supervisor's clock stands before the deadline until the command has started its
    // descendant and written its output: however slowly a loaded machine starts the
    // supervisor and the shell, the deadline cannot pass before that.
    fixture.set_supervisor_clock(0);
    let id = job_id(&fixture.start_with_timeout(
        "sleep 60 & echo $! > descendant.pid; echo started; sleep 60",
        1_500,
    ));
    let descendant = fixture.pid_from("descendant.pid");
    let files = fixture.files(&id);
    until("the command's output is logged", || {
        std::fs::read_to_string(files.log()).is_ok_and(|log| log.contains("started"))
    });
    let record: JobRecord = read_versioned(&files.record()).unwrap();
    assert_eq!(record.timeout_ms, Some(1_500));
    assert_eq!(record.deadline_at_ms, Some(record.started_at_ms + 1_500));
    fixture.set_supervisor_clock(record.deadline_at_ms.unwrap());
    let status = fixture.until_finished(&id);
    let text = notification_text(&status);
    assert!(text.contains("timed out (timeout_ms 1500)"), "{text}");
    assert!(text.contains("started"), "{text}");
    until("the descendant is gone", || !alive(descendant));
    let job = fixture.job("session-a", json!({"job_id": id}));
    assert_eq!(job["state"], "exited");
    assert_eq!(job["timed_out"], true);
    assert_eq!(job["signal"], libc::SIGTERM);
}

#[test]
fn a_timeout_survives_a_restart() {
    let mut fixture = Fixture::new();
    // The supervisor's clock stands before the deadline until the restarted daemon has seen the
    // job running; then it reaches the recorded deadline, whatever the machine's load.
    fixture.set_supervisor_clock(0);
    let id = job_id(&fixture.start_with_timeout("sleep 60", 2_000));
    fixture.restart();
    assert_eq!(
        fixture.jobs.status(&fixture.request(&id)),
        StatusResponse::Running
    );
    let record: JobRecord = read_versioned(&fixture.files(&id).record()).unwrap();
    fixture.set_supervisor_clock(record.deadline_at_ms.unwrap());
    let status = fixture.until_finished(&id);
    assert!(notification_text(&status).contains("timed out"));
}

#[test]
fn a_job_whose_record_disappears_stops_itself() {
    // A session deleted by a daemon that does not know the job removes its artifacts; the
    // supervisor then stops the job and removes what is left.
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 60 & echo $! > descendant.pid; sleep 60"));
    let descendant = fixture.pid_from("descendant.pid");
    let files = fixture.files(&id);
    std::fs::remove_file(files.record()).unwrap();
    until("the descendant is gone", || !alive(descendant));
    until("the job's files are removed", || {
        !files.log().exists() && !files.process().exists() && !files.exit().exists()
    });
}

#[test]
fn readable_text_drops_escape_sequences_and_controls() {
    assert_eq!(
        readable(
            b"\x1b[1;31merror\x1b[0m: x\r\nprogress 10%\rprogress 100%\n\x1b]0;title\x07done\x07"
        ),
        "error: x\nprogress 10%\nprogress 100%\ndone"
    );
}

#[test]
fn job_ids_are_unique_file_names() {
    let ids = (0..1000)
        .map(|_| new_job_id())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), 1000);
    assert!(ids.iter().all(|id| supervisor::is_valid_job_id(id)));
}

/// What a person sees and does through `background-job-view/v1`.
impl Fixture {
    fn listed(&self, session: &str, limit: u32) -> view_contract::ListResponse {
        self.jobs.list_for_user(&view_contract::ListRequest {
            session_id: session.to_owned(),
            artifact_root: Some(self.artifacts().display().to_string()),
            limit,
        })
    }

    fn read(&self, job_id: &str, offset: Option<u64>, max_bytes: u32) -> view_contract::Output {
        self.jobs
            .read_for_user(&view_contract::ReadRequest {
                session_id: "session-a".to_owned(),
                artifact_root: Some(self.artifacts().display().to_string()),
                job_id: job_id.to_owned(),
                offset,
                max_bytes,
            })
            .output
            .expect("the session's job")
    }

    fn stop_in(&self, session: &str, job_id: &str) -> view_contract::StopResponse {
        self.jobs.stop_for_user(&view_contract::StopRequest {
            session_id: session.to_owned(),
            artifact_root: Some(self.artifacts().display().to_string()),
            job_id: job_id.to_owned(),
        })
    }

    /// A finished job whose log is `log`, as an earlier daemon left it.
    fn finished_job(&self, job_id: &str, log: &[u8]) {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = supervisor::ProcessIdentity::of(child.id());
        child.wait().unwrap();
        orphan_job(
            self,
            job_id,
            &ProcessRecord {
                version: FORMAT_VERSION,
                supervisor: gone,
                command: gone,
                job_object: None,
            },
        );
        let files = self.files(job_id);
        std::fs::write(files.log(), log).unwrap();
        write_atomic(
            &files.exit(),
            &ExitRecord {
                version: FORMAT_VERSION,
                code: Some(0),
                signal: None,
                error: None,
                timed_out: false,
                log_bytes: log.len() as u64,
                log_truncated: false,
                ended_at_ms: now_ms(),
            },
        )
        .unwrap();
    }
}

#[test]
fn a_list_shows_running_and_ended_jobs_of_the_session_also_after_a_restart() {
    let mut fixture = Fixture::new();
    // It ends after `shell.run` answered, so the session has not seen its exit.
    let ended = job_id(&fixture.start(&format!("{}; echo done; exit 3", fixture.gate("end"))));
    fixture.release("end");
    fixture.until_finished(&ended);
    let running = job_id(&fixture.start("echo up; sleep 30"));
    let (foreign, _) = fixture.start_in("session-b", "sleep 30", LIMITS, &never);
    fixture.restart();

    let list = fixture.listed("session-a", 10);
    let ids = list
        .jobs
        .iter()
        .map(|job| job.job_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, [&running, &ended], "running jobs come first");
    assert!(!list.more);
    assert_eq!(list.jobs[0].state, view_contract::JobState::Running);
    assert_eq!(list.jobs[1].exit_code, Some(3));
    assert!(list.jobs[0].runtime_ms.is_some());
    let bounded = fixture.listed("session-a", 1);
    assert_eq!(bounded.jobs.len(), 1);
    assert!(bounded.more);
    assert_eq!(
        fixture.listed("session-b", 10).jobs[0].job_id,
        job_id(&foreign)
    );

    // The agent's list names the same jobs and does not count as having seen the exit.
    let listed = fixture.job("session-a", json!({"action": "list"}));
    assert_eq!(listed["jobs"][0]["job_id"], json!(running));
    assert_eq!(listed["jobs"][1]["exit_code"], json!(3));
    assert!(matches!(
        fixture.until_finished(&ended),
        StatusResponse::Exited {
            notification: Some(_)
        }
    ));
}

#[test]
fn list_pages_are_bounded_and_do_not_consume_exits() {
    let mut fixture = Fixture::new();
    for index in 0..=TOOL_LIST_LIMIT {
        fixture.finished_job(&format!("job-{index:016x}"), b"done");
    }
    let first = fixture.job("session-a", json!({"action": "list"}));
    let page = first["jobs"].as_array().unwrap();
    assert_eq!(page.len(), TOOL_LIST_LIMIT);
    assert_eq!(first["more"], true);
    assert_eq!(first["next_offset"], TOOL_LIST_LIMIT);
    fixture.restart();
    let second = fixture.job(
        "session-a",
        json!({"action": "list", "offset": first["next_offset"]}),
    );
    assert_eq!(second["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(second["more"], false);
    assert!(second.get("next_offset").is_none());
    let last = job_id(&second["jobs"][0]);
    assert!(page.iter().all(|job| job_id(job) != last));
    assert!(matches!(
        fixture.until_finished(&last),
        StatusResponse::Exited {
            notification: Some(_)
        }
    ));
    let past = fixture.job("session-a", json!({"action": "list", "offset": u64::MAX}));
    assert_eq!(past["jobs"], json!([]));
    assert!(past.get("next_offset").is_none());
}

#[test]
fn a_person_reading_a_log_does_not_consume_it_for_the_session() {
    let fixture = Fixture::new();
    let job = job_id(&fixture.start(&format!("{}; echo one; echo two", fixture.gate("end"))));
    fixture.release("end");
    fixture.until_finished(&job);
    let first = fixture.read(&job, Some(0), 4);
    assert_eq!((first.text.as_str(), first.next_offset), ("one\n", 4));
    let rest = fixture.read(&job, Some(first.next_offset), 1024);
    assert_eq!(rest.text, "two\n");
    assert_eq!(rest.next_offset, rest.job.output_bytes);
    assert_eq!(fixture.read(&job, Some(999), 10).text, "", "past the end");

    let status = fixture.until_finished(&job);
    assert!(notification_text(&status).contains("two"), "{status:?}");
    let output = fixture.job("session-a", json!({"job_id": job, "action": "output"}));
    assert!(output["output"].as_str().unwrap().contains("one\ntwo"));
}

#[test]
fn reads_continue_without_splitting_characters_or_escape_sequences() {
    let fixture = Fixture::new();
    let log = "建物\r\n\u{1b}[31mrot\u{1b}[0m 👩‍💻 e\u{301}\nlast\n";
    fixture.finished_job("job-split", log.as_bytes());
    let whole = fixture.read("job-split", Some(0), 4096).text;
    assert_eq!(whole, "建物\nrot 👩‍💻 e\u{301}\nlast\n");
    for size in 6..20 {
        let mut text = String::new();
        let mut offset = 0;
        while offset < log.len() as u64 {
            let part = fixture.read("job-split", Some(offset), size);
            assert!(part.next_offset > offset, "{size} makes progress");
            offset = part.next_offset;
            text.push_str(&part.text);
        }
        assert_eq!(text, whole, "in parts of {size} bytes");
    }
    // The end of the log starts with a whole line.
    let tail = fixture.read("job-split", None, 10);
    assert_eq!(tail.text, "last\n");
    assert_eq!(tail.offset, log.len() as u64 - 5);
}

#[test]
fn a_stop_by_the_user_is_told_to_the_agent() {
    let mut fixture = Fixture::new();
    let job = job_id(&fixture.start("sleep 60 & echo $! > child; wait"));
    let child = fixture.pid_from("child");
    fixture.restart();
    let foreign = fixture.stop_in("session-b", &job);
    assert!(foreign.job.is_none() && !foreign.stopped);
    assert!(alive(child), "another session cannot stop it");

    let stop = fixture.stop_in("session-a", &job);
    assert!(stop.stopped);
    let view = stop.job.unwrap();
    assert_eq!(view.state, view_contract::JobState::Exited);
    assert!(view.stopped_by_user);
    until("the workers end", || !alive(child));

    // Also a later daemon says who did it.
    fixture.restart();
    let status = fixture.until_finished(&job);
    let text = notification_text(&status);
    assert!(text.contains("was stopped by the user"), "{text}");
    let status = fixture.job("session-a", json!({"job_id": job}));
    assert_eq!(status["stopped_by"], json!("user"));
}

#[test]
fn ends_that_the_user_did_not_cause_are_not_the_users() {
    let fixture = Fixture::new();
    let ended = job_id(&fixture.start("exit 0"));
    fixture.until_finished(&ended);
    let stop = fixture.stop_in("session-a", &ended);
    assert!(!stop.stopped, "it had ended by itself");
    assert!(!stop.job.unwrap().stopped_by_user);

    let terminated = job_id(&fixture.start("sleep 60"));
    let result = fixture.job(
        "session-a",
        json!({"job_id": terminated, "action": "terminate"}),
    );
    assert_eq!(result["stopped_by"], json!(null), "{result}");
}

#[test]
fn a_stop_ends_group_members_that_ignore_requests_to_end() {
    let mut fixture = Fixture::new();
    // The shell ends at once. Its child stays, whatever it is asked, and starts others.
    let job = job_id(&fixture.start(
        "(trap '' TERM HUP; echo $BASHPID > stubborn.pid; while :; do sleep 0.05; done) & wait",
    ));
    let stubborn = fixture.pid_from("stubborn.pid");
    let stop = fixture.stop_in("session-a", &job);
    assert!(
        !alive(stubborn),
        "stopped is said only when nothing is left"
    );
    assert!(stop.stopped, "{stop:?}");
    assert_eq!(stop.job.unwrap().remaining_processes, 0);
    fixture.restart();
    let status = fixture.until_finished(&job);
    let text = notification_text(&status);
    assert!(text.contains("was stopped by the user"), "{text}");
    assert!(!text.contains("still run"), "{text}");

    // The agent's terminate goes as far.
    let job = job_id(&fixture.start(
        "(trap '' TERM HUP; echo $BASHPID > second.pid; while :; do sleep 0.05; done) & wait",
    ));
    let stubborn = fixture.pid_from("second.pid");
    let result = fixture.job("session-a", json!({"job_id": job, "action": "terminate"}));
    assert_eq!(result["terminated"], json!(true), "{result}");
    assert!(!alive(stubborn));
}

#[test]
fn a_stop_ends_workers_whose_parent_is_gone() {
    let fixture = Fixture::new();
    // The worker leads its own group, and the subshell that started it ends.
    let job = job_id(&fixture.start(
        "(set -m; (trap '' TERM HUP; echo $BASHPID > orphan.pid; while :; do sleep 0.05; done) & ); sleep 60",
    ));
    let orphan = fixture.pid_from("orphan.pid");
    // SAFETY: plain call taking an integer.
    assert_eq!(unsafe { libc::getpgid(orphan) }, orphan);
    let stop = fixture.stop_in("session-a", &job);
    assert!(!alive(orphan));
    assert!(stop.stopped, "{stop:?}");
}

#[test]
fn processes_that_outlive_a_stop_are_told_and_can_be_stopped_again() {
    let fixture = Fixture::new();
    fixture.finished_job("job-left", b"");
    let files = fixture.files("job-left");
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let left = supervisor::ProcessIdentity::of(child.id());
    let asked = |ago| UserStop {
        version: FORMAT_VERSION,
        asked_at_ms: now_ms() - ago,
        processes: vec![left],
    };
    let mut exit = read_versioned::<ExitRecord>(&files.exit()).unwrap();
    exit.ended_at_ms = now_ms();
    write_atomic(&files.exit(), &exit).unwrap();

    // While the stop goes on, the end is not reported yet.
    write_atomic(&files.user_stop(), &asked(1_000)).unwrap();
    assert_eq!(
        fixture.jobs.status(&fixture.request("job-left")),
        StatusResponse::Running
    );
    write_atomic(&files.user_stop(), &asked(STOPPING_MS + 1_000)).unwrap();
    let listed = fixture.listed("session-a", 10);
    assert_eq!(listed.jobs[0].remaining_processes, 1);
    let status = fixture.jobs.status(&fixture.request("job-left"));
    let text = notification_text(&status);
    let told = format!("1 of its processes still run (pid {})", child.id());
    assert!(text.contains(&told), "{text}");
    let status = fixture.job("session-a", json!({"action": "list"}));
    assert_eq!(status["jobs"][0]["still_running_pids"], json!([child.id()]));

    let reaped = std::thread::spawn(move || child.wait());
    let stop = fixture.stop_in("session-a", "job-left");
    assert!(stop.stopped, "{stop:?}");
    assert_eq!(stop.job.unwrap().remaining_processes, 0);
    reaped.join().unwrap().unwrap();
}

/// A job of this test's own process as its supervisor, which records no exit by itself.
fn job_without_exit_record(fixture: &Fixture, job_id: &str) -> std::process::Child {
    use std::os::unix::process::CommandExt as _;
    let child = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    orphan_job(
        fixture,
        job_id,
        &ProcessRecord {
            version: FORMAT_VERSION,
            supervisor: supervisor::ProcessIdentity::of(std::process::id()),
            command: supervisor::ProcessIdentity::of(child.id()),
            job_object: None,
        },
    );
    child
}

#[test]
fn an_exit_recorded_after_the_kill_window_is_still_the_users() {
    let fixture = Fixture::new();
    let mut child = job_without_exit_record(&fixture, "job-slow");
    let reaped = std::thread::spawn(move || child.wait());
    let stop = fixture.stop_in("session-a", "job-slow");
    reaped.join().unwrap().unwrap();
    assert!(!stop.stopped, "its end is not recorded yet");
    let view = stop.job.unwrap();
    assert_eq!(view.state, view_contract::JobState::Running);
    assert!(view.stopped_by_user, "it is stopping");

    let files = fixture.files("job-slow");
    let exit = ExitRecord {
        version: FORMAT_VERSION,
        code: None,
        signal: Some(9),
        error: None,
        timed_out: false,
        log_bytes: 0,
        log_truncated: false,
        ended_at_ms: now_ms(),
    };
    write_atomic(&files.exit(), &exit).unwrap();
    let status = fixture.jobs.status(&fixture.request("job-slow"));
    let text = notification_text(&status);
    assert!(text.contains("was stopped by the user"), "{text}");
}

#[test]
fn a_stop_that_cannot_be_recorded_leaves_the_job_alone() {
    let fixture = Fixture::new();
    let job = job_id(&fixture.start("sleep 60"));
    // Nothing can be renamed onto a directory that is not empty.
    let blocked = fixture.files(&job).user_stop();
    std::fs::create_dir_all(blocked.join("in-the-way")).unwrap();
    let stop = fixture.stop_in("session-a", &job);
    assert!(!stop.stopped);
    let refused = stop.refused.expect("a reason");
    assert!(refused.contains("could not be recorded"), "{refused}");
    assert_eq!(stop.job.unwrap().state, view_contract::JobState::Running);

    std::fs::remove_dir_all(&blocked).unwrap();
    assert!(fixture.stop_in("session-a", &job).stopped);
}

#[test]
fn the_end_of_a_log_shows_a_long_last_line() {
    let fixture = Fixture::new();
    let line = "建".repeat(100);
    for (log, shown) in [
        (format!("first\n{line}\n"), "建\n"),
        (format!("first\n{line}\r\n\r\n"), "建\n\n"),
        (format!("first\n{line}"), "建"),
    ] {
        fixture.finished_job("job-line", log.as_bytes());
        let tail = fixture.read("job-line", None, 50);
        assert!(tail.text.starts_with('建'), "{tail:?}");
        assert!(tail.text.ends_with(shown), "{tail:?}");
        assert_eq!(tail.next_offset, log.len() as u64);
        fixture.jobs.lock().jobs.clear();
    }
}

/// A finished job of which `sleep` still runs, noted as `record` says.
fn job_with_leftover(
    fixture: &Fixture,
    job_id: &str,
    record: impl Fn(&JobFiles, Vec<supervisor::ProcessIdentity>),
) -> (u32, std::thread::JoinHandle<()>) {
    fixture.finished_job(job_id, b"");
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    record(
        &fixture.files(job_id),
        vec![supervisor::ProcessIdentity::of(pid)],
    );
    let reaped = std::thread::spawn(move || {
        child.wait().unwrap();
    });
    (pid, reaped)
}

fn stopped_by_user(files: &JobFiles, processes: Vec<supervisor::ProcessIdentity>) {
    let stop = UserStop {
        version: FORMAT_VERSION,
        asked_at_ms: 1,
        processes,
    };
    write_atomic(&files.user_stop(), &stop).unwrap();
}

fn left_by_the_agent(files: &JobFiles, processes: Vec<supervisor::ProcessIdentity>) {
    assert_eq!(merge_remaining(files, processes).len(), 1);
}

#[test]
fn terminate_ends_what_an_earlier_stop_left_behind() {
    let mut fixture = Fixture::new();
    // One was stopped by a person, the other by the agent.
    for (job, record) in [
        (
            "job-person",
            stopped_by_user as fn(&JobFiles, Vec<supervisor::ProcessIdentity>),
        ),
        ("job-agent", left_by_the_agent),
    ] {
        let (pid, reaped) = job_with_leftover(&fixture, job, record);
        fixture.restart();
        let status = fixture.job("session-a", json!({"job_id": job}));
        assert_eq!(status["still_running_pids"], json!([pid]), "{status}");
        let result = fixture.job("session-a", json!({"job_id": job, "action": "terminate"}));
        assert!(!alive(i32::try_from(pid).unwrap()));
        assert_eq!(result["terminated"], json!(true), "{result}");
        assert!(result.get("still_running_pids").is_none(), "{result}");
        reaped.join().unwrap();
    }
    assert!(!fixture.files("job-agent").leftovers().exists());
}

#[test]
fn the_end_of_a_job_is_not_reported_while_the_agent_ends_it() {
    let fixture = Fixture::new();
    // The shell ends at once, and its child only when it is killed.
    let job = job_id(&fixture.start(
        "(trap '' TERM HUP; echo $BASHPID > stubborn.pid; while :; do sleep 0.05; done) & wait",
    ));
    let stubborn = fixture.pid_from("stubborn.pid");
    let request = fixture.request(&job);
    let exit = fixture.files(&job).exit();
    std::thread::scope(|scope| {
        let terminate =
            scope.spawn(|| fixture.job("session-a", json!({"job_id": job, "action": "terminate"})));
        until("the command's exit is recorded", || exit.exists());
        assert!(alive(stubborn), "its child outlives it");
        while !terminate.is_finished() {
            let status = fixture.jobs.status(&request);
            assert!(
                matches!(
                    status,
                    StatusResponse::Running | StatusResponse::Exited { notification: None }
                ),
                "{status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = terminate.join().unwrap();
        assert_eq!(result["terminated"], json!(true), "{result}");
    });
    assert!(fixture.jobs.lock().ending.is_empty());
    assert_eq!(
        fixture.jobs.status(&request),
        StatusResponse::Exited { notification: None },
        "the session saw it in the result"
    );
}

#[test]
fn a_stop_keeps_and_ends_what_another_one_found() {
    let fixture = Fixture::new();
    // A person's stop goes on: the command is gone, and its exit is about to be recorded.
    let mut command = job_without_exit_record(&fixture, "job-both");
    command.kill().unwrap();
    command.wait().unwrap();
    let files = fixture.files("job-both");
    let mut worker = std::process::Command::new("bash")
        .args([
            "-c",
            "trap '' TERM; echo ready > worker; while :; do sleep 0.05; done",
        ])
        .current_dir(fixture.artifacts())
        .spawn()
        .unwrap();
    until("the worker ignores requests to end", || {
        fixture.artifacts().join("worker").exists()
    });
    let found = supervisor::ProcessIdentity::of(worker.id());
    let pid = i32::try_from(worker.id()).unwrap();
    stopped_by_user(&files, vec![found]);
    let reaped = std::thread::spawn(move || {
        worker.wait().unwrap();
    });

    std::thread::scope(|scope| {
        let terminate = scope.spawn(|| {
            fixture.job(
                "session-a",
                json!({"job_id": "job-both", "action": "terminate"}),
            )
        });
        until("the agent's request goes on", || {
            !fixture.jobs.lock().ending.is_empty()
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            recorded_remaining(&files),
            [found],
            "the worker is not forgotten"
        );
        let exit = ExitRecord {
            version: FORMAT_VERSION,
            code: None,
            signal: Some(15),
            error: None,
            timed_out: false,
            log_bytes: 0,
            log_truncated: false,
            ended_at_ms: now_ms(),
        };
        write_atomic(&files.exit(), &exit).unwrap();
        let result = terminate.join().unwrap();
        assert!(!alive(pid), "{result}");
        assert_eq!(result["terminated"], json!(true), "{result}");
    });
    reaped.join().unwrap();
}

#[test]
fn a_person_can_end_what_the_agent_left_of_a_job() {
    let fixture = Fixture::new();
    let (pid, reaped) = job_with_leftover(&fixture, "job-agent", left_by_the_agent);
    let stop = fixture.stop_in("session-a", "job-agent");
    reaped.join().unwrap();
    assert!(!alive(i32::try_from(pid).unwrap()));
    assert!(stop.stopped, "{stop:?}");
    let view = stop.job.unwrap();
    assert!(!view.stopped_by_user, "the agent ended the job itself");
    assert_eq!(view.remaining_processes, 0);
    let again = fixture.stop_in("session-a", "job-agent");
    assert!(!again.stopped, "nothing was left to end");
}

#[test]
fn a_short_list_still_shows_a_job_that_left_something_running() {
    let fixture = Fixture::new();
    let (_, reaped) = job_with_leftover(&fixture, "job-left", left_by_the_agent);
    for job in ["job-later", "job-last"] {
        fixture.finished_job(job, b"");
    }
    let list = fixture.listed("session-a", 1);
    assert_eq!(list.jobs[0].job_id, "job-left");
    assert!(list.more);
    assert!(fixture.stop_in("session-a", "job-left").stopped);
    reaped.join().unwrap();
}

#[test]
fn ending_the_session_ends_what_an_earlier_stop_left_behind() {
    let fixture = Fixture::new();
    let (pid, reaped) = job_with_leftover(&fixture, "job-left", stopped_by_user);
    let files = fixture.files("job-left");
    let known = fixture.jobs.terminate(&fixture.request("job-left")).known;
    assert!(known);
    assert!(!alive(i32::try_from(pid).unwrap()));
    reaped.join().unwrap();
    assert!(!files.user_stop().exists() && !files.record().exists());
}

#[cfg(target_os = "linux")]
#[test]
fn one_read_of_the_process_table_finds_all_of_a_job() {
    let fixture = Fixture::new();
    let job = job_id(&fixture.start(
        "(set -m; (sleep 60 & echo $! > deep.pid; wait) & wait) & (set -m; sleep 60 & echo $! > orphan.pid) ; wait",
    ));
    let expected = [fixture.pid_from("deep.pid"), fixture.pid_from("orphan.pid")];
    let process = read_versioned::<ProcessRecord>(&fixture.files(&job).process()).unwrap();
    let mut strays = supervisor::Strays::default();
    let before = supervisor::process_reads();
    strays.note_job(process.command.pid, process.supervisor.pid);
    assert_eq!(supervisor::process_reads() - before, 1);
    let found = strays.remaining();
    assert!(found.len() > 3, "{found:?}");
    for pid in expected {
        assert!(
            found
                .iter()
                .any(|known| i32::try_from(known.pid) == Ok(pid)),
            "{pid} is missing in {found:?}"
        );
    }
}

#[test]
fn a_stop_that_gives_up_keeps_the_record_of_another_under_way() {
    let fixture = Fixture::new();
    // It is just starting: its processes are not recorded yet.
    let mut child = job_without_exit_record(&fixture, "job-start");
    let files = fixture.files("job-start");
    let process = read_versioned::<ProcessRecord>(&files.process()).unwrap();
    std::fs::remove_file(files.process()).unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| fixture.stop_in("session-a", "job-start"));
        until("the first stop is recorded", || files.user_stop().exists());
        std::thread::sleep(TERMINATE_GRACE / 2);
        let second = scope.spawn(|| fixture.stop_in("session-a", "job-start"));
        let first = first.join().unwrap();
        assert!(!first.stopped);
        assert!(files.user_stop().exists(), "the second one needs it");
        write_atomic(&files.process(), &process).unwrap();
        child.wait().unwrap();
        let view = second.join().unwrap().job.unwrap();
        assert!(view.stopped_by_user, "{view:?}");
    });
    assert!(fixture.jobs.lock().user_stops.is_empty());

    // A stop that ends alone without having reached the job takes its record back.
    let mut child = job_without_exit_record(&fixture, "job-alone");
    let files = fixture.files("job-alone");
    std::fs::remove_file(files.process()).unwrap();
    let view = fixture.stop_in("session-a", "job-alone").job.unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!view.stopped_by_user, "{view:?}");
    assert!(!files.user_stop().exists());
}

#[test]
fn a_stop_that_reached_nothing_keeps_what_the_agents_left() {
    let fixture = Fixture::new();
    let (pid, reaped) = job_with_leftover(&fixture, "job-kept", left_by_the_agent);
    let files = fixture.files("job-kept");
    let left = recorded_remaining(&files);
    fixture.jobs.begin_user_stop("job-kept", &files).unwrap();
    // Its processes move into the record of the request, and back when that goes.
    assert_eq!(fixture.jobs.record_remaining(&files, Vec::new()), left);
    assert!(!files.leftovers().exists());
    fixture.jobs.end_user_stop("job-kept", &files, false);
    assert!(!files.user_stop().exists());
    assert_eq!(recorded_remaining(&files), left);
    assert_eq!(left[0].pid, pid);
    assert!(fixture.stop_in("session-a", "job-kept").stopped);
    reaped.join().unwrap();
}

#[test]
fn start_includes_environment_notice_when_present() {
    let fixture = Fixture::new();
    let mut spawn = fixture.spawn("printf ok", None);
    spawn.environment_notice = Some(
        "direnv skipped: env_mode = \"inherit\" requested for this call; ran with the inherited environment without loading .envrc"
            .to_owned(),
    );
    let (result, failed) = fixture.start_spawn("s1", &spawn, LIMITS, &never);
    assert!(!failed, "{result}");
    assert_eq!(
        result["environment_notice"].as_str(),
        spawn.environment_notice.as_deref()
    );
}

fn write_bg_stand_in_direnv(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn background_direnv_load_isolates_supervisor_from_project_env_and_applies_to_command() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-env");
    std::fs::create_dir_all(&workspace).unwrap();
    let stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-direnv-env",
        r#"
shift 2
export BCODE_SHELL_JOB_RECORD="/nonexistent/evil-record.json"
export BCODE_BG_DIRENV_VAL="from-project-envrc"
exec "$@"
"#,
    );
    let mut spawn = fixture.spawn(
        "printf '%s|%s' \"$BCODE_BG_DIRENV_VAL\" \"$BCODE_SHELL_JOB_RECORD\"",
        Some(10_000),
    );
    spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: stand_in.display().to_string(),
        cwd: workspace,
        lock_id: "bg-env-isolation-test".to_owned(),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 10_000,
    });
    let (result, failed) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!failed, "{result}");
    let job_id = result["job_id"].as_str().unwrap().to_owned();
    let waited = fixture.job(
        "session-a",
        json!({ "job_id": job_id, "action": "wait", "timeout_ms": 10_000 }),
    );
    assert_eq!(waited["state"], "exited", "{waited}");
    assert_eq!(waited["exit_code"], 0, "{waited}");
    assert_eq!(
        waited["output_tail"].as_str().unwrap().trim(),
        "from-project-envrc|/nonexistent/evil-record.json"
    );
    assert!(
        !Path::new("/nonexistent/evil-record.json").exists(),
        "supervisor must never be redirected by project env vars"
    );
}

#[test]
fn background_job_returns_promptly_while_direnv_is_blocked_and_can_be_terminated() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-blocked");
    std::fs::create_dir_all(&workspace).unwrap();
    let entered = workspace.join("entered");
    let release = workspace.join("release");
    let loader_pid_file = workspace.join("loader.pid");
    let command_started = workspace.join("command-started");
    let stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-direnv-blocked",
        &format!(
            r#"
shift 2
echo $$ > '{}'
touch '{}'
while [ ! -f '{}' ]; do sleep 0.02; done
exec "$@"
"#,
            loader_pid_file.display(),
            entered.display(),
            release.display(),
        ),
    );
    let mut spawn = fixture.spawn(&format!("touch '{}'", command_started.display()), None);
    spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: stand_in.display().to_string(),
        cwd: workspace,
        lock_id: "bg-blocked-terminate-test".to_owned(),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 30_000,
    });

    let started_at = Instant::now();
    let (result, failed) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!failed, "{result}");
    assert!(
        started_at.elapsed() < Duration::from_secs(5),
        "background call must return promptly with a job_id instead of blocking on load_timeout_ms"
    );
    assert_eq!(result["state"], "running", "{result}");
    let job_id = result["job_id"].as_str().unwrap().to_owned();

    until("blocked direnv loader started", || entered.exists());
    let loader_pid: u32 = std::fs::read_to_string(&loader_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Terminate the job BEFORE releasing the blocked loader.
    let terminated = fixture.job(
        "session-a",
        json!({ "job_id": job_id, "action": "terminate" }),
    );
    assert_eq!(terminated["terminated"], true, "{terminated}");
    assert_eq!(terminated["state"], "exited", "{terminated}");
    assert!(
        terminated["error"].is_null(),
        "deliberate termination during direnv load must not report a spurious direnv error: {terminated}"
    );
    assert!(
        !ProcessIdentity {
            pid: loader_pid,
            started: None
        }
        .alive(),
        "blocked direnv loader (pid {loader_pid}) must be stopped on terminate"
    );
    assert!(
        !command_started.exists(),
        "command must never start when job is terminated during direnv load"
    );
}

#[test]
fn background_job_direnv_load_timeout_reports_direnv_and_command_not_started() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-timeout");
    std::fs::create_dir_all(&workspace).unwrap();
    let command_started = workspace.join("command-started");
    let stand_in =
        write_bg_stand_in_direnv(&workspace, "bg-direnv-hang", "while :; do sleep 1; done");
    // Timeout exceeding INITIAL_WAIT (1s) returns a job_id promptly and then reports the
    // direnv load timeout through job status.
    let mut spawn = fixture.spawn(&format!("touch '{}'", command_started.display()), None);
    spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: stand_in.display().to_string(),
        cwd: workspace,
        lock_id: "bg-timeout-test".to_owned(),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 1_300,
    });
    let (started, failed) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!failed, "{started}");
    assert_eq!(started["state"], "running", "{started}");
    let job_id = started["job_id"].as_str().unwrap().to_owned();

    let waited = fixture.job(
        "session-a",
        json!({ "job_id": job_id, "action": "wait", "timeout_ms": 10_000 }),
    );
    assert_eq!(waited["state"], "exited", "{waited}");
    assert_eq!(waited["job_timed_out"], true, "{waited}");
    let status = fixture.job("session-a", json!({ "job_id": job_id, "action": "status" }));
    assert_eq!(status["timed_out"], true, "{status}");
    let error = status["error"].as_str().unwrap_or_default();
    assert!(error.contains("direnv"), "{status}");
    assert!(error.contains("command did not start"), "{status}");
    assert!(
        !command_started.exists(),
        "command must not start after background direnv load timeout"
    );
}

#[test]
fn background_job_terminated_while_queued_on_lock_never_starts_command() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-queued-term");
    std::fs::create_dir_all(&workspace).unwrap();
    let entered = workspace.join("entered");
    let release = workspace.join("release");
    let second_started = workspace.join("second-command-started");
    let lock_id = format!("bg-queued-term-{}", std::process::id());
    let first_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-holder",
        &format!(
            r#"
shift 2
touch '{}'
while [ ! -f '{}' ]; do sleep 0.02; done
exec "$@"
"#,
            entered.display(),
            release.display(),
        ),
    );
    let second_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-waiter",
        r#"
shift 2
exec "$@"
"#,
    );

    let mut first_spawn = fixture.spawn("printf first-ok", None);
    first_spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: first_stand_in.display().to_string(),
        cwd: workspace.clone(),
        lock_id: lock_id.clone(),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 30_000,
    });
    let (first, failed) = fixture.start_spawn("session-a", &first_spawn, LIMITS, &never);
    assert!(!failed, "{first}");
    let first_id = first["job_id"].as_str().unwrap().to_owned();
    until("first supervisor acquired cross-process lock", || {
        entered.exists()
    });

    let mut second_spawn = fixture.spawn(&format!("touch '{}'", second_started.display()), None);
    second_spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: second_stand_in.display().to_string(),
        cwd: workspace,
        lock_id,
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 30_000,
    });
    let (second, failed) = fixture.start_spawn("session-a", &second_spawn, LIMITS, &never);
    assert!(!failed, "{second}");
    assert_eq!(second["state"], "running", "{second}");
    let second_id = second["job_id"].as_str().unwrap().to_owned();

    // Terminate the second job while it is still queued behind the first job's lock.
    let terminated = fixture.job(
        "session-a",
        json!({ "job_id": second_id, "action": "terminate" }),
    );
    assert_eq!(terminated["terminated"], true, "{terminated}");
    assert_eq!(terminated["state"], "exited", "{terminated}");
    assert!(
        terminated["error"].is_null(),
        "queued termination must record a clean stopped outcome: {terminated}"
    );

    // Release the first job and confirm the terminated second job never launches its command.
    std::fs::write(&release, b"").unwrap();
    let waited = fixture.job(
        "session-a",
        json!({ "job_id": first_id, "action": "wait", "timeout_ms": 10_000 }),
    );
    assert_eq!(waited["state"], "exited", "{waited}");
    assert_eq!(waited["exit_code"], 0, "{waited}");
    assert!(
        !second_started.exists(),
        "queued job terminated before acquiring lock must never launch its command"
    );
}

#[test]
fn background_job_terminated_with_term_handling_loader_never_starts_command() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-term-trap");
    std::fs::create_dir_all(&workspace).unwrap();
    let entered = workspace.join("entered");
    let command_started = workspace.join("command-started");
    let stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-term-handling-direnv",
        &format!(
            r#"
shift 2
finish() {{
  export BCODE_FROM_TRAPPED_TERM=1
  exec "$@"
}}
trap 'finish "$@"' TERM
touch '{}'
while :; do sleep 0.05; done
"#,
            entered.display(),
        ),
    );
    let mut spawn = fixture.spawn(&format!("touch '{}'", command_started.display()), None);
    spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: stand_in.display().to_string(),
        cwd: workspace,
        lock_id: format!("bg-term-trap-{}", std::process::id()),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 30_000,
    });
    let (started, failed) = fixture.start_spawn("session-a", &spawn, LIMITS, &never);
    assert!(!failed, "{started}");
    let job_id = started["job_id"].as_str().unwrap().to_owned();
    until("TERM-handling loader entered", || entered.exists());

    let terminated = fixture.job(
        "session-a",
        json!({ "job_id": job_id, "action": "terminate" }),
    );
    assert_eq!(terminated["terminated"], true, "{terminated}");
    assert_eq!(terminated["state"], "exited", "{terminated}");
    assert!(
        terminated["error"].is_null(),
        "termination with TERM-handling loader must record a deterministic stopped outcome: {terminated}"
    );
    assert!(
        !command_started.exists(),
        "command must never launch after stop even if the loader handled SIGTERM by finishing capture"
    );
}

fn bg_direnv_spawn(
    fixture: &Fixture,
    command: &str,
    program: &Path,
    cwd: &Path,
    lock_id: &str,
) -> Spawn {
    let mut spawn = fixture.spawn(command, Some(10_000));
    spawn.direnv = Some(supervisor::DirenvJobLoad {
        program: program.display().to_string(),
        cwd: cwd.to_path_buf(),
        lock_id: lock_id.to_owned(),
        lock_dir: None,
        target_display: ".envrc".to_owned(),
        timeout_ms: 15_000,
    });
    spawn
}

#[test]
fn two_background_supervisors_serialize_direnv_load_across_processes() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-bg-two-sup");
    std::fs::create_dir_all(&workspace).unwrap();
    let active = workspace.join("active-load");
    let overlap = workspace.join("overlap-detected");
    let first_entered = workspace.join("first-entered");
    let release_first = workspace.join("release-first");
    let second_entered = workspace.join("second-entered");
    let cache = workspace.join("cache-warm");
    let warm_hits = workspace.join("warm-hits");
    let lock_id = format!("bg-two-sup-{}", std::process::id());
    let first_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-serial-first",
        &format!(
            "shift 2\nif ! mkdir '{}' 2>/dev/null; then echo overlap > '{}'; fi\n\
             touch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\n\
             touch '{}'\nrmdir '{}'\nexport BCODE_BG_SERIAL=\"ok\"\nexec \"$@\"",
            active.display(),
            overlap.display(),
            first_entered.display(),
            release_first.display(),
            cache.display(),
            active.display(),
        ),
    );
    let second_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-serial-second",
        &format!(
            "shift 2\ntouch '{}'\nif ! mkdir '{}' 2>/dev/null; then echo overlap > '{}'; fi\n\
             if [ -f '{}' ]; then echo warm >> '{}'; fi\n\
             rmdir '{}'\nexport BCODE_BG_SERIAL=\"ok\"\nexec \"$@\"",
            second_entered.display(),
            active.display(),
            overlap.display(),
            cache.display(),
            warm_hits.display(),
            active.display(),
        ),
    );

    let first_spawn = bg_direnv_spawn(
        &fixture,
        "printf '%s' \"$BCODE_BG_SERIAL\"",
        &first_stand_in,
        &workspace,
        &lock_id,
    );
    let (first, failed_first) = fixture.start_spawn("session-a", &first_spawn, LIMITS, &never);
    assert!(!failed_first, "{first}");
    until("first supervisor acquired lock", || first_entered.exists());

    let second_spawn = bg_direnv_spawn(
        &fixture,
        "printf '%s' \"$BCODE_BG_SERIAL\"",
        &second_stand_in,
        &workspace,
        &lock_id,
    );
    let (second, failed_second) = fixture.start_spawn("session-a", &second_spawn, LIMITS, &never);
    assert!(!failed_second, "{second}");
    assert_eq!(second["state"], "running", "{second}");

    // Confirm genuine contention: second supervisor is running and queued behind the lock, so it
    // cannot enter its loader until `release_first` lets the first supervisor release the lock.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !second_entered.exists(),
        "second supervisor entered direnv loader while first supervisor still held the lock"
    );

    std::fs::write(&release_first, b"").unwrap();
    for started in [first, second] {
        let job_id = started["job_id"].as_str().unwrap().to_owned();
        let waited = fixture.job(
            "session-a",
            json!({ "job_id": job_id, "action": "wait", "timeout_ms": 15_000 }),
        );
        assert_eq!(waited["state"], "exited", "{waited}");
        assert_eq!(waited["exit_code"], 0, "{waited}");
        assert_eq!(waited["output_tail"].as_str().unwrap().trim(), "ok");
    }
    assert!(second_entered.exists());
    assert!(
        !overlap.exists(),
        "two background supervisors with the same lock_id must not load direnv concurrently"
    );
    assert_eq!(
        std::fs::read_to_string(&warm_hits).unwrap().lines().count(),
        1,
        "second supervisor should observe the warm cache populated by the first supervisor"
    );
}

#[test]
fn foreground_and_background_serialize_when_lock_env_vars_are_removed() {
    let fixture = Fixture::new();
    let workspace = fixture.dir.path().join("ws-fg-bg-removed-env");
    std::fs::create_dir_all(&workspace).unwrap();
    let envrc = workspace.join(".envrc");
    std::fs::write(&envrc, "export BCODE_SHARED_LOCK=1\n").unwrap();
    let lock_key = std::fs::canonicalize(&envrc).unwrap();
    let lock_id = crate::direnv_load::lock_id_for(&lock_key);

    let fg_entered = workspace.join("fg-entered");
    let fg_release = workspace.join("fg-release");
    let bg_entered = workspace.join("bg-entered");
    let active = workspace.join("active-load");
    let overlap = workspace.join("overlap-detected");
    let fg_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "fg-barrier-direnv",
        &format!(
            "shift 2\nif ! mkdir '{}' 2>/dev/null; then echo overlap > '{}'; fi\n\
             touch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\n\
             rmdir '{}'\nexport BCODE_SHARED_LOCK=\"fg\"\nexec \"$@\"",
            active.display(),
            overlap.display(),
            fg_entered.display(),
            fg_release.display(),
            active.display(),
        ),
    );
    let bg_stand_in = write_bg_stand_in_direnv(
        &workspace,
        "bg-waiter-direnv",
        &format!(
            "shift 2\ntouch '{}'\nif ! mkdir '{}' 2>/dev/null; then echo overlap > '{}'; fi\n\
             rmdir '{}'\nexport BCODE_SHARED_LOCK=\"bg\"\nexec \"$@\"",
            bg_entered.display(),
            active.display(),
            overlap.display(),
            active.display(),
        ),
    );

    let fg_cwd = workspace.clone();
    let fg_thread = std::thread::spawn(move || {
        crate::direnv_load::load(&crate::direnv_load::LoadRequest {
            program: fg_stand_in.as_os_str(),
            cwd: &fg_cwd,
            lock_key,
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_secs(15),
            cancellation: &bcode_plugin_sdk::ServiceCancellation::default(),
            clock: &crate::wait_clock::WaitClock::default(),
        })
    });
    until("foreground direnv loader reached barrier", || {
        fg_entered.exists()
    });

    // Remove every environment variable consulted by `default_lock_dir()` from the supervised
    // command environment; the supervisor must still share the daemon's lock path.
    let mut bg_spawn = bg_direnv_spawn(
        &fixture,
        "printf '%s' \"$BCODE_SHARED_LOCK\"",
        &bg_stand_in,
        &workspace,
        &lock_id,
    );
    bg_spawn.remove_env = vec![
        std::ffi::OsString::from("XDG_RUNTIME_DIR"),
        std::ffi::OsString::from("XDG_CACHE_HOME"),
        std::ffi::OsString::from("HOME"),
    ];
    let (started, failed) = fixture.start_spawn("session-a", &bg_spawn, LIMITS, &never);
    assert!(!failed, "{started}");
    assert_eq!(started["state"], "running", "{started}");
    let job_id = started["job_id"].as_str().unwrap().to_owned();

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !bg_entered.exists(),
        "background loader entered before foreground released lock despite removed lock env vars"
    );

    std::fs::write(&fg_release, b"").unwrap();
    let fg_loaded = fg_thread.join().unwrap().unwrap();
    assert!(fg_loaded.set_env.contains(&(
        std::ffi::OsString::from("BCODE_SHARED_LOCK"),
        std::ffi::OsString::from("fg")
    )));
    let waited = fixture.job(
        "session-a",
        json!({ "job_id": job_id, "action": "wait", "timeout_ms": 15_000 }),
    );
    assert_eq!(waited["state"], "exited", "{waited}");
    assert_eq!(waited["exit_code"], 0, "{waited}");
    assert_eq!(waited["output_tail"].as_str().unwrap().trim(), "bg");
    assert!(bg_entered.exists());
    assert!(
        !overlap.exists(),
        "foreground and background direnv loads overlapped when lock env vars were removed"
    );
}
