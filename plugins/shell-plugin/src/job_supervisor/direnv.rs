//! Low-level `direnv` environment capture and cross-process serialization shared by foreground
//! shell execution and the detached background job supervisor.
//!
//! Runs `direnv exec <cwd> bash --posix -c <capture>` so:
//! * non-interactive Bash startup hooks (`$BASH_ENV`) and interactive hooks (`$ENV`) do not run
//!   during capture (they stay intact in the captured environment and run once in the command);
//! * the captured delta is applied only to the target command, never to the host or supervisor;
//! * cross-process advisory file locks (`File::try_lock`) prevent concurrent loads of the same
//!   canonical `.envrc` across foreground calls, background supervisors, and separate daemons.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{Stop, Strays, platform};

/// Maximum bytes read from the environment-capture stdout stream.
const MAX_ENV_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
/// Poll interval for child exit, stdout capture, and advisory lock waits.
pub const POLL_SLICE: Duration = Duration::from_millis(10);
/// Grace period between `SIGTERM` and `SIGKILL` when stopping a loader or its survivors.
pub const STOP_GRACE: Duration = Duration::from_millis(200);
/// Bounded wait for killed loader descendants to exit before releasing the load gate.
const STOP_KILL_WAIT: Duration = Duration::from_millis(500);

/// Bash-builtin-only script run under `bash --posix -c` (which ignores `$BASH_ENV` and `$ENV`)
/// that prints every set exported variable between NUL-framed markers.
const ENV_CAPTURE_SCRIPT: &str = concat!(
    "printf '\\0%s\\0' \"$1\"; ",
    "(compgen -e || true) | while IFS= read -r __bcode_env_k; do ",
    "if [ -n \"$__bcode_env_k\" ] && [ -n \"${!__bcode_env_k+x}\" ]; then ",
    "printf '%s=%s\\0' \"$__bcode_env_k\" \"${!__bcode_env_k}\"; ",
    "fi; done; ",
    "printf '%s\\0' \"$2\""
);

static CAPTURE_MARKER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Environment delta produced by `direnv` relative to the baseline environment.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadedEnv {
    /// Variables removed by `direnv` that must be unset before running the command.
    pub remove_env: Vec<OsString>,
    /// Variables added or changed by `direnv` that must be set before running the command.
    pub set_env: Vec<(OsString, OsString)>,
}

/// Why loading the `direnv` environment failed before the command started.
#[derive(Debug)]
pub enum LoadError {
    /// The load (or waiting for a peer load of the same `.envrc`) exceeded `load_timeout_ms`.
    TimedOut {
        timeout_ms: u64,
        waited_for_peer: bool,
    },
    /// The invocation or job was cancelled/stopped while loading `direnv`.
    Cancelled,
    /// Spawning `direnv` failed.
    Spawn(io::Error),
    /// Waiting on the `direnv` child failed.
    Wait(io::Error),
    /// `direnv` exited with a non-zero status or signal.
    Exit(ExitStatus),
    /// `direnv` exited cleanly without completing the environment capture markers.
    IncompleteCapture,
}

impl LoadError {
    /// Secret-safe, user- and model-facing diagnostic naming `direnv` and making clear that the
    /// command itself never started.
    #[must_use]
    pub fn describe(&self, target_display: &str) -> String {
        match self {
            Self::TimedOut {
                timeout_ms,
                waited_for_peer: false,
            } => format!(
                "direnv timed out after {timeout_ms}ms while loading {target_display}; the command did not start, so it is safe to run again. Increase `[tools.shell.env] load_timeout_ms` if loading needs more time, or pass `env_mode: \"inherit\"` on this call to run without direnv."
            ),
            Self::TimedOut {
                timeout_ms,
                waited_for_peer: true,
            } => format!(
                "direnv timed out after {timeout_ms}ms while waiting for another direnv load of {target_display}; the command did not start, so it is safe to run again. Increase `[tools.shell.env] load_timeout_ms` if loading needs more time, or pass `env_mode: \"inherit\"` on this call to run without direnv."
            ),
            Self::Cancelled => format!(
                "cancelled while direnv was loading {target_display}; the command did not start."
            ),
            Self::Spawn(error) => format!(
                "direnv could not be started while loading {target_display} (kind={:?}, os_code={:?}); the command did not start.",
                error.kind(),
                error.raw_os_error()
            ),
            Self::Wait(error) => format!(
                "direnv wait failed while loading {target_display} (kind={:?}, os_code={:?}); the command did not start.",
                error.kind(),
                error.raw_os_error()
            ),
            Self::Exit(status) => format!(
                "direnv failed to load {target_display} ({status}); the command did not start. Run `direnv status` or `direnv exec` in the workspace to inspect why, or pass `env_mode: \"inherit\"` on this call to run without direnv."
            ),
            Self::IncompleteCapture => format!(
                "direnv exited without completing environment capture for {target_display}; the command did not start. Pass `env_mode: \"inherit\"` on this call to run without direnv."
            ),
        }
    }
}

/// Held advisory file lock for one canonical `.envrc` key; released on drop (or process exit).
pub struct CrossProcessLock {
    _file: Option<File>,
}

fn lock_file_path(lock_id: &str) -> Option<PathBuf> {
    if lock_id.is_empty()
        || lock_id.len() > 128
        || !lock_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    let dir = std::env::temp_dir().join("bcode-direnv-locks");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{lock_id}.lock")))
}

/// Acquire a cross-process advisory exclusive lock for `lock_id`, polling until `timed_out` or
/// `cancelled`. If the lock directory cannot be created/opened, falls back cleanly without
/// failing the load.
pub fn acquire_cross_process_lock(
    lock_id: &str,
    timeout_ms: u64,
    timed_out: &dyn Fn() -> bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<CrossProcessLock, LoadError> {
    let Some(path) = lock_file_path(lock_id) else {
        return Ok(CrossProcessLock { _file: None });
    };
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
    else {
        return Ok(CrossProcessLock { _file: None });
    };
    loop {
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        match file.try_lock() {
            Ok(()) => return Ok(CrossProcessLock { _file: Some(file) }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if timed_out() {
                    return Err(LoadError::TimedOut {
                        timeout_ms,
                        waited_for_peer: true,
                    });
                }
                std::thread::sleep(POLL_SLICE);
            }
            Err(std::fs::TryLockError::Error(_)) => {
                // Advisory locking unavailable on this filesystem; do not block loading.
                return Ok(CrossProcessLock { _file: None });
            }
        }
    }
}

/// How the loader process is isolated for cleanup.
pub enum Isolation<'a> {
    /// Foreground loader: runs in its own detached session (`setsid`), so every descendant in
    /// that session can be discovered and stopped even after the leader is reaped.
    #[cfg(feature = "native")]
    OwnSession,
    /// Supervised job loader: runs in its own process group (or Job Object on Windows) inside
    /// the supervisor's session (`supervisor_pid`), notifying `on_spawn` with the loader identity
    /// and optional Job Object name so external `terminate` calls can signal it immediately.
    InSupervisorSession {
        job_id: &'a str,
        supervisor_pid: u32,
        on_spawn: &'a mut dyn FnMut(u32, Option<String>),
    },
}

/// Inputs for one low-level `direnv exec` environment capture.
pub struct CaptureSpec<'a> {
    pub program: &'a OsStr,
    pub cwd: &'a Path,
    pub remove_env: &'a [OsString],
    pub set_env: &'a [(OsString, OsString)],
    pub timeout_ms: u64,
    pub timed_out: &'a dyn Fn() -> bool,
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Run `direnv exec <cwd> bash --posix -c <capture>` and return the resulting environment delta.
///
/// On timeout, cancellation, non-zero exit, or incomplete capture, stops and cleans up the entire
/// loader process tree (including descendants that outlived the leader or kept stdout open) before
/// returning.
#[allow(clippy::too_many_lines)]
pub fn run_capture(
    spec: &CaptureSpec<'_>,
    mut isolation: Isolation<'_>,
) -> Result<LoadedEnv, LoadError> {
    let mut base_env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for name in spec.remove_env {
        base_env.remove(name);
    }
    for (name, value) in spec.set_env {
        base_env.insert(name.clone(), value.clone());
    }

    let seq = CAPTURE_MARKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let start_marker = format!("__BCODE_DIRENV_ENV_BEGIN_{pid}_{seq}__");
    let end_marker = format!("__BCODE_DIRENV_ENV_END_{pid}_{seq}__");

    let mut command = Command::new(spec.program);
    command
        .arg("exec")
        .arg(spec.cwd)
        .arg("bash")
        .args(["--posix", "-c", ENV_CAPTURE_SCRIPT, "_"])
        .arg(&start_marker)
        .arg(&end_marker)
        .current_dir(spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Never expose arbitrary `.envrc` stderr at the public tool-error boundary, and avoid
        // pipe backpressure on noisy builds.
        .stderr(Stdio::null());
    for name in spec.remove_env {
        command.env_remove(name);
    }
    for (name, value) in spec.set_env {
        command.env(name, value);
    }

    let (mut child, group, session_leader, exclude_pid) = match &mut isolation {
        #[cfg(feature = "native")]
        Isolation::OwnSession => {
            let child = spawn_session_retrying_busy(&mut command).map_err(LoadError::Spawn)?;
            let leader = child.id();
            (child, None, leader, None)
        }
        Isolation::InSupervisorSession {
            job_id,
            supervisor_pid,
            on_spawn,
        } => {
            let (child, group) =
                spawn_in_group_retrying_busy(command, job_id).map_err(LoadError::Spawn)?;
            on_spawn(child.id(), group.job_object_name());
            (child, Some(group), *supervisor_pid, Some(*supervisor_pid))
        }
    };
    let loader_pid = child.id();

    let stdout = child.stdout.take();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(stdout) = stdout {
            let limit = u64::try_from(MAX_ENV_CAPTURE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
            let _ = stdout.take(limit).read_to_end(&mut bytes);
        }
        let _ = sender.send(bytes);
    });

    let mut strays = Strays::default();
    let stop_running = |child: &mut Child, strays: &mut Strays| {
        stop_active_loader(
            child,
            group.as_ref(),
            loader_pid,
            session_leader,
            exclude_pid,
            strays,
        );
    };
    let stop_after_exit = |strays: &mut Strays| {
        stop_loader_survivors(
            group.as_ref(),
            loader_pid,
            session_leader,
            exclude_pid,
            strays,
        );
    };

    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => loop {
                if (spec.cancelled)() {
                    stop_after_exit(&mut strays);
                    return Err(LoadError::Cancelled);
                }
                if (spec.timed_out)() {
                    stop_after_exit(&mut strays);
                    return Err(LoadError::TimedOut {
                        timeout_ms: spec.timeout_ms,
                        waited_for_peer: false,
                    });
                }
                match receiver.recv_timeout(POLL_SLICE) {
                    Ok(bytes) => {
                        match parse_captured_env(
                            &bytes,
                            start_marker.as_bytes(),
                            end_marker.as_bytes(),
                        ) {
                            Ok(captured) => return Ok(diff_env(&base_env, &captured)),
                            Err(error) => {
                                stop_after_exit(&mut strays);
                                return Err(error);
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        stop_after_exit(&mut strays);
                        return Err(LoadError::IncompleteCapture);
                    }
                }
            },
            Ok(Some(status)) => {
                stop_after_exit(&mut strays);
                return Err(LoadError::Exit(status));
            }
            Ok(None) if (spec.cancelled)() => {
                stop_running(&mut child, &mut strays);
                return Err(LoadError::Cancelled);
            }
            Ok(None) if (spec.timed_out)() => {
                stop_running(&mut child, &mut strays);
                return Err(LoadError::TimedOut {
                    timeout_ms: spec.timeout_ms,
                    waited_for_peer: false,
                });
            }
            Ok(None) => {
                std::thread::sleep(POLL_SLICE);
            }
            Err(error) => {
                stop_running(&mut child, &mut strays);
                return Err(LoadError::Wait(error));
            }
        }
    }
}

#[cfg(feature = "native")]
fn spawn_session_retrying_busy(command: &mut Command) -> io::Result<Child> {
    for attempt in 0..5 {
        match spawn_in_own_session(command) {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 4 => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
    unreachable!("loop returns on final attempt")
}

#[cfg(all(feature = "native", unix))]
fn spawn_in_own_session(command: &mut Command) -> io::Result<Child> {
    platform::spawn_detached(command)
}

#[cfg(all(feature = "native", not(unix)))]
fn spawn_in_own_session(command: &mut Command) -> io::Result<Child> {
    command.spawn()
}

fn spawn_in_group_retrying_busy(
    command: Command,
    #[cfg_attr(unix, allow(unused_variables))] job_id: &str,
) -> io::Result<(Child, platform::Group)> {
    // Note: `spawn_in_group` consumes `command`; only build/retry via `Command::spawn` on Unix
    // where `process_group(0)` can be configured in place if needed. For simplicity on Unix
    // `spawn_in_group` takes ownership, so we clone nothing and call `spawn_in_group` directly
    // unless ETXTBSY occurs via a thin retry wrapper.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let mut command = command;
        command.process_group(0);
        for attempt in 0..5 {
            match command.spawn() {
                Ok(child) => {
                    let group = platform::group_of(child.id())?;
                    return Ok((child, group));
                }
                Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 4 => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("loop returns on final attempt")
    }
    #[cfg(not(unix))]
    {
        platform::spawn_in_group(command, job_id)
    }
}

fn signal_group(group: Option<&platform::Group>, loader_pid: u32, stop: Stop) {
    if let Some(group) = group {
        group.stop(stop);
    } else {
        #[cfg(unix)]
        if let Ok(pgid) = i32::try_from(loader_pid) {
            let signal = match stop {
                Stop::Terminate => libc::SIGTERM,
                Stop::Kill => libc::SIGKILL,
            };
            // SAFETY: `kill` takes plain integers and targets only this loader's process group.
            unsafe {
                libc::kill(-pgid, signal);
            }
        }
        #[cfg(not(unix))]
        let _ = (loader_pid, stop);
    }
}

fn wait_for_strays_gone(strays: &Strays, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !strays.remaining().is_empty() && Instant::now() < deadline {
        std::thread::sleep(POLL_SLICE);
    }
}

/// Stop an active loader process, its process group, and every process in its session/tree.
fn stop_active_loader(
    child: &mut Child,
    group: Option<&platform::Group>,
    loader_pid: u32,
    session_leader: u32,
    exclude_pid: Option<u32>,
    strays: &mut Strays,
) {
    strays.note_session_tree(loader_pid, session_leader, exclude_pid, true);
    signal_group(group, loader_pid, Stop::Terminate);
    strays.stop(Stop::Terminate);

    let grace = Instant::now() + STOP_GRACE;
    let mut leader_exited = false;
    while Instant::now() < grace {
        if matches!(child.try_wait(), Ok(Some(_))) {
            leader_exited = true;
            break;
        }
        std::thread::sleep(POLL_SLICE);
    }

    strays.note_session_tree(loader_pid, session_leader, exclude_pid, !leader_exited);
    if !leader_exited {
        signal_group(group, loader_pid, Stop::Kill);
        strays.stop(Stop::Kill);
        let _ = child.kill();
        let _ = child.wait();
    } else if !strays.remaining().is_empty() {
        // Give surviving descendants any remainder of grace, then force kill them.
        while Instant::now() < grace && !strays.remaining().is_empty() {
            std::thread::sleep(POLL_SLICE);
        }
        strays.note_session_tree(loader_pid, session_leader, exclude_pid, false);
        if let Some(group) = group {
            group.stop(Stop::Kill);
        }
        strays.stop(Stop::Kill);
    }
    wait_for_strays_gone(strays, STOP_KILL_WAIT);
}

/// Stop any surviving descendants after the loader leader has already exited and been reaped.
fn stop_loader_survivors(
    group: Option<&platform::Group>,
    loader_pid: u32,
    session_leader: u32,
    exclude_pid: Option<u32>,
    strays: &mut Strays,
) {
    let separate_group = group.is_some();
    strays.note_session_tree(loader_pid, session_leader, exclude_pid, separate_group);
    if strays.remaining().is_empty() {
        if let Some(group) = group {
            group.stop(Stop::Kill);
        }
        return;
    }
    if let Some(group) = group {
        group.stop(Stop::Terminate);
    }
    strays.stop(Stop::Terminate);
    let grace = Instant::now() + STOP_GRACE;
    while Instant::now() < grace && !strays.remaining().is_empty() {
        std::thread::sleep(POLL_SLICE);
    }
    strays.note_session_tree(loader_pid, session_leader, exclude_pid, separate_group);
    if let Some(group) = group {
        group.stop(Stop::Kill);
    }
    strays.stop(Stop::Kill);
    wait_for_strays_gone(strays, STOP_KILL_WAIT);
}

fn parse_captured_env(
    bytes: &[u8],
    start_marker: &[u8],
    end_marker: &[u8],
) -> Result<BTreeMap<OsString, OsString>, LoadError> {
    if bytes.len() > MAX_ENV_CAPTURE_BYTES {
        return Err(LoadError::IncompleteCapture);
    }
    let mut start_delim = Vec::with_capacity(start_marker.len() + 2);
    start_delim.push(0);
    start_delim.extend_from_slice(start_marker);
    start_delim.push(0);

    let start_pos = bytes
        .windows(start_delim.len())
        .position(|window| window == start_delim.as_slice())
        .ok_or(LoadError::IncompleteCapture)?;
    let rest = &bytes[start_pos + start_delim.len()..];

    let mut captured = BTreeMap::new();
    let mut saw_end = false;
    for entry in rest.split(|byte| *byte == 0) {
        if entry == end_marker {
            saw_end = true;
            break;
        }
        if let Some(eq) = entry.iter().position(|byte| *byte == b'=') {
            let key = &entry[..eq];
            let value = &entry[eq + 1..];
            if !key.is_empty() {
                captured.insert(bytes_to_os_string(key), bytes_to_os_string(value));
            }
        }
    }
    if !saw_end {
        return Err(LoadError::IncompleteCapture);
    }
    Ok(captured)
}

#[cfg(unix)]
fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt as _;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
}

fn is_shell_internal_var(key: &OsStr) -> bool {
    matches!(
        key.to_str(),
        Some("_" | "SHLVL" | "PWD" | "OLDPWD" | "SHELLOPTS" | "BASHOPTS" | "__bcode_env_k")
    )
}

fn is_valid_bash_ident(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn diff_env(
    base_env: &BTreeMap<OsString, OsString>,
    captured: &BTreeMap<OsString, OsString>,
) -> LoadedEnv {
    let mut set_env = Vec::new();
    for (key, value) in captured {
        if is_shell_internal_var(key) {
            continue;
        }
        if base_env.get(key) != Some(value) {
            set_env.push((key.clone(), value.clone()));
        }
    }
    let mut remove_env = Vec::new();
    for key in base_env.keys() {
        if is_shell_internal_var(key) || !is_valid_bash_ident(key) {
            continue;
        }
        if !captured.contains_key(key) {
            remove_env.push(key.clone());
        }
    }
    LoadedEnv {
        remove_env,
        set_env,
    }
}
