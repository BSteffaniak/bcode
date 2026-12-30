use std::io::{BufRead as _, BufReader};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use bcode_ipc::IpcEndpoint;
use rustix::process::Signal;

use super::*;
use crate::{current_executable_identity, daemon_status_matches_record};

const HELPER_MODE: &str = "BCODE_TEST_HELPER_DAEMON";
const HELPER_SOCKET: &str = "BCODE_TEST_HELPER_SOCKET";
const RECORD_MARK: &str = "helper-record ";
/// Short, so that a test which expects a kill does not sit out the real grace period.
const GRACE: Duration = Duration::from_millis(200);
/// Longer than any test waits. Processes a test starts end after it by themselves, so that none
/// outlives a test run that was killed.
const HELPER_LIFETIME: Duration = Duration::from_secs(600);

/// A process that the test is the parent of. It is not reaped before the test asks for that, and
/// it is ended with the test.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What the helper daemon does once it is told to stop.
#[derive(Clone, Copy)]
enum OnStop {
    /// Close the endpoint and keep running, like a daemon whose shutdown takes long.
    Linger,
    /// End at once.
    Exit,
}

struct Helper {
    process: Owned,
    record: DaemonRecord,
    _dir: tempfile::TempDir,
}

/// Start this test binary as a daemon that answers for its identity as a real one does.
fn helper(on_stop: OnStop) -> Helper {
    let dir = tempfile::tempdir().expect("socket directory");
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "termination::tests::helper_daemon",
            "--nocapture",
        ])
        .env(
            HELPER_MODE,
            match on_stop {
                OnStop::Linger => "linger",
                OnStop::Exit => "exit",
            },
        )
        .env(HELPER_SOCKET, dir.path().join("ipc").join("daemon.sock"))
        .stdout(Stdio::piped())
        .spawn()
        .expect("helper daemon");
    let stdout = BufReader::new(child.stdout.take().expect("helper output"));
    let process = Owned(child);
    let record = stdout
        .lines()
        .map(|line| line.expect("helper output line"))
        .find_map(|line| {
            line.split_once(RECORD_MARK)
                .map(|(_, json)| serde_json::from_str(json).expect("helper record"))
        })
        .expect("helper announces its record");
    Helper {
        process,
        record,
        _dir: dir,
    }
}

/// The helper daemon itself; does nothing in an ordinary test run.
#[tokio::test]
async fn helper_daemon() {
    let Ok(mode) = std::env::var(HELPER_MODE) else {
        return;
    };
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("termination handler");
    let socket = std::env::var_os(HELPER_SOCKET).expect("helper socket");
    let endpoint = IpcEndpoint::unix_socket(Path::new(&socket));
    let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("helper listener");
    let (executable, digest) = current_executable_identity().expect("helper identity");
    let record = DaemonRecord::current_with_digest(
        &endpoint,
        "helper.log".into(),
        Some(executable),
        Some(digest),
        format!("helper-{}", std::process::id()),
    )
    .expect("helper record");
    println!(
        "{RECORD_MARK}{}",
        serde_json::to_string(&record).expect("record json")
    );
    let status = bcode_ipc::DaemonStatus {
        namespace: record.namespace.clone(),
        protocol_version: record.protocol_version,
        artifact_id: record.artifact_id.clone(),
        build_fingerprint: record.build_fingerprint.clone(),
        executable_digest: record.executable_digest.clone(),
        storage_writer_epoch: record.storage_writer_epoch,
        state_location_id: record.state_location_id.clone(),
        session_event_schema_version: None,
        pid: record.pid,
        instance_id: record.instance_id.clone(),
        started_at_unix_ms: record.started_at_unix_ms,
    };
    assert!(daemon_status_matches_record(&record, &status));
    let lifetime = tokio::time::sleep(HELPER_LIFETIME);
    tokio::pin!(lifetime);
    loop {
        tokio::select! {
            () = &mut lifetime => std::process::exit(1),
            _ = stop.recv() => break,
            stream = listener.accept() => {
                let Ok(mut stream) = stream else { continue };
                let Ok(request) = bcode_ipc::recv_envelope(&mut stream).await else { continue };
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion::current(),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: status.clone(),
                });
                let envelope = bcode_ipc::response_envelope(request.request_id, &response)
                    .expect("hello response");
                let _ = bcode_ipc::send_envelope(&mut stream, &envelope).await;
            }
        }
    }
    if mode == "linger" {
        drop(listener);
        // The test ends this process.
        lifetime.await;
    }
    std::process::exit(0);
}

/// An unrelated process that must survive whatever happens to a record that names its number.
fn bystander() -> Owned {
    Owned(
        Command::new("sleep")
            .arg(HELPER_LIFETIME.as_secs().to_string())
            .spawn()
            .expect("bystander"),
    )
}

/// Assert that nothing but this signal reached the process.
fn assert_untouched(mut process: Owned) {
    assert!(process.0.try_wait().expect("bystander status").is_none());
    let pid = native_pid(Pid::from_u32(process.0.id())).expect("pid");
    // Not `HUP`, which a process started under `nohup` ignores.
    rustix::process::kill_process(pid, Signal::USR1).expect("end bystander");
    let status = process.0.wait().expect("bystander status");
    assert_eq!(status.signal(), Some(Signal::USR1.as_raw()));
}

fn record_for(pid: u32, directory: &Path) -> DaemonRecord {
    let (executable, digest) = current_executable_identity().expect("identity");
    let mut record = DaemonRecord::current_with_digest(
        &IpcEndpoint::unix_socket(directory.join("nobody.sock")),
        "daemon.log".into(),
        Some(executable),
        Some(digest),
        "ended".to_owned(),
    )
    .expect("record");
    record.pid = Some(pid);
    if let Some(start_time) = running_start_time(Pid::from_u32(pid)) {
        record.started_at_unix_ms = start_time * 1_000;
    }
    record
}

fn assert_killed(mut helper: Helper) {
    let status = helper.process.0.wait().expect("helper status");
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
}

#[tokio::test]
async fn a_daemon_that_closed_its_endpoint_and_still_runs_is_killed() {
    let helper = helper(OnStop::Linger);
    let process = ProcessHandle::open(helper.process.0.id()).expect("bind");
    terminate_bound(&helper.record, process, GRACE)
        .await
        .expect("daemon ended");
    assert_killed(helper);
}

#[tokio::test]
async fn a_daemon_is_also_killed_without_a_pidfd() {
    let helper = helper(OnStop::Linger);
    let process = ProcessHandle::open_by_start_time(helper.process.0.id());
    assert!(process.is_some());
    terminate_bound(&helper.record, process, GRACE)
        .await
        .expect("daemon ended");
    assert_killed(helper);
}

#[tokio::test]
async fn a_daemon_that_ended_and_was_not_reaped_counts_as_stopped() {
    let mut helper = helper(OnStop::Exit);
    // The test is the parent and has not waited, so the ended daemon stays a zombie.
    terminate_daemon(&helper.record)
        .await
        .expect("daemon ended");
    wait_for_daemon_exit(&helper.record)
        .await
        .expect("daemon ended");
    assert!(helper.process.0.wait().expect("helper status").success());
    // And once it is reaped.
    terminate_daemon(&helper.record).await.expect("daemon gone");
    wait_for_daemon_exit(&helper.record)
        .await
        .expect("daemon gone");
}

#[tokio::test]
async fn a_daemon_that_was_already_a_zombie_counts_as_stopped() {
    let directory = tempfile::tempdir().expect("directory");
    let mut ended = bystander();
    let record = record_for(ended.0.id(), directory.path());
    let by_start_time = ProcessHandle::open_by_start_time(ended.0.id()).expect("bind");
    let process = ProcessHandle::open(ended.0.id())
        .expect("bind")
        .expect("running");
    ended.0.kill().expect("end the process");
    assert!(
        process
            .exited_within(Duration::from_secs(60))
            .await
            .expect("observe")
    );
    assert!(by_start_time.has_exited().expect("observe"));
    assert_eq!(
        classify_daemon_record(&record).await,
        DaemonRecordClassification::UnreachableStale
    );
    terminate_daemon(&record).await.expect("gone");
    wait_for_daemon_exit(&record).await.expect("gone");
}

/// A process whose main thread ended while another thread runs; does nothing in an ordinary test
/// run.
#[cfg(target_os = "linux")]
#[test]
fn helper_without_main_thread() {
    extern "C" fn end_thread(_: libc::c_int) {
        // SAFETY: a plain system call that ends only the calling thread.
        unsafe { libc::syscall(libc::SYS_exit, 0) };
    }
    if std::env::var_os(HELPER_MODE).is_none() {
        return;
    }
    // The test harness runs this on another thread, so the main thread ends itself when it gets
    // a signal.
    let handler = end_thread as extern "C" fn(libc::c_int);
    // SAFETY: the handler has the signature that `signal` expects and makes one system call. The
    // main thread of a process has the number of the process.
    unsafe {
        libc::signal(libc::SIGUSR2, handler as libc::sighandler_t);
        let pid = libc::getpid();
        libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR2);
    }
    std::thread::sleep(HELPER_LIFETIME);
    std::process::exit(0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_process_whose_main_thread_ended_first_still_runs() {
    let directory = tempfile::tempdir().expect("directory");
    let mut process = Owned(
        Command::new(std::env::current_exe().expect("test executable"))
            // Two test threads, so that the helper does not run on the main thread.
            .args([
                "--exact",
                "termination::tests::helper_without_main_thread",
                "--test-threads=2",
            ])
            .env(HELPER_MODE, "without-main-thread")
            .stdout(Stdio::null())
            .spawn()
            .expect("helper"),
    );
    let pid = Pid::from_u32(process.0.id());
    let record = record_for(process.0.id(), directory.path());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut system = System::new();
        system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        if system.process(pid).expect("helper runs").status() == ProcessStatus::Zombie {
            break;
        }
        assert!(Instant::now() < deadline, "the main thread did not end");
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let by_start_time = ProcessHandle::open_by_start_time(process.0.id()).expect("still runs");
    assert!(!by_start_time.has_exited().expect("observe"));
    assert_eq!(
        classify_daemon_record(&record).await,
        DaemonRecordClassification::Unverifiable
    );
    process.0.kill().expect("end the helper");
    assert!(
        by_start_time
            .exited_within(Duration::from_secs(60))
            .await
            .expect("observe")
    );
    assert_eq!(
        classify_daemon_record(&record).await,
        DaemonRecordClassification::UnreachableStale
    );
}

#[tokio::test]
async fn a_daemon_without_a_process_is_not_stopped_while_its_endpoint_accepts() {
    let directory = tempfile::tempdir().expect("directory");
    // Above the largest process number of any system.
    let record = record_for(i32::MAX.unsigned_abs(), directory.path());
    // Accepts connections and never answers.
    let listener = std::os::unix::net::UnixListener::bind(directory.path().join("nobody.sock"))
        .expect("listener");
    let error = terminate_daemon(&record)
        .await
        .expect_err("still reachable");
    assert!(
        matches!(
            error,
            DaemonTerminationError::Refused(DaemonRecordClassification::Unverifiable)
        ),
        "{error}"
    );
    let error = wait_for_exit_within(&record, GRACE)
        .await
        .expect_err("still reachable");
    assert!(
        matches!(error, DaemonTerminationError::StillRunning { .. }),
        "{error}"
    );
    drop(listener);
    terminate_daemon(&record).await.expect("gone");
    wait_for_daemon_exit(&record).await.expect("gone");
}

#[tokio::test]
async fn a_reused_process_number_is_refused_and_not_signaled() {
    let directory = tempfile::tempdir().expect("directory");
    let other = bystander();
    let mut record = record_for(other.0.id(), directory.path());
    // The recorded daemon started before the process that has its number now.
    record.started_at_unix_ms -= 3_600_000;
    let error = terminate_daemon(&record).await.expect_err("not the daemon");
    assert!(
        matches!(
            error,
            DaemonTerminationError::Refused(DaemonRecordClassification::UnreachableStale)
        ),
        "{error}"
    );
    // For waiting, a reused number proves that the recorded daemon ended.
    wait_for_daemon_exit(&record).await.expect("daemon gone");
    assert_untouched(other);
}

#[test]
fn without_a_pidfd_a_reused_process_number_is_not_signaled() {
    let other = bystander();
    let process = ProcessHandle {
        pid: Pid::from_u32(other.0.id()),
        binding: Binding::StartTime(1),
    };
    assert!(process.has_exited().expect("observe"));
    process.signal(Signal::KILL).expect("nothing to signal");
    assert_untouched(other);
}
