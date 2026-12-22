//! Stops the detached daemon an integration fixture started, and proves that it stopped.
//!
//! Shared by the integration targets that start their daemon with `server start` (or let a
//! command start it); each includes it with
//! `#[path = "support/stop_daemon.rs"] mod stop_daemon;`.

use std::path::Path;
use std::process::{Command, Stdio};

/// Force-stop the daemon `command` reaches, then fail if any daemon registered under
/// `state_root` still runs.
///
/// `command` must carry the environment the fixture's other commands run with. A daemon is
/// scoped to its state root and its config directory, so a stop that resolves another config
/// directory reports "server not running" and succeeds while the fixture's daemon lives on.
/// The registry check covers every scope of the state root, so it catches that.
///
/// `server stop --force` bounds its own waits. During an unwinding test a surviving daemon is
/// only reported, so the test's own failure stays the visible one.
pub fn stop_daemon(command: &mut Command, state_root: &Path) {
    let stopped = command
        .args(["server", "stop", "--force", "--yes"])
        .stdin(Stdio::null())
        .output();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("daemon check runtime");
    let running = bcode_daemon_lifecycle::read_records(state_root)
        .into_iter()
        .map(|(_, record)| record)
        .filter(|record| {
            runtime.block_on(bcode_daemon_lifecycle::classify_daemon_record(record))
                != bcode_daemon_lifecycle::DaemonRecordClassification::UnreachableStale
        })
        .map(|record| record.pid)
        .collect::<Vec<_>>();
    if running.is_empty() {
        return;
    }
    let report =
        format!("the test left its daemon running: pids={running:?} server stop={stopped:?}");
    assert!(std::thread::panicking(), "{report}");
    eprintln!("{report}");
}
