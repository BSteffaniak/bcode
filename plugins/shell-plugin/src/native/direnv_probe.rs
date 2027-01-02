//! Bounded, content-free diagnostics for the host's direnv preflight.
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use crate::wait_clock::WaitClock;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// `direnv status --json` is a small fixed document; anything larger is not trusted.
const STATUS_OUTPUT_LIMIT: u64 = 64 * 1024;

#[derive(Debug)]
enum Failure {
    Spawn(io::Error),
    Wait(io::Error),
    Exit(std::process::ExitStatus),
    Timeout,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(
                f,
                "spawn failed (kind={:?}, os_code={:?})",
                error.kind(),
                error.raw_os_error()
            ),
            Self::Wait(error) => write!(
                f,
                "wait failed (kind={:?}, os_code={:?})",
                error.kind(),
                error.raw_os_error()
            ),
            Self::Exit(status) => write!(f, "process failed ({status})"),
            Self::Timeout => f.write_str("timed out; direct probe process killed and reaped"),
        }
    }
}

/// Spawn `command`, retrying transient Linux `ETXTBSY` races when another thread forks while a
/// freshly written script is being closed.
fn spawn_retrying_busy(command: &mut Command) -> io::Result<std::process::Child> {
    for attempt in 0..5 {
        match command.spawn() {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 4 => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
    unreachable!("loop returns on final attempt")
}

/// Run `command`, killing and reaping it once `timeout` passed by `clock`.
fn run(command: &mut Command, timeout: Duration, clock: &WaitClock) -> Result<(), Failure> {
    // Never expose arbitrary executable output at the public tool-error boundary.
    // Null streams also avoid pipe backpressure and unbounded output buffering.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = spawn_retrying_busy(command).map_err(Failure::Spawn)?;
    let deadline = clock.now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(Failure::Exit(status)),
            Ok(None) if clock.now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                child.wait().map_err(Failure::Wait)?;
                return Err(Failure::Timeout);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::Wait(error));
            }
        }
    }
}

fn bounded_path(path: &Path) -> String {
    // Escape controls and bound even attacker-controlled path names.
    path.to_string_lossy()
        .chars()
        .take(256)
        .flat_map(char::escape_default)
        .collect()
}

/// Approval state of the `.envrc` direnv would load for a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RcApproval {
    /// The file is approved, or its state could not be determined; `direnv exec`
    /// keeps reporting its own outcome.
    AllowedOrUnknown,
    /// The file has not been approved (`direnv allow`) for its current content.
    NotAllowed(PathBuf),
    /// The file was explicitly denied (`direnv deny`).
    Denied(PathBuf),
}

/// Read the approval state direnv reports for `cwd` without approving or loading it.
///
/// Any failure (direnv without `status --json`, timeout, malformed output) is reported
/// as [`RcApproval::AllowedOrUnknown`] so callers keep the previous `direnv exec` behavior.
#[cfg_attr(not(test), allow(dead_code))]
pub fn rc_approval(cwd: &Path) -> RcApproval {
    rc_approval_with(OsStr::new("direnv"), cwd)
}

/// [`rc_approval`], running `program` as the direnv executable.
pub fn rc_approval_with(program: &OsStr, cwd: &Path) -> RcApproval {
    let mut command = Command::new(program);
    command.args(["status", "--json"]).current_dir(cwd);
    run_capture(
        &mut command,
        PROBE_TIMEOUT,
        STATUS_OUTPUT_LIMIT,
        &WaitClock::default(),
    )
    .ok()
    .map_or(RcApproval::AllowedOrUnknown, |stdout| parse_status(&stdout))
}

fn parse_status(stdout: &[u8]) -> RcApproval {
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return RcApproval::AllowedOrUnknown;
    };
    let found = &status["state"]["foundRC"];
    let Some(path) = found["path"].as_str().filter(|path| !path.is_empty()) else {
        return RcApproval::AllowedOrUnknown;
    };
    // direnv's AllowStatus enumeration: 0 allowed, 1 not allowed, 2 denied.
    match found["allowed"].as_u64() {
        Some(1) => RcApproval::NotAllowed(PathBuf::from(path)),
        Some(2) => RcApproval::Denied(PathBuf::from(path)),
        _ => RcApproval::AllowedOrUnknown,
    }
}

/// Run `command` and return at most `limit` bytes of its stdout, killing and reaping it once
/// `timeout` passed by `clock`.
fn run_capture(
    command: &mut Command,
    timeout: Duration,
    limit: u64,
    clock: &WaitClock,
) -> Result<Vec<u8>, Failure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn_retrying_busy(command).map_err(Failure::Spawn)?;
    let stdout = child.stdout.take();
    // Read on a detached thread so neither a silent child nor a descendant that keeps
    // the pipe open can defeat the deadline; the bound keeps a misbehaving executable
    // from growing memory, and the timeout kills and reaps the direct child.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(stdout) = stdout {
            let _ = stdout.take(limit).read_to_end(&mut bytes);
        }
        let _ = sender.send(bytes);
    });
    let deadline = clock.now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => loop {
                if clock.now() >= deadline {
                    return Err(Failure::Timeout);
                }
                match receiver.recv_timeout(Duration::from_millis(10)) {
                    Ok(bytes) => return Ok(bytes),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(Failure::Timeout);
                    }
                }
            },
            Ok(Some(status)) => return Err(Failure::Exit(status)),
            Ok(None) if clock.now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                child.wait().map_err(Failure::Wait)?;
                return Err(Failure::Timeout);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::Wait(error));
            }
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn check(requested_cwd: Option<&Path>) -> Result<(), String> {
    check_with(OsStr::new("direnv"), requested_cwd)
}

pub fn check_with(program: &OsStr, requested_cwd: Option<&Path>) -> Result<(), String> {
    let started = Instant::now();
    run(
        Command::new(program).arg("version"),
        PROBE_TIMEOUT,
        &WaitClock::default(),
    )
    .map_err(|failure| {
        let path = std::env::var_os("PATH");
        let fingerprint = path.as_ref().map_or_else(|| "unset".to_owned(), |value| {
            hex::encode(Sha256::digest(value.as_encoded_bytes()))
        });
        let entries = path.as_ref().map_or(0, |value| std::env::split_paths(value).count());
        let host_cwd = std::env::current_dir().map_or_else(|_| "unavailable".to_owned(), |path| bounded_path(&path));
        let requested = requested_cwd.map_or_else(|| "inherited".to_owned(), bounded_path);
        // A lookup hint, not a replacement resolver: preserve Command's launch semantics.
        let candidate = path.as_ref().and_then(|value| {
            std::env::split_paths(value).map(|dir| dir.join(program))
                .find(|candidate| candidate.symlink_metadata().is_ok())
        }).map_or_else(|| "none".to_owned(), |path| bounded_path(&path));
        format!("direnv preflight `direnv version`: {failure}; elapsed_ms={}; host_cwd={host_cwd}; requested_cwd={requested}; PATH_entries={entries}; PATH_sha256={fingerprint}; first_existing_candidate={candidate} (lookup hint only); stdout/stderr suppressed", started.elapsed().as_millis())
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Arc, Mutex};

    /// A clock that never moves: a probe judged by it never times out, however slowly a
    /// loaded machine runs it.
    fn held() -> WaitClock {
        let now = Instant::now();
        WaitClock::injected(move || now)
    }

    /// A clock that moves a whole `step` on every read, so a probe judged by it times out
    /// on its first check of a still-running child.
    fn racing(step: Duration) -> WaitClock {
        let now = Arc::new(Mutex::new(Instant::now()));
        WaitClock::injected(move || {
            let mut now = now.lock().unwrap();
            *now += step;
            *now
        })
    }

    fn script(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path)
    }

    #[test]
    fn successful_probe() {
        let (_dir, path) = script("exit 0");
        let result = run(&mut Command::new(path), PROBE_TIMEOUT, &held());
        assert!(result.is_ok(), "successful probe failed: {result:?}");
    }

    #[test]
    fn missing_and_broken_symlink_report_spawn_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let link = dir.path().join("broken");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        for path in [missing, link] {
            let failure = run(&mut Command::new(path), PROBE_TIMEOUT, &held()).unwrap_err();
            assert!(matches!(&failure, Failure::Spawn(e) if e.kind() == io::ErrorKind::NotFound));
            assert!(failure.to_string().contains("os_code=Some("));
        }
    }

    #[test]
    fn permission_error_is_not_reported_as_missing() {
        let (_dir, path) = script("exit 0");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            matches!(run(&mut Command::new(path), PROBE_TIMEOUT, &held()), Err(Failure::Spawn(e)) if e.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn exit_and_signal_are_distinct_and_output_is_not_exposed() {
        use std::os::unix::process::ExitStatusExt as _;
        let (_dir, path) = script("echo PRIVATE_TOKEN >&2; exit 7");
        let failure = run(&mut Command::new(path), PROBE_TIMEOUT, &held()).unwrap_err();
        assert!(!failure.to_string().contains("PRIVATE_TOKEN"));
        assert!(matches!(failure, Failure::Exit(status) if status.code() == Some(7)));
        let (_dir, path) = script("kill -TERM $$");
        assert!(
            matches!(run(&mut Command::new(path), PROBE_TIMEOUT, &held()), Err(Failure::Exit(status)) if status.signal() == Some(15))
        );
    }

    #[test]
    fn hanging_probe_times_out_and_is_reaped() {
        // Returning at all proves the child was killed and reaped: it never exits by itself.
        let (_dir, path) = script("while :; do :; done");
        assert!(matches!(
            run(
                &mut Command::new(path),
                PROBE_TIMEOUT,
                &racing(PROBE_TIMEOUT)
            ),
            Err(Failure::Timeout)
        ));
    }

    #[test]
    fn status_reports_blocked_and_denied_rc_files() {
        let status = |allowed: u8| {
            format!(
                r#"{{"config":{{}},"state":{{"foundRC":{{"allowed":{allowed},"path":"/w/.envrc"}},"loadedRC":null}}}}"#
            )
        };
        assert_eq!(
            parse_status(status(0).as_bytes()),
            RcApproval::AllowedOrUnknown
        );
        assert_eq!(
            parse_status(status(1).as_bytes()),
            RcApproval::NotAllowed(PathBuf::from("/w/.envrc"))
        );
        assert_eq!(
            parse_status(status(2).as_bytes()),
            RcApproval::Denied(PathBuf::from("/w/.envrc"))
        );
        for unknown in [
            &b"not json"[..],
            br#"{"state":{"foundRC":null}}"#,
            br#"{"state":{"foundRC":{"allowed":1}}}"#,
        ] {
            assert_eq!(parse_status(unknown), RcApproval::AllowedOrUnknown);
        }
    }

    #[test]
    fn captured_status_output_is_bounded_and_failures_are_distinct() {
        // `sh -c` avoids ETXTBSY races from executing freshly written scripts under
        // parallel test forks.
        let sh = |body: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", body]);
            command
        };
        assert_eq!(
            run_capture(&mut sh("printf 0123456789"), PROBE_TIMEOUT, 4, &held()).unwrap(),
            b"0123"
        );
        assert!(matches!(
            run_capture(&mut sh("printf ok; exit 3"), PROBE_TIMEOUT, 64, &held()),
            Err(Failure::Exit(_))
        ));
        assert!(matches!(
            run_capture(
                &mut sh("while :; do :; done"),
                PROBE_TIMEOUT,
                64,
                &racing(PROBE_TIMEOUT)
            ),
            Err(Failure::Timeout)
        ));
    }

    #[test]
    fn path_diagnostics_escape_controls_and_bound_input() {
        let rendered = bounded_path(Path::new("/tmp/a\n\u{1b}[31m"));
        assert!(!rendered.contains('\n'));
        assert!(!rendered.contains('\u{1b}'));
        assert_eq!(bounded_path(Path::new(&"a".repeat(1_000))).len(), 256);
    }
}
