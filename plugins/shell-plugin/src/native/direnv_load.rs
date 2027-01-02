//! Separate, serialized `direnv` environment loading with its own time limit.
//!
//! Loading a project's `.envrc` (for example one backed by a Nix flake) can take far longer than a
//! single shell command's `timeout_ms`, and concurrent commands in a fresh worktree can otherwise
//! race on `direnv` / `nix-direnv` caches. This module coordinates foreground loads using the
//! shared capture implementation in [`crate::job_supervisor::direnv`]:
//!
//! * loading is bounded by `[tools.shell.env] load_timeout_ms`, separate from the command's limit;
//! * loads targeting the same canonical `.envrc` (or directory) serialize both in-process and
//!   across processes (foreground calls, background job supervisors, and separate daemons);
//! * timeout, cancellation, non-zero exit, or incomplete capture stops the loader's session and
//!   descendant tree before releasing the load gate and reports that the command did not start.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::ServiceCancellation;
use sha2::{Digest as _, Sha256};

use crate::job_supervisor::direnv::{
    self as shared, CaptureSpec, Isolation, LoadError, LoadedEnv, POLL_SLICE,
};
use crate::wait_clock::WaitClock;

/// Compute the deterministic lock identifier for a canonical `.envrc` or directory path.
#[must_use]
pub fn lock_id_for(lock_key: &Path) -> String {
    hex::encode(Sha256::digest(lock_key.as_os_str().as_encoded_bytes()))
}

/// Inputs for one foreground `direnv` environment load.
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
    let mut waited = false;
    while *busy {
        waited = true;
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
            waited_for_peer: waited,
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
    let timed_out = || request.clock.now() >= deadline;
    let cancelled = || request.cancellation.is_cancelled();
    let lock_id = lock_id_for(&request.lock_key);
    let _file_lock =
        shared::acquire_cross_process_lock(&lock_id, timeout_ms, &timed_out, &cancelled)?;

    shared::run_capture(
        &CaptureSpec {
            program: request.program,
            cwd: request.cwd,
            remove_env: request.remove_env,
            set_env: request.set_env,
            timeout_ms,
            timed_out: &timed_out,
            cancelled: &cancelled,
        },
        Isolation::OwnSession,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::job_supervisor::ProcessIdentity;
    use std::os::unix::fs::PermissionsExt as _;

    fn held() -> WaitClock {
        let now = Instant::now();
        WaitClock::injected(move || now)
    }

    fn direnv_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn wait_pid_file(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("pid file {} never populated", path.display());
    }

    fn assert_pid_dead(pid: u32, label: &str) {
        // On Linux/macOS, `ProcessIdentity::of(pid).started` is `Some` only while the process is
        // live (neither gone nor a briefly unreaped zombie owned by PID 1 right after `SIGKILL`).
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        assert!(
            ProcessIdentity::of(pid).started.is_none(),
            "{label} (pid {pid}) survived cleanup"
        );
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        assert!(
            !ProcessIdentity { pid, started: None }.alive(),
            "{label} (pid {pid}) survived cleanup"
        );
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
    fn capture_does_not_execute_bash_env_hook_and_preserves_it() {
        let dir = tempfile::tempdir().unwrap();
        let hook_runs = dir.path().join("hook-runs");
        let hook = dir.path().join("bash-env-hook.sh");
        std::fs::write(
            &hook,
            format!(
                "echo ran >> '{}'\nexport BCODE_HOOK_MARKER=\"${{BCODE_HOOK_MARKER}}x\"\n",
                hook_runs.display()
            ),
        )
        .unwrap();
        let script = direnv_script(
            dir.path(),
            "hook-direnv",
            &format!(
                r#"
shift 2
export BASH_ENV='{}'
exec "$@"
"#,
                hook.display()
            ),
        );
        let loaded = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: dir.path().join(".envrc"),
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_secs(5),
            cancellation: &ServiceCancellation::default(),
            clock: &held(),
        })
        .unwrap();

        assert!(
            !hook_runs.exists(),
            "env capture must not execute $BASH_ENV startup hooks"
        );
        let set: BTreeMap<_, _> = loaded.set_env.into_iter().collect();
        assert_eq!(
            set.get(OsStr::new("BASH_ENV")),
            Some(&hook.into_os_string())
        );
        assert!(!set.contains_key(OsStr::new("BCODE_HOOK_MARKER")));
    }

    #[test]
    fn hanging_loader_times_out_and_does_not_leak_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let script = direnv_script(
            dir.path(),
            "hang-direnv",
            &format!(
                "touch '{}'\necho SECRET_TOKEN_123 >&2\nwhile :; do sleep 1; done",
                started.display()
            ),
        );
        let err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: dir.path().join(".envrc"),
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_millis(80),
            cancellation: &ServiceCancellation::default(),
            clock: &WaitClock::default(),
        })
        .unwrap_err();
        assert!(started.exists(), "hanging stand-in direnv never started");
        assert!(matches!(
            err,
            LoadError::TimedOut {
                timeout_ms: 80,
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
    fn env_enumeration_failure_fails_closed_without_returning_empty_env() {
        let dir = tempfile::tempdir().unwrap();
        let script = direnv_script(
            dir.path(),
            "no-compgen-direnv",
            r#"
shift 2
echo SECRET_ENUM_STDERR >&2
export BCODE_PROJECT_ONLY="secret_project_val"
prog="$1"; shift
flag1="$1"; shift
flag2="$1"; shift
body="$1"; shift
exec "$prog" "$flag1" "$flag2" "enable -n compgen; $body" "$@"
"#,
        );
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
        assert!(
            matches!(err, LoadError::Exit(status) if !status.success()),
            "expected non-zero exit when compgen fails, got {err:?}"
        );
        let description = err.describe(".envrc");
        assert!(description.contains("direnv"), "{description}");
        assert!(
            description.contains("command did not start"),
            "{description}"
        );
        assert!(!description.contains("SECRET_ENUM_STDERR"), "{description}");
        assert!(!description.contains("secret_project_val"), "{description}");
    }

    #[test]
    fn lock_released_after_deadline_times_out_as_peer_wait_without_spawning_direnv() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let loader_started = dir.path().join("loader-started");
        let script = direnv_script(
            dir.path(),
            "should-not-start-direnv",
            &format!("shift 2\ntouch '{}'\nexec \"$@\"", loader_started.display()),
        );
        let key = dir.path().join(".envrc");
        let lock_id = lock_id_for(&key);

        // Hold the cross-process lock on a peer thread so `load` passes the in-process gate and
        // blocks on `acquire_cross_process_lock`.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (released_tx, released_rx) = std::sync::mpsc::channel();
        let peer_lock_id = lock_id;
        let peer = std::thread::spawn(move || {
            let guard =
                shared::acquire_cross_process_lock(&peer_lock_id, 5_000, &|| false, &|| false)
                    .unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
            drop(guard);
            let _ = released_tx.send(());
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Injected clock: stays at `base` through deadline creation, in-process gate, pre-try_lock
        // check, and the first `WouldBlock` check; on that `WouldBlock` check, releases the peer
        // lock and expires the deadline before the next attempt runs.
        let base = Instant::now();
        let expired = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let release_tx = Arc::new(Mutex::new(Some(release_tx)));
        let released_rx = Arc::new(Mutex::new(Some(released_rx)));
        let clock = {
            let expired = Arc::clone(&expired);
            let calls = Arc::clone(&calls);
            WaitClock::injected(move || {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 4 {
                    let tx = release_tx.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    let rx = released_rx.lock().unwrap().take();
                    if let Some(rx) = rx {
                        rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    expired.store(true, Ordering::SeqCst);
                    return base;
                }
                if expired.load(Ordering::SeqCst) {
                    base + Duration::from_secs(1)
                } else {
                    base
                }
            })
        };

        let err = load(&LoadRequest {
            program: script.as_os_str(),
            cwd: dir.path(),
            lock_key: key,
            remove_env: &[],
            set_env: &[],
            timeout: Duration::from_millis(50),
            cancellation: &ServiceCancellation::default(),
            clock: &clock,
        })
        .unwrap_err();
        peer.join().unwrap();

        assert!(
            matches!(
                err,
                LoadError::TimedOut {
                    timeout_ms: 50,
                    waited_for_peer: true
                }
            ),
            "expected peer-wait timeout after lock release past deadline, got {err:?}"
        );
        assert!(
            !loader_started.exists(),
            "direnv must not start after the load deadline already expired during lock wait"
        );
    }

    #[test]
    fn nonzero_exit_fails_closed_stops_descendants_and_hides_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let child_pid_file = dir.path().join("child.pid");
        let script = direnv_script(
            dir.path(),
            "fail-direnv",
            &format!(
                r"
echo TOP_SECRET_ERR >&2
sleep 30 &
echo $! > '{}'
exit 1
",
                child_pid_file.display()
            ),
        );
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
        let child_pid = wait_pid_file(&child_pid_file);
        assert_pid_dead(child_pid, "nonzero-exit descendant");
    }

    #[test]
    fn stdout_holding_helper_after_leader_exit_is_stopped_on_timeout_and_cancel() {
        for mode in ["timeout", "cancel"] {
            let dir = tempfile::tempdir().unwrap();
            let leader_pid_file = dir.path().join("leader.pid");
            let helper_pid_file = dir.path().join("helper.pid");
            let script = direnv_script(
                dir.path(),
                "stdout-holder",
                &format!(
                    r"
echo $$ > '{}'
(trap '' TERM; sleep 30) &
echo $! > '{}'
exit 0
",
                    leader_pid_file.display(),
                    helper_pid_file.display(),
                ),
            );
            let cancellation = ServiceCancellation::default();
            if mode == "cancel" {
                let helper_watch = helper_pid_file.clone();
                let cancel_trigger = cancellation.clone();
                std::thread::spawn(move || {
                    let _ = wait_pid_file(&helper_watch);
                    std::thread::sleep(Duration::from_millis(30));
                    cancel_trigger.cancel();
                });
            }
            let err = load(&LoadRequest {
                program: script.as_os_str(),
                cwd: dir.path(),
                lock_key: dir.path().join(".envrc"),
                remove_env: &[],
                set_env: &[],
                timeout: if mode == "timeout" {
                    Duration::from_millis(120)
                } else {
                    Duration::from_secs(10)
                },
                cancellation: &cancellation,
                clock: &WaitClock::default(),
            })
            .unwrap_err();
            if mode == "timeout" {
                assert!(matches!(err, LoadError::TimedOut { .. }), "{err:?}");
            } else {
                assert!(matches!(err, LoadError::Cancelled), "{err:?}");
            }
            let leader_pid = wait_pid_file(&leader_pid_file);
            let helper_pid = wait_pid_file(&helper_pid_file);
            assert_pid_dead(leader_pid, "leader");
            assert_pid_dead(helper_pid, "stdout-holding helper");
        }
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

    #[test]
    fn unavailable_or_symlinked_lock_dir_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let never = || false;

        // 1. Lock directory path is a regular file (cannot create dir).
        let file_as_dir = dir.path().join("not-a-dir");
        std::fs::write(&file_as_dir, b"x").unwrap();
        let err =
            shared::acquire_cross_process_lock_in(&file_as_dir, "lock-1", 100, &never, &never)
                .err()
                .expect("file at lock dir path must fail closed");
        assert!(matches!(err, LoadError::Lock(_)), "{err:?}");
        let desc = err.describe(".envrc");
        assert!(desc.contains("direnv"), "{desc}");
        assert!(desc.contains("command did not start"), "{desc}");

        // 2. Lock directory path is a symlink.
        let real_dir = dir.path().join("real-dir");
        std::fs::create_dir(&real_dir).unwrap();
        let symlink_dir = dir.path().join("symlink-dir");
        std::os::unix::fs::symlink(&real_dir, &symlink_dir).unwrap();
        let err =
            shared::acquire_cross_process_lock_in(&symlink_dir, "lock-2", 100, &never, &never)
                .err()
                .expect("symlinked lock dir must fail closed");
        assert!(matches!(err, LoadError::Lock(_)), "{err:?}");

        // 3. Lock file path is a symlink.
        let real_target = dir.path().join("target.lock");
        std::fs::write(&real_target, b"").unwrap();
        let symlink_lock = real_dir.join("lock-3.lock");
        std::os::unix::fs::symlink(&real_target, &symlink_lock).unwrap();
        let err = shared::acquire_cross_process_lock_in(&real_dir, "lock-3", 100, &never, &never)
            .err()
            .expect("symlinked lock file must fail closed");
        assert!(matches!(err, LoadError::Lock(_)), "{err:?}");
    }
}
