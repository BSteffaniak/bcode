use super::*;
use bcode_plugin_sdk::{ProductHostBridge, ServiceBridgeError, ServiceCancellation};
use bcode_tool::ToolInvocationServiceResolution;

/// Host side of the registration bridge: accepts (or refuses) and records job identifiers.
#[derive(Debug, Default)]
struct FakeHost {
    refuse: bool,
    registered: Mutex<Vec<String>>,
}

impl ProductHostBridge for FakeHost {
    fn request(
        &self,
        request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
        let ServiceBridgeRequest::InvokeService(request) = request else {
            return Err(ServiceBridgeError::Unavailable);
        };
        assert_eq!(request.interface_id, HOST_INTERFACE_ID);
        assert_eq!(request.operation, OP_REGISTER);
        let register: RegisterRequest = serde_json::from_value(request.payload.clone()).unwrap();
        if self.refuse {
            return Ok(ServiceBridgeResponse::Service(
                ToolInvocationServiceResolution::Failed {
                    code: "registration_refused".into(),
                    message: "too many jobs".into(),
                },
            ));
        }
        self.registered.lock().unwrap().push(register.job_id);
        Ok(ServiceBridgeResponse::Service(
            ToolInvocationServiceResolution::Responded { payload: json!({}) },
        ))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: Arc<FakeHost>,
    bridge: ServiceBridge,
    jobs: BackgroundJobs,
}

const LIMITS: Limits = Limits {
    per_session: 4,
    total: 8,
    max_log_bytes: 1024 * 1024,
};

const fn never() -> bool {
    false
}

impl Fixture {
    fn new() -> Self {
        Self::with_host(FakeHost::default())
    }

    fn with_host(host: FakeHost) -> Self {
        let host = Arc::new(host);
        Self {
            dir: tempfile::tempdir().unwrap(),
            bridge: ServiceBridge::from_owned(
                Arc::clone(&host) as Arc<dyn ProductHostBridge>,
                ServiceCancellation::default(),
            ),
            host,
            jobs: BackgroundJobs::default(),
        }
    }

    fn start_in(
        &self,
        session: &str,
        command: &str,
        limits: Limits,
        cancelled: &dyn Fn() -> bool,
    ) -> (serde_json::Value, bool) {
        let response = self.jobs.start(
            &Owner {
                session_id: session,
                invocation_id: "call-1",
                bridge: &self.bridge,
                artifact_dir: self.dir.path(),
            },
            &Spawn {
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
            },
            limits,
            cancelled,
        );
        let value = serde_json::from_str(&response.output)
            .unwrap_or_else(|_| serde_json::Value::String(response.output.clone()));
        (value, response.is_error)
    }

    fn start(&self, command: &str) -> serde_json::Value {
        let (value, is_error) = self.start_in("session-a", command, LIMITS, &never);
        assert!(!is_error, "{value}");
        value
    }

    fn job(&self, session: &str, arguments: serde_json::Value) -> serde_json::Value {
        let arguments: JobArguments = serde_json::from_value(arguments).unwrap();
        let response = self.jobs.job_tool(session, &arguments, &never);
        serde_json::from_str(&response.output).unwrap()
    }

    fn wait(&self, job_id: &str) -> serde_json::Value {
        self.job(
            "session-a",
            json!({"job_id": job_id, "action": "wait", "timeout_ms": 20_000}),
        )
    }
}

fn job_id(value: &serde_json::Value) -> String {
    value["job_id"].as_str().unwrap().to_owned()
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn starting_returns_a_handle_log_and_first_output_at_once() {
    let fixture = Fixture::new();
    let started = Instant::now();
    let value = fixture.start("printf 'ready\\n'; sleep 30");
    assert!(started.elapsed() < Duration::from_secs(5));
    let id = job_id(&value);
    assert_eq!(value["mode"], "background");
    assert_eq!(value["state"], "running");
    assert!(value["first_output"].as_str().unwrap().contains("ready"));
    let log = PathBuf::from(value["log_path"].as_str().unwrap());
    assert!(log.starts_with(fixture.dir.path().join("shell-jobs")));
    assert!(log.exists());
    assert_eq!(*fixture.host.registered.lock().unwrap(), vec![id]);
    fixture.jobs.terminate_all();
}

#[test]
fn status_output_and_wait_report_the_job() {
    let fixture = Fixture::new();
    let id =
        job_id(&fixture.start("sleep 1.5; seq 1 2000; printf '\\033[31mred\\033[0m\\n'; exit 3"));
    let status = fixture.job("session-a", json!({"job_id": id}));
    assert_eq!(status["state"], "running");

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
    let arguments: JobArguments =
        serde_json::from_value(json!({"job_id": id, "action": "wait"})).unwrap();
    let cancelled = fixture.jobs.job_tool("session-a", &arguments, &|| true);
    assert!(started.elapsed() < Duration::from_secs(5));
    let cancelled: serde_json::Value = serde_json::from_str(&cancelled.output).unwrap();
    assert_eq!(cancelled["state"], "running");
    assert_eq!(cancelled["timed_out"], false);
    fixture.jobs.terminate_all();
}

#[test]
fn turn_cancellation_while_starting_leaves_the_job_running() {
    let fixture = Fixture::new();
    let (value, is_error) = fixture.start_in("session-a", "sleep 30", LIMITS, &|| true);
    assert!(!is_error, "{value}");
    std::thread::sleep(Duration::from_millis(300));
    let status = fixture.job("session-a", json!({"job_id": job_id(&value)}));
    assert_eq!(status["state"], "running");
    fixture.jobs.terminate_all();
}

#[test]
fn terminate_kills_the_whole_process_group() {
    let fixture = Fixture::new();
    let pid_file = fixture.dir.path().join("descendant.pid");
    let id = job_id(&fixture.start(&format!(
        "sleep 60 & echo $! > {}; sleep 60",
        pid_file.display()
    )));
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pid_file).map_or(true, |text| text.trim().is_empty())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let descendant: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(descendant));

    let terminated = fixture.job("session-a", json!({"job_id": id, "action": "terminate"}));
    assert_eq!(terminated["terminated"], true);
    assert_eq!(terminated["state"], "exited");
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(descendant) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(descendant), "the descendant outlived terminate");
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
    fixture.jobs.terminate_all();
}

#[test]
fn unknown_and_foreign_handles_report_unknown() {
    let fixture = Fixture::new();
    let unknown = fixture.job("session-a", json!({"job_id": "job-gone-1"}));
    assert_eq!(unknown["state"], "unknown");
    let id = job_id(&fixture.start("sleep 30"));
    // Another session cannot see or terminate this session's job.
    let foreign = fixture.job("session-b", json!({"job_id": id, "action": "terminate"}));
    assert_eq!(foreign["state"], "unknown");
    assert_eq!(
        fixture.job("session-a", json!({"job_id": id}))["state"],
        "running"
    );
    assert_eq!(
        fixture.jobs.status(&JobRequest {
            job_id: "job-gone-1".into(),
            artifact_root: None,
        }),
        StatusResponse::Unknown
    );
    fixture.jobs.terminate_all();
}

#[test]
fn the_host_collects_one_notification_per_unseen_exit() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 1.2; echo built; exit 2"));
    let request = JobRequest {
        job_id: id.clone(),
        artifact_root: None,
    };
    assert_eq!(fixture.jobs.status(&request), StatusResponse::Running);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        let status = fixture.jobs.status(&request);
        if status != StatusResponse::Running || Instant::now() > deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let StatusResponse::Exited {
        notification: Some(notification),
    } = status
    else {
        panic!("expected a notification, got {status:?}");
    };
    assert!(notification.text.contains(&id));
    assert!(notification.text.contains("exited with status 2"));
    assert!(notification.text.contains("built"));
    assert!(notification.text.contains("shell-jobs"));
    assert!(notification.text.len() <= MAX_NOTIFICATION_TEXT_BYTES);
    // Collected once.
    assert_eq!(
        fixture.jobs.status(&request),
        StatusResponse::Exited { notification: None }
    );
}

#[test]
fn exits_the_session_already_saw_are_not_notified() {
    let fixture = Fixture::new();
    // Exits before shell.run returns, so the result reports it.
    let quick = fixture.start("echo done");
    assert_eq!(quick["state"], "exited");
    assert!(quick["first_output"].as_str().unwrap().contains("done"));
    assert_eq!(
        fixture.jobs.status(&JobRequest {
            job_id: job_id(&quick),
            artifact_root: None,
        }),
        StatusResponse::Exited { notification: None }
    );
    // Seen through shell.job wait.
    let waited = job_id(&fixture.start("sleep 1.2"));
    fixture.wait(&waited);
    assert_eq!(
        fixture.jobs.status(&JobRequest {
            job_id: waited,
            artifact_root: None,
        }),
        StatusResponse::Exited { notification: None }
    );
}

#[test]
fn ending_the_session_kills_and_forgets_its_jobs() {
    let fixture = Fixture::new();
    let id = job_id(&fixture.start("sleep 30"));
    let request = JobRequest {
        job_id: id.clone(),
        artifact_root: None,
    };
    assert!(fixture.jobs.terminate(&request).known);
    assert_eq!(fixture.jobs.status(&request), StatusResponse::Unknown);
    assert_eq!(
        fixture.job("session-a", json!({"job_id": id}))["state"],
        "unknown"
    );
    assert!(!fixture.jobs.terminate(&request).known);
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
    // The reserved slot is released.
    assert!(fixture.jobs.lock().jobs.is_empty());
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
