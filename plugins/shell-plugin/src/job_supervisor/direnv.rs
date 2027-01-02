//! Low-level `direnv` environment capture and cross-process serialization shared by foreground
//! shell execution and the detached background job supervisor.
//!
//! Runs `direnv exec <cwd> bash --posix -c <capture>` so:
//! * non-interactive Bash startup hooks (`$BASH_ENV`) and interactive hooks (`$ENV`) do not run
//!   during capture (they stay intact in the captured environment and run once in the command);
//! * the captured delta is applied only to the target command, never to the host or supervisor;
//! * cross-process advisory file locks (`File::try_lock`) in a private per-user directory prevent
//!   concurrent loads of the same canonical `.envrc` across foreground calls, background
//!   supervisors, and separate daemons, failing closed if serialization cannot be established;
//! * on Unix the loader child stays unreaped (`waitid(..., WNOWAIT)`) until capture and survivor
//!   cleanup complete so its PID, process group, and session cannot be recycled mid-cleanup;
//! * on Windows both foreground and supervised loaders run inside a Job Object so cleanup stops
//!   the leader and all descendants.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{ProcessIdentity, Stop, Strays, platform};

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
///
/// Fails closed (non-zero exit without emitting the end marker) if `compgen -e` is unavailable or
/// fails, or if any output write fails; an empty `compgen -e` result (status 1) is accepted only
/// when `export -p` confirms there are genuinely no exported variables.
const ENV_CAPTURE_SCRIPT: &str = concat!(
    "set -o pipefail; ",
    "{ compgen -e || { __bcode_env_rc=$?; ",
    "__bcode_env_exp=$(export -p) && [ \"$__bcode_env_rc\" -eq 1 ] && [ -z \"$__bcode_env_exp\" ] ",
    "|| exit \"$__bcode_env_rc\"; }; } | { ",
    "printf '\\0%s\\0' \"$1\" || exit $?; ",
    "while IFS= read -r __bcode_env_k; do ",
    "if [ -n \"$__bcode_env_k\" ] && [ -n \"${!__bcode_env_k+x}\" ]; then ",
    "printf '%s=%s\\0' \"$__bcode_env_k\" \"${!__bcode_env_k}\" || exit $?; ",
    "fi; done; ",
    "} || exit $?; ",
    "printf '%s\\0' \"$2\" || exit $?"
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
    /// Cross-process serialization lock could not be established safely.
    Lock(String),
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
            Self::Lock(reason) => format!(
                "direnv could not acquire the serialization lock for {target_display} ({reason}); the command did not start. Pass `env_mode: \"inherit\"` on this call to run without direnv."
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
    _file: File,
}

fn is_valid_lock_id(lock_id: &str) -> bool {
    !lock_id.is_empty()
        && lock_id.len() <= 128
        && lock_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Private per-user directory for cross-process `direnv` load locks.
#[must_use]
pub fn default_lock_dir() -> PathBuf {
    let absolute_env = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    #[cfg(unix)]
    {
        if let Some(runtime) = absolute_env("XDG_RUNTIME_DIR") {
            return runtime.join("bcode").join("direnv-locks");
        }
        if let Some(cache) = absolute_env("XDG_CACHE_HOME") {
            return cache.join("bcode").join("direnv-locks");
        }
        if let Some(home) = absolute_env("HOME") {
            return home.join(".cache").join("bcode").join("direnv-locks");
        }
        // SAFETY: `geteuid` is always safe and returns the caller's effective user id.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("bcode-direnv-locks-{uid}"))
    }
    #[cfg(windows)]
    {
        if let Some(local) = absolute_env("LOCALAPPDATA") {
            return local.join("bcode").join("direnv-locks");
        }
        std::env::temp_dir().join("bcode-direnv-locks")
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = absolute_env;
        std::env::temp_dir().join("bcode-direnv-locks")
    }
}

fn ensure_private_lock_dir(dir: &Path) -> Result<(), LoadError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
        // Ensure parent components exist, then create the leaf with mode 0700.
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                LoadError::Lock(format!(
                    "cannot create lock parent directory (kind={:?})",
                    error.kind()
                ))
            })?;
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(LoadError::Lock(format!(
                    "cannot create lock directory (kind={:?})",
                    error.kind()
                )));
            }
        }
        let meta = std::fs::symlink_metadata(dir).map_err(|error| {
            LoadError::Lock(format!(
                "cannot inspect lock directory (kind={:?})",
                error.kind()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(LoadError::Lock(
                "lock directory path is not a real directory".to_owned(),
            ));
        }
        // SAFETY: `geteuid` is always safe and returns the caller's effective user id.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(LoadError::Lock(
                "lock directory is not owned by the current user".to_owned(),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(|error| {
            LoadError::Lock(format!(
                "cannot create lock directory (kind={:?})",
                error.kind()
            ))
        })
    }
}

fn open_private_lock_file(path: &Path) -> Result<File, LoadError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path).map_err(|error| {
            LoadError::Lock(format!("cannot open lock file (kind={:?})", error.kind()))
        })?;
        let meta = file.metadata().map_err(|error| {
            LoadError::Lock(format!(
                "cannot inspect lock file (kind={:?})",
                error.kind()
            ))
        })?;
        if !meta.is_file() {
            return Err(LoadError::Lock(
                "lock path is not a regular file".to_owned(),
            ));
        }
        // SAFETY: `geteuid` is always safe and returns the caller's effective user id.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(LoadError::Lock(
                "lock file is not owned by the current user".to_owned(),
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        options.open(path).map_err(|error| {
            LoadError::Lock(format!("cannot open lock file (kind={:?})", error.kind()))
        })
    }
}

/// Acquire a cross-process advisory exclusive lock for `lock_id` in the private per-user lock
/// directory, failing closed if the lock cannot be established safely.
pub fn acquire_cross_process_lock(
    lock_id: &str,
    timeout_ms: u64,
    timed_out: &dyn Fn() -> bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<CrossProcessLock, LoadError> {
    let dir = default_lock_dir();
    acquire_cross_process_lock_in(&dir, lock_id, timeout_ms, timed_out, cancelled)
}

/// [`acquire_cross_process_lock`] using an explicit lock directory (used by tests to verify
/// failure handling and contention deterministically).
pub fn acquire_cross_process_lock_in(
    dir: &Path,
    lock_id: &str,
    timeout_ms: u64,
    timed_out: &dyn Fn() -> bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<CrossProcessLock, LoadError> {
    if !is_valid_lock_id(lock_id) {
        return Err(LoadError::Lock("invalid lock identifier".to_owned()));
    }
    ensure_private_lock_dir(dir)?;
    let path = dir.join(format!("{lock_id}.lock"));
    let file = open_private_lock_file(&path)?;
    let mut waited = false;
    loop {
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        if timed_out() {
            return Err(LoadError::TimedOut {
                timeout_ms,
                waited_for_peer: waited,
            });
        }
        match file.try_lock() {
            Ok(()) => {
                if cancelled() {
                    return Err(LoadError::Cancelled);
                }
                if timed_out() {
                    return Err(LoadError::TimedOut {
                        timeout_ms,
                        waited_for_peer: waited,
                    });
                }
                return Ok(CrossProcessLock { _file: file });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                waited = true;
                if timed_out() {
                    return Err(LoadError::TimedOut {
                        timeout_ms,
                        waited_for_peer: true,
                    });
                }
                std::thread::sleep(POLL_SLICE);
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(LoadError::Lock(format!(
                    "advisory lock failed (kind={:?})",
                    error.kind()
                )));
            }
        }
    }
}

/// How the loader process is isolated for cleanup.
pub enum Isolation<'a> {
    /// Foreground loader: on Unix runs in its own detached session (`setsid`) and process group;
    /// on Windows runs in its own Job Object so cleanup stops the leader and all descendants.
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
/// On Unix, the loader child stays unreaped (`waitid(..., WNOWAIT)`) until both stdout capture
/// and any required survivor cleanup finish, preventing PID, PGID, and SID recycling during
/// cleanup. On Windows, the loader and its descendants are confined to a Job Object terminated
/// on every failure/timeout/cancellation path.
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

    if (spec.cancelled)() {
        return Err(LoadError::Cancelled);
    }
    if (spec.timed_out)() {
        return Err(LoadError::TimedOut {
            timeout_ms: spec.timeout_ms,
            waited_for_peer: false,
        });
    }

    let (mut child, group, session_leader, exclude_pid) = match &mut isolation {
        #[cfg(feature = "native")]
        Isolation::OwnSession => {
            let fg_id = format!("direnv-load-{pid}-{seq}");
            let (child, group) = spawn_foreground_retrying_busy(command, &fg_id, spec)?;
            let leader = child.id();
            (child, group, Some(leader), None)
        }
        Isolation::InSupervisorSession {
            job_id,
            supervisor_pid,
            on_spawn,
        } => {
            let (child, group) = spawn_in_group_retrying_busy(command, job_id, spec)?;
            on_spawn(child.id(), group.job_object_name());
            (child, group, Some(*supervisor_pid), Some(*supervisor_pid))
        }
    };
    let loader_identity = ProcessIdentity::of(child.id());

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
    let mut leader_exited_success: Option<bool> = None;

    let stop_and_reap = |child: &mut Child, strays: &mut Strays| -> io::Result<ExitStatus> {
        stop_unreaped_loader(
            child,
            &group,
            loader_identity,
            session_leader,
            exclude_pid,
            strays,
        )
    };

    loop {
        // Check stdout EOF first while `child` is still unreaped (so PID/PGID/SID stay pinned).
        match receiver.try_recv() {
            Ok(bytes) => {
                match parse_captured_env(&bytes, start_marker.as_bytes(), end_marker.as_bytes()) {
                    Ok(captured) => {
                        let status = wait_for_reap_bounded(
                            &mut child,
                            &group,
                            loader_identity,
                            session_leader,
                            exclude_pid,
                            &mut strays,
                            spec,
                        )?;
                        if status.success() {
                            return Ok(diff_env(&base_env, &captured));
                        }
                        return Err(LoadError::Exit(status));
                    }
                    Err(parse_err) => {
                        let status =
                            stop_and_reap(&mut child, &mut strays).map_err(LoadError::Wait)?;
                        if !status.success() {
                            return Err(LoadError::Exit(status));
                        }
                        return Err(parse_err);
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let status = stop_and_reap(&mut child, &mut strays).map_err(LoadError::Wait)?;
                if !status.success() {
                    return Err(LoadError::Exit(status));
                }
                return Err(LoadError::IncompleteCapture);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }

        if (spec.cancelled)() {
            let _ = stop_and_reap(&mut child, &mut strays);
            return Err(LoadError::Cancelled);
        }
        if (spec.timed_out)() {
            let _ = stop_and_reap(&mut child, &mut strays);
            return Err(LoadError::TimedOut {
                timeout_ms: spec.timeout_ms,
                waited_for_peer: false,
            });
        }

        // Non-reaping exit check on Unix (`WNOWAIT`): if the leader exited non-zero or by signal,
        // stop all survivors immediately while `child` is still unreaped (pinning PID/PGID/SID).
        if leader_exited_success.is_none() {
            match peek_leader_exit(&mut child) {
                Ok(Some(false)) => {
                    let status = stop_and_reap(&mut child, &mut strays).map_err(LoadError::Wait)?;
                    return Err(LoadError::Exit(status));
                }
                Ok(Some(true)) => {
                    leader_exited_success = Some(true);
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = stop_and_reap(&mut child, &mut strays);
                    return Err(LoadError::Wait(error));
                }
            }
        }

        std::thread::sleep(POLL_SLICE);
    }
}

/// Wait for `child` to exit and be reaped after stdout already reached EOF with valid markers.
fn wait_for_reap_bounded(
    child: &mut Child,
    group: &platform::Group,
    loader_identity: ProcessIdentity,
    session_leader: Option<u32>,
    exclude_pid: Option<u32>,
    strays: &mut Strays,
    spec: &CaptureSpec<'_>,
) -> Result<ExitStatus, LoadError> {
    loop {
        if (spec.cancelled)() {
            let _ = stop_unreaped_loader(
                child,
                group,
                loader_identity,
                session_leader,
                exclude_pid,
                strays,
            );
            return Err(LoadError::Cancelled);
        }
        if (spec.timed_out)() {
            let _ = stop_unreaped_loader(
                child,
                group,
                loader_identity,
                session_leader,
                exclude_pid,
                strays,
            );
            return Err(LoadError::TimedOut {
                timeout_ms: spec.timeout_ms,
                waited_for_peer: false,
            });
        }
        match peek_leader_exit(child) {
            Ok(Some(true)) => return child.wait().map_err(LoadError::Wait),
            Ok(Some(false)) => {
                return stop_unreaped_loader(
                    child,
                    group,
                    loader_identity,
                    session_leader,
                    exclude_pid,
                    strays,
                )
                .map_err(LoadError::Wait);
            }
            Ok(None) => std::thread::sleep(POLL_SLICE),
            Err(error) => {
                let _ = stop_unreaped_loader(
                    child,
                    group,
                    loader_identity,
                    session_leader,
                    exclude_pid,
                    strays,
                );
                return Err(LoadError::Wait(error));
            }
        }
    }
}

#[cfg(unix)]
#[allow(clippy::needless_pass_by_ref_mut)] // Signature matches non-Unix `child.try_wait()`.
fn peek_leader_exit(child: &mut Child) -> io::Result<Option<bool>> {
    platform::peek_exited_success(child.id())
}

#[cfg(not(unix))]
fn peek_leader_exit(child: &mut Child) -> io::Result<Option<bool>> {
    // On Windows the Job Object handle (`Group`) owns the entire process tree independently of
    // PIDs, so non-reaping `waitid` is not needed; `try_wait` checks exit without losing Job
    // Object ownership.
    Ok(child.try_wait()?.map(|status| status.success()))
}

#[cfg(unix)]
fn spawn_retrying_busy_with<T>(
    timeout_ms: u64,
    timed_out: &dyn Fn() -> bool,
    cancelled: &dyn Fn() -> bool,
    mut spawn_once: impl FnMut() -> io::Result<T>,
) -> Result<T, LoadError> {
    for attempt in 0..5 {
        if cancelled() {
            return Err(LoadError::Cancelled);
        }
        if timed_out() {
            return Err(LoadError::TimedOut {
                timeout_ms,
                waited_for_peer: false,
            });
        }
        match spawn_once() {
            Ok(spawned) => return Ok(spawned),
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 4 => {
                if cancelled() {
                    return Err(LoadError::Cancelled);
                }
                if timed_out() {
                    return Err(LoadError::TimedOut {
                        timeout_ms,
                        waited_for_peer: false,
                    });
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(LoadError::Spawn(error)),
        }
    }
    unreachable!("loop returns on final attempt")
}

#[cfg(all(feature = "native", unix))]
fn spawn_foreground_retrying_busy(
    mut command: Command,
    _job_id: &str,
    spec: &CaptureSpec<'_>,
) -> Result<(Child, platform::Group), LoadError> {
    // Configure `setsid` once before retrying so transient `ETXTBSY` retries never stack
    // duplicate `pre_exec` callbacks (a second `setsid` in the child would fail with `EPERM`).
    platform::configure_detached(&mut command);
    spawn_retrying_busy_with(spec.timeout_ms, spec.timed_out, spec.cancelled, || {
        let child = command.spawn()?;
        let group = platform::group_of(child.id())?;
        Ok((child, group))
    })
}

#[cfg(all(feature = "native", not(unix)))]
fn spawn_foreground_retrying_busy(
    command: Command,
    job_id: &str,
    spec: &CaptureSpec<'_>,
) -> Result<(Child, platform::Group), LoadError> {
    if (spec.cancelled)() {
        return Err(LoadError::Cancelled);
    }
    if (spec.timed_out)() {
        return Err(LoadError::TimedOut {
            timeout_ms: spec.timeout_ms,
            waited_for_peer: false,
        });
    }
    platform::spawn_in_group(command, job_id).map_err(LoadError::Spawn)
}

fn spawn_in_group_retrying_busy(
    command: Command,
    #[cfg_attr(unix, allow(unused_variables))] job_id: &str,
    spec: &CaptureSpec<'_>,
) -> Result<(Child, platform::Group), LoadError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let mut command = command;
        command.process_group(0);
        spawn_retrying_busy_with(spec.timeout_ms, spec.timed_out, spec.cancelled, || {
            let child = command.spawn()?;
            let group = platform::group_of(child.id())?;
            Ok((child, group))
        })
    }
    #[cfg(not(unix))]
    {
        if (spec.cancelled)() {
            return Err(LoadError::Cancelled);
        }
        if (spec.timed_out)() {
            return Err(LoadError::TimedOut {
                timeout_ms: spec.timeout_ms,
                waited_for_peer: false,
            });
        }
        platform::spawn_in_group(command, job_id).map_err(LoadError::Spawn)
    }
}

/// Stop an unreaped loader process (alive or zombie), its process group/Job Object, and every
/// verified process in its session/tree, then reap `child` only after all survivors have been
/// stopped so PID/PGID/SID remain pinned throughout cleanup.
fn stop_unreaped_loader(
    child: &mut Child,
    group: &platform::Group,
    loader_identity: ProcessIdentity,
    session_leader: Option<u32>,
    exclude_pid: Option<u32>,
    strays: &mut Strays,
) -> io::Result<ExitStatus> {
    strays.note_verified_session_tree(Some(loader_identity), session_leader, exclude_pid, true);
    group.stop(Stop::Terminate);
    strays.stop(Stop::Terminate);

    let grace = Instant::now() + STOP_GRACE;
    while Instant::now() < grace {
        let leader_done = matches!(peek_leader_exit(child), Ok(Some(_)));
        if leader_done && strays.remaining().is_empty() {
            break;
        }
        std::thread::sleep(POLL_SLICE);
    }

    // Re-scan while `child` is STILL unreaped (pinning `session_leader` / `group`).
    strays.note_verified_session_tree(Some(loader_identity), session_leader, exclude_pid, true);
    let still_running =
        !matches!(peek_leader_exit(child), Ok(Some(_))) || !strays.remaining().is_empty();
    if still_running {
        group.stop(Stop::Kill);
        strays.stop(Stop::Kill);
        let _ = child.kill();
        let kill_deadline = Instant::now() + STOP_KILL_WAIT;
        loop {
            strays.note_verified_session_tree(
                Some(loader_identity),
                session_leader,
                exclude_pid,
                true,
            );
            if strays.remaining().is_empty() || Instant::now() >= kill_deadline {
                break;
            }
            group.stop(Stop::Kill);
            strays.stop(Stop::Kill);
            std::thread::sleep(POLL_SLICE);
        }
    } else if cfg!(windows) {
        // Ensure Windows Job Object has no lingering processes.
        group.stop(Stop::Kill);
    }
    child.wait()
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn spawn_retry_succeeds_after_transient_busy() {
        let attempts = AtomicUsize::new(0);
        let value = spawn_retrying_busy_with(5_000, &|| false, &|| false, || {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Err(io::Error::from(io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(n)
            }
        })
        .unwrap();
        assert_eq!(value, 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn spawn_retry_stops_when_deadline_expires_after_busy() {
        let attempts = AtomicUsize::new(0);
        let expired = AtomicBool::new(false);
        let err =
            spawn_retrying_busy_with(50, &|| expired.load(Ordering::SeqCst), &|| false, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                expired.store(true, Ordering::SeqCst);
                Err::<(), _>(io::Error::from(io::ErrorKind::ExecutableFileBusy))
            })
            .unwrap_err();
        assert!(matches!(
            err,
            LoadError::TimedOut {
                timeout_ms: 50,
                waited_for_peer: false
            }
        ));
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "expired retry must not attempt a second spawn"
        );
    }

    #[test]
    fn spawn_retry_stops_when_cancelled_after_busy() {
        let attempts = AtomicUsize::new(0);
        let cancelled = AtomicBool::new(false);
        let err = spawn_retrying_busy_with(
            5_000,
            &|| false,
            &|| cancelled.load(Ordering::SeqCst),
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                cancelled.store(true, Ordering::SeqCst);
                Err::<(), _>(io::Error::from(io::ErrorKind::ExecutableFileBusy))
            },
        )
        .unwrap_err();
        assert!(matches!(err, LoadError::Cancelled));
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "cancelled retry must not attempt a second spawn"
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn foreground_spawn_retry_after_real_etxtbsy_does_not_stack_setsid() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("busy-script.sh");
        let mut writer = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&script)
            .unwrap();
        writer.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        writer.flush().unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut command = Command::new(&script);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        platform::configure_detached(&mut command);

        // Attempt 1 hits real kernel ETXTBSY while `writer` holds the file open for writing;
        // dropping `writer` and retrying on the same `Command` must succeed without `EPERM`.
        let mut attempts = 0usize;
        let mut held_writer = Some(writer);
        let (mut child, _group) = spawn_retrying_busy_with(5_000, &|| false, &|| false, || {
            attempts += 1;
            let result = command.spawn().and_then(|child| {
                let group = platform::group_of(child.id())?;
                Ok((child, group))
            });
            if attempts == 1 {
                drop(held_writer.take());
            }
            result
        })
        .unwrap();
        assert_eq!(attempts, 2, "expected ETXTBSY on attempt 1 then retry");
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "foreground spawn retry after ETXTBSY must succeed without EPERM: {status}"
        );

        // Also exercise `spawn_foreground_retrying_busy` directly.
        let mut direct = Command::new(&script);
        direct
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let spec = CaptureSpec {
            program: script.as_os_str(),
            cwd: dir.path(),
            remove_env: &[],
            set_env: &[],
            timeout_ms: 5_000,
            timed_out: &|| false,
            cancelled: &|| false,
        };
        let (mut child, _group) =
            spawn_foreground_retrying_busy(direct, "busy-direct", &spec).unwrap();
        assert!(child.wait().unwrap().success());
    }
}
