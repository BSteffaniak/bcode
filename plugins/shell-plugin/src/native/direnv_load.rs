//! Separate, serialized `direnv` environment loading with its own time limit.
//!
//! Loading a project's `.envrc` (for example one backed by a Nix flake) can take far longer than a
//! single shell command's `timeout_ms`, and concurrent commands in a fresh worktree can otherwise
//! race on `direnv` / `nix-direnv` caches. This module runs `direnv exec` solely to capture the
//! resulting environment delta before the command itself starts:
//!
//! * loading is bounded by `[tools.shell.env] load_timeout_ms`, separate from the command's limit;
//! * loads targeting the same `.envrc` (or directory) are serialized so concurrent calls do not
//!   load against each other;
//! * timeout, cancellation, or `direnv` failure stops the loader process group and reports clearly
//!   that `direnv` failed before the command started.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::ServiceCancellation;

use crate::wait_clock::WaitClock;

/// Maximum bytes read from the environment-capture stdout stream.
const MAX_ENV_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
/// How often waits poll for exit, lock release, cancellation, or deadline.
const POLL_SLICE: Duration = Duration::from_millis(10);
/// Grace period between `SIGTERM` and `SIGKILL` when stopping a timed-out or cancelled loader.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_millis(200);

/// Bash-builtin-only script that prints every set exported variable between NUL-framed markers.
const ENV_CAPTURE_SCRIPT: &str = concat!(
    "printf '\\0%s\\0' \"$1\"; ",
    "(compgen -e || true) | while IFS= read -r __bcode_env_k; do ",
    "if [ -n \"$__bcode_env_k\" ] && [ -n \"${!__bcode_env_k+x}\" ]; then ",
    "printf '%s=%s\\0' \"$__bcode_env_k\" \"${!__bcode_env_k}\"; ",
    "fi; done; ",
    "printf '%s\\0' \"$2\""
);

static CAPTURE_MARKER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Inputs for one `direnv` environment load.
pub struct LoadRequest<'a> {
    /// Executable to run (`"direnv"` in production; a stand-in path in tests).
    pub program: &'a OsStr,
    /// Working directory passed to `direnv exec`.
    pub cwd: &'a Path,
    /// Canonical serialization key (typically the canonical `.envrc` path).
    pub lock_key: PathBuf,
    /// Variables removed from the baseline environment before running `direnv`.
    pub remove_env: &'a [OsString],
    /// Variables set on the baseline environment before running `direnv`.
    pub set_env: &'a [(OsString, OsString)],
    /// Maximum duration allowed for waiting on peer loads and running `direnv`.
    pub timeout: Duration,
    /// Invocation cancellation handle.
    pub cancellation: &'a ServiceCancellation,
    /// Clock judging `timeout`.
    pub clock: &'a WaitClock,
}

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
    /// The invocation was cancelled while loading `direnv`.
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

struct LoadSlot {
    busy: Mutex<bool>,
    ready: Condvar,
}

struct LoadSlotEntry {
    slot: Arc<LoadSlot>,
    users: usize,
}

static LOAD_SLOTS: LazyLock<Mutex<BTreeMap<PathBuf, LoadSlotEntry>>> =
    LazyLock::new(Mutex::default);

struct SlotUserGuard {
    key: PathBuf,
    slot: Arc<LoadSlot>,
}

impl Drop for SlotUserGuard {
    fn drop(&mut self) {
        let mut table = LOAD_SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = table.get_mut(&self.key) {
            entry.users = entry.users.saturating_sub(1);
            if entry.users == 0 {
                table.remove(&self.key);
            }
        }
    }
}

struct LoadGateGuard {
    user: SlotUserGuard,
}

impl Drop for LoadGateGuard {
    fn drop(&mut self) {
        let mut busy = self
            .user
            .slot
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *busy = false;
        self.user.slot.ready.notify_all();
        drop(busy);
    }
}

fn acquire_load_gate(
    key: PathBuf,
    deadline: Instant,
    timeout_ms: u64,
    cancellation: &ServiceCancellation,
    clock: &WaitClock,
) -> Result<LoadGateGuard, LoadError> {
    let slot = {
        let mut table = LOAD_SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = table.entry(key.clone()).or_insert_with(|| LoadSlotEntry {
            slot: Arc::new(LoadSlot {
                busy: Mutex::new(false),
                ready: Condvar::new(),
            }),
            users: 0,
        });
        entry.users += 1;
        let slot = Arc::clone(&entry.slot);
        drop(table);
        slot
    };
    let user = SlotUserGuard { key, slot };
    let mut busy = user
        .slot
        .busy
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while *busy {
        if cancellation.is_cancelled() {
            return Err(LoadError::Cancelled);
        }
        if clock.now() >= deadline {
            return Err(LoadError::TimedOut {
                timeout_ms,
                waited_for_peer: true,
            });
        }
        let (guard, _) = user
            .slot
            .ready
            .wait_timeout(busy, POLL_SLICE)
            .unwrap_or_else(PoisonError::into_inner);
        busy = guard;
    }
    if cancellation.is_cancelled() {
        return Err(LoadError::Cancelled);
    }
    if clock.now() >= deadline {
        return Err(LoadError::TimedOut {
            timeout_ms,
            waited_for_peer: false,
        });
    }
    *busy = true;
    drop(busy);
    Ok(LoadGateGuard { user })
}

/// Load the `direnv` environment delta for `request.cwd`, serialized per `request.lock_key`.
///
/// # Errors
/// * [`LoadError::TimedOut`] when waiting on a peer load or running `direnv` exceeds `timeout`.
/// * [`LoadError::Cancelled`] when `cancellation` fires during waiting or loading.
/// * [`LoadError::Spawn`] or [`LoadError::Wait`] on process launch or wait failures.
/// * [`LoadError::Exit`] when `direnv` exits with a non-zero status or signal.
/// * [`LoadError::IncompleteCapture`] when `direnv` exits 0 without emitting the capture markers.
pub fn load(request: &LoadRequest<'_>) -> Result<LoadedEnv, LoadError> {
    let timeout_ms = u64::try_from(request.timeout.as_millis()).unwrap_or(u64::MAX);
    let deadline = request.clock.now() + request.timeout;
    let _gate = acquire_load_gate(
        request.lock_key.clone(),
        deadline,
        timeout_ms,
        request.cancellation,
        request.clock,
    )?;

    let mut base_env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for name in request.remove_env {
        base_env.remove(name);
    }
    for (name, value) in request.set_env {
        base_env.insert(name.clone(), value.clone());
    }

    let seq = CAPTURE_MARKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let start_marker = format!("__BCODE_DIRENV_ENV_BEGIN_{pid}_{seq}__");
    let end_marker = format!("__BCODE_DIRENV_ENV_END_{pid}_{seq}__");

    let mut command = Command::new(request.program);
    command
        .arg("exec")
        .arg(request.cwd)
        .arg("bash")
        .args(["-c", ENV_CAPTURE_SCRIPT, "_"])
        .arg(&start_marker)
        .arg(&end_marker)
        .current_dir(request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Never expose arbitrary `.envrc` stderr at the public tool-error boundary, and avoid
        // pipe backpressure on noisy builds.
        .stderr(Stdio::null());
    for name in request.remove_env {
        command.env_remove(name);
    }
    for (name, value) in request.set_env {
        command.env(name, value);
    }
    configure_process_group(&mut command);

    let mut child = spawn_retrying_busy(&mut command).map_err(LoadError::Spawn)?;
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

    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => loop {
                if request.cancellation.is_cancelled() {
                    return Err(LoadError::Cancelled);
                }
                if request.clock.now() >= deadline {
                    return Err(LoadError::TimedOut {
                        timeout_ms,
                        waited_for_peer: false,
                    });
                }
                match receiver.recv_timeout(POLL_SLICE) {
                    Ok(bytes) => {
                        let captured = parse_captured_env(
                            &bytes,
                            start_marker.as_bytes(),
                            end_marker.as_bytes(),
                        )?;
                        return Ok(diff_env(&base_env, &captured));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(LoadError::IncompleteCapture);
                    }
                }
            },
            Ok(Some(status)) => return Err(LoadError::Exit(status)),
            Ok(None) if request.cancellation.is_cancelled() => {
                stop_and_reap(&mut child);
                return Err(LoadError::Cancelled);
            }
            Ok(None) if request.clock.now() >= deadline => {
                stop_and_reap(&mut child);
                return Err(LoadError::TimedOut {
                    timeout_ms,
                    waited_for_peer: false,
                });
            }
            Ok(None) => {
                std::thread::sleep(POLL_SLICE);
            }
            Err(error) => {
                stop_and_reap(&mut child);
                return Err(LoadError::Wait(error));
            }
        }
    }
}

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

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

#[cfg(not(unix))]
const fn configure_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn stop_and_reap(child: &mut std::process::Child) {
    use crate::job_supervisor::{Stop, Strays};

    let pid = child.id();
    let mut strays = Strays::default();
    strays.note_tree(pid);
    if let Ok(pgid) = i32::try_from(pid) {
        // SAFETY: `kill` takes plain integers and targets only this loader's process group.
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    strays.stop(Stop::Terminate);
    let grace = Instant::now() + STOP_GRACE;
    while Instant::now() < grace {
        if matches!(child.try_wait(), Ok(Some(_))) {
            strays.stop(Stop::Kill);
            return;
        }
        std::thread::sleep(POLL_SLICE);
    }
    strays.note_tree(pid);
    if let Ok(pgid) = i32::try_from(pid) {
        // SAFETY: `kill` takes plain integers and targets only this loader's process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    strays.stop(Stop::Kill);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn stop_and_reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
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
        Some("_" | "SHLVL" | "PWD" | "OLDPWD" | "__bcode_env_k")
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
    use std::os::unix::fs::PermissionsExt as _;

    fn held() -> WaitClock {
        let now = Instant::now();
        WaitClock::injected(move || now)
    }

    fn racing(step: Duration) -> WaitClock {
        let now = Arc::new(Mutex::new(Instant::now()));
        WaitClock::injected(move || {
            let mut now = now.lock().unwrap();
            *now += step;
            *now
        })
    }

    fn direnv_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn captures_added_modified_multiline_empty_and_unset_vars() {
        let dir = tempfile::tempdir().unwrap();
        let script = direnv_script(
            dir.path(),
            "fake-direnv",
            r#"
shift 2
echo "noisy stdout before exec"
export BCODE_TEST_ADDED="hello world"
export BCODE_TEST_MULTILINE="line1
line2"
export BCODE_TEST_EMPTY=""
unset BCODE_TEST_REMOVED
exec "$@"
"#,
        );
        let loaded = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: dir.path().join(".envrc"),
            remove_env: &[],
            set_env: &[(
                OsString::from("BCODE_TEST_REMOVED"),
                OsString::from("before"),
            )],
            timeout: Duration::from_secs(5),
            cancellation: &ServiceCancellation::default(),
            clock: &held(),
        })
        .unwrap();

        let set: BTreeMap<_, _> = loaded.set_env.into_iter().collect();
        assert_eq!(
            set.get(OsStr::new("BCODE_TEST_ADDED")),
            Some(&OsString::from("hello world"))
        );
        assert_eq!(
            set.get(OsStr::new("BCODE_TEST_MULTILINE")),
            Some(&OsString::from("line1\nline2"))
        );
        assert_eq!(
            set.get(OsStr::new("BCODE_TEST_EMPTY")),
            Some(&OsString::from(""))
        );
        assert!(
            loaded
                .remove_env
                .contains(&OsString::from("BCODE_TEST_REMOVED"))
        );
    }

    #[test]
    fn hanging_loader_times_out_and_does_not_leak_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script = direnv_script(
            dir.path(),
            "hang-direnv",
            "echo SECRET_TOKEN_123 >&2\nwhile :; do sleep 1; done",
        );
        let err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: dir.path().join(".envrc"),
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_millis(50),
            cancellation: &ServiceCancellation::default(),
            clock: &racing(Duration::from_millis(100)),
        })
        .unwrap_err();
        assert!(matches!(
            err,
            LoadError::TimedOut {
                timeout_ms: 50,
                waited_for_peer: false
            }
        ));
        let description = err.describe(".envrc");
        assert!(description.contains("direnv"), "{description}");
        assert!(
            description.contains("command did not start"),
            "{description}"
        );
        assert!(!description.contains("SECRET_TOKEN_123"), "{description}");
    }

    #[test]
    fn nonzero_exit_fails_closed_without_exposing_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script = direnv_script(dir.path(), "fail-direnv", "echo TOP_SECRET_ERR >&2\nexit 1");
        let err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: dir.path().join(".envrc"),
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_secs(5),
            cancellation: &ServiceCancellation::default(),
            clock: &held(),
        })
        .unwrap_err();
        assert!(matches!(err, LoadError::Exit(status) if status.code() == Some(1)));
        let description = err.describe(".envrc");
        assert!(description.contains("direnv"), "{description}");
        assert!(
            description.contains("command did not start"),
            "{description}"
        );
        assert!(!description.contains("TOP_SECRET_ERR"), "{description}");
    }

    #[test]
    fn concurrent_loads_for_same_key_serialize_and_clean_up_slot() {
        let dir = tempfile::tempdir().unwrap();
        let active_marker = dir.path().join("active.lock");
        let overlap_marker = dir.path().join("overlap.flag");
        let count_file = dir.path().join("count.log");
        let script = direnv_script(
            dir.path(),
            "serial-direnv",
            &format!(
                r#"
shift 2
if ! mkdir '{}' 2>/dev/null; then
  echo overlap > '{}'
fi
sleep 0.15
echo done >> '{}'
rmdir '{}'
export BCODE_SERIAL_OK=1
exec "$@"
"#,
                active_marker.display(),
                overlap_marker.display(),
                count_file.display(),
                active_marker.display(),
            ),
        );
        let key = dir.path().join(".envrc");
        let handles: Vec<_> = (0..3)
            .map(|_| {
                let script = script.clone();
                let cwd = dir.path().to_path_buf();
                let key = key.clone();
                std::thread::spawn(move || {
                    load(&LoadRequest {
                        program: script.as_os_str(),
                        cwd: &cwd,
                        lock_key: key,
                        remove_env: &[],
                        set_env: &[],
                        timeout: Duration::from_secs(10),
                        cancellation: &ServiceCancellation::default(),
                        clock: &held(),
                    })
                })
            })
            .collect();
        for handle in handles {
            let loaded = handle.join().unwrap().unwrap();
            assert!(
                loaded
                    .set_env
                    .contains(&(OsString::from("BCODE_SERIAL_OK"), OsString::from("1")))
            );
        }
        assert!(
            !overlap_marker.exists(),
            "concurrent direnv loads for the same .envrc overlapped"
        );
        assert_eq!(
            std::fs::read_to_string(&count_file)
                .unwrap()
                .lines()
                .count(),
            3
        );
        // Slot table entry should be cleaned up once all users drop.
        assert!(
            !LOAD_SLOTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&key)
        );
    }

    #[test]
    fn cancelled_waiter_stops_immediately_while_peer_holds_load_gate() {
        let dir = tempfile::tempdir().unwrap();
        let entered = dir.path().join("entered");
        let release = dir.path().join("release");
        let script = direnv_script(
            dir.path(),
            "gated-direnv",
            &format!(
                r#"
shift 2
touch '{}'
while [ ! -f '{}' ]; do sleep 0.01; done
exec "$@"
"#,
                entered.display(),
                release.display(),
            ),
        );
        let key = dir.path().join(".envrc");
        let first = {
            let script = script.clone();
            let cwd = dir.path().to_path_buf();
            let key = key.clone();
            std::thread::spawn(move || {
                load(&LoadRequest {
                    program: script.as_os_str(),
                    cwd: &cwd,
                    lock_key: key,
                    remove_env: &[],
                    set_env: &[],
                    timeout: Duration::from_secs(10),
                    cancellation: &ServiceCancellation::default(),
                    clock: &held(),
                })
            })
        };
        let wait_entered = Instant::now() + Duration::from_secs(5);
        while !entered.exists() {
            assert!(Instant::now() < wait_entered, "first loader never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        let cancellation = ServiceCancellation::default();
        let cancel_trigger = cancellation.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_trigger.cancel();
        });
        let waiter_err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: key,
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_secs(10),
            cancellation: &cancellation,
            clock: &held(),
        })
        .unwrap_err();
        assert!(matches!(waiter_err, LoadError::Cancelled));

        std::fs::write(&release, b"").unwrap();
        assert!(first.join().unwrap().is_ok());
    }

    #[test]
    fn different_lock_keys_load_in_parallel() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let entered_a = dir_a.path().join("entered");
        let release_a = dir_a.path().join("release");
        let slow_a = direnv_script(
            dir_a.path(),
            "slow-a",
            &format!(
                r#"
shift 2
touch '{}'
while [ ! -f '{}' ]; do sleep 0.01; done
export WORKTREE=a
exec "$@"
"#,
                entered_a.display(),
                release_a.display(),
            ),
        );
        let fast_b = direnv_script(
            dir_b.path(),
            "fast-b",
            r#"
shift 2
export WORKTREE=b
exec "$@"
"#,
        );
        let cwd_a = dir_a.path().to_path_buf();
        let key_a = cwd_a.join(".envrc");
        let thread_a = std::thread::spawn(move || {
            load(&LoadRequest {
                program: slow_a.as_os_str(),
                cwd: &cwd_a,
                lock_key: key_a,
                remove_env: &[],
                set_env: &[],
                timeout: Duration::from_secs(10),
                cancellation: &ServiceCancellation::default(),
                clock: &held(),
            })
        });
        let wait_entered = Instant::now() + Duration::from_secs(5);
        while !entered_a.exists() {
            assert!(Instant::now() < wait_entered, "worktree A never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Worktree B must finish immediately even while worktree A is blocked.
        let loaded_b = load(&LoadRequest {
            program: fast_b.as_os_str(),
            cwd: dir_b.path(),
            lock_key: dir_b.path().join(".envrc"),
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_secs(5),
            cancellation: &ServiceCancellation::default(),
            clock: &held(),
        })
        .unwrap();
        assert!(
            loaded_b
                .set_env
                .contains(&(OsString::from("WORKTREE"), OsString::from("b")))
        );

        std::fs::write(&release_a, b"").unwrap();
        let loaded_a = thread_a.join().unwrap().unwrap();
        assert!(
            loaded_a
                .set_env
                .contains(&(OsString::from("WORKTREE"), OsString::from("a")))
        );
    }

    #[test]
    fn timeout_while_waiting_for_peer_load_reports_direnv_and_command_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let entered = dir.path().join("entered");
        let release = dir.path().join("release");
        let script = direnv_script(
            dir.path(),
            "peer-direnv",
            &format!(
                r#"
shift 2
touch '{}'
while [ ! -f '{}' ]; do sleep 0.01; done
exec "$@"
"#,
                entered.display(),
                release.display(),
            ),
        );
        let key = dir.path().join(".envrc");
        let first = {
            let script = script.clone();
            let cwd = dir.path().to_path_buf();
            let key = key.clone();
            std::thread::spawn(move || {
                load(&LoadRequest {
                    program: script.as_os_str(),
                    cwd: &cwd,
                    lock_key: key,
                    remove_env: &[],
                    set_env: &[],
                    timeout: Duration::from_secs(10),
                    cancellation: &ServiceCancellation::default(),
                    clock: &held(),
                })
            })
        };
        let wait_entered = Instant::now() + Duration::from_secs(5);
        while !entered.exists() {
            assert!(Instant::now() < wait_entered, "first loader never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        let err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: key,
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_millis(40),
            cancellation: &ServiceCancellation::default(),
            clock: &WaitClock::default(),
        })
        .unwrap_err();
        assert!(matches!(
            err,
            LoadError::TimedOut {
                timeout_ms: 40,
                waited_for_peer: true
            }
        ));
        let description = err.describe(".envrc");
        assert!(description.contains("direnv"), "{description}");
        assert!(
            description.contains("command did not start"),
            "{description}"
        );

        std::fs::write(&release, b"").unwrap();
        assert!(first.join().unwrap().is_ok());
    }
}
