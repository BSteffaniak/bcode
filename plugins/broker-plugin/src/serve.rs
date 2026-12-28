//! Running the broker for as long as it is wanted.
//!
//! The broker is served by a call to a Bcode of its own. This starts both, ends both when either ends
//! or when it is asked to, and leaves starting again to whoever keeps this running.
use crate::{
    at::Files,
    record::{absent, read, write},
    service::END_LIMIT,
    settings::INTERFACE,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};
use tokio::process::{Child, Command};

/// The call ends with the broker, and never by itself: this is a century.
const CALL_SECONDS: &str = "3153600000";
pub const START_LIMIT: Duration = Duration::from_mins(1);
/// How often to look whether Bcode was updated.
const LOOK_EVERY: Duration = Duration::from_secs(20);

#[derive(Deserialize, Serialize)]
struct Running {
    version: String,
}

/// Said after the broker told why.
pub const ENDED: &str = "the broker ended; the line before this says why";
/// How long a broker is given before a failure that it told is believed. It may be an earlier one's.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// The version of the Bcode that serves the broker now, if one does.
pub fn running(files: &Files) -> Option<String> {
    let lock = File::open(files.directory.join("serve.lock")).ok()?;
    if lock.try_lock_shared().is_ok() {
        return None;
    }
    let running: Running = read(&files.running()).ok()??;
    Some(running.version)
}

/// A program file, by what changes with an update.
type Look = (PathBuf, u64, Option<SystemTime>);

fn look(program: &Path) -> Option<Look> {
    let file = std::fs::canonicalize(program).ok()?;
    let metadata = std::fs::metadata(&file).ok()?;
    Some((file, metadata.len(), metadata.modified().ok()))
}

/// Returns once another Bcode is installed in place of this one, and starts.
pub async fn updated(program: PathBuf) {
    let first = look(&program);
    let mut before = first.clone();
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        let now = look(&program);
        // It may still be being written.
        let settled = now.is_some() && now == before && now != first;
        before = now;
        if settled {
            let version = Command::new(&program)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            if version.is_ok_and(|status| status.success()) {
                return;
            }
        }
    }
}

/// Returns when this process is asked to end.
pub async fn asked_to_end() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let terminate = signal(SignalKind::terminate());
        if let Ok(mut terminate) = terminate {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Returns once a sign-in was deleted that the broker still has, or it has other settings.
async fn told_to_start_again(files: &Files) {
    while !files.again().exists() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Serve the broker of these files until this process is asked to end or Bcode was updated.
///
/// # Errors
/// It does not start, or it ended by itself.
pub async fn run(files: &Files) -> Result<(), String> {
    let lock = File::create(files.directory.join("serve.lock"))
        .map_err(|error| format!("could not use {}: {error}", files.directory.display()))?;
    // Two would replace each other's sign-ins.
    lock.try_lock()
        .map_err(|_| "this broker is running already".to_owned())?;
    // Whoever ran with these did not go on running.
    absent(std::fs::remove_file(files.untried_extra())).map_err(|error| error.to_string())?;
    files.adopt(&files.prepare()?)?;
    // When the broker ran elsewhere until now, this machine may still hold its port for that.
    #[cfg(unix)]
    crate::end::leave(
        &crate::record::Store::usual()
            .directory
            .join(crate::at::LINK_DIRECTORY),
    )
    .await;
    let (updated, end) = (updated(crate::at::program()?), asked_to_end());
    tokio::pin!(updated, end);
    let ended = loop {
        absent(std::fs::remove_file(files.again())).map_err(|error| error.to_string())?;
        files.prepare()?;
        let mut server = child(files, &["server", "run"])?;
        let ended = tokio::select! {
            ended = serve(files, &mut server) => Some(ended),
            () = &mut end => Some(Ok(())),
            // Without ending this process, as a service may start a whole machine again then.
            () = told_to_start_again(files) => None,
            () = &mut updated => {
                eprintln!("Bcode was updated, so the broker starts again with it");
                Some(Ok(()))
            }
        };
        let _ = std::fs::remove_file(files.running());
        stop(files, &mut server).await;
        if let Some(ended) = ended {
            break ended;
        }
    };
    drop(lock);
    ended
}

fn child(files: &Files, arguments: &[&str]) -> Result<Child, String> {
    let mut command = Command::from(files.bcode()?);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .env(
            "RUST_LOG",
            std::env::var("RUST_LOG").unwrap_or_else(|_| "error".to_owned()),
        )
        .kill_on_drop(true);
    // A signal to the whole group would end them before the requests in progress.
    #[cfg(unix)]
    command.process_group(0);
    command.spawn().map_err(|error| error.to_string())
}

async fn succeeds(files: &Files, arguments: &[&str]) -> bool {
    let Ok(command) = files.bcode() else {
        return false;
    };
    let status = Command::from(command)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    status.is_ok_and(|status| status.success())
}

/// Returns only when something ended.
async fn serve(files: &Files, server: &mut Child) -> Result<(), String> {
    const PROBE: [&str; 4] = ["--request-timeout-secs", "2", "server", "startup-probe"];
    let deadline = tokio::time::Instant::now() + START_LIMIT;
    while !succeeds(files, &PROBE).await {
        if let Ok(Some(_)) = server.try_wait() {
            return Err("the broker's Bcode ended as it started".to_owned());
        }
        if tokio::time::Instant::now() > deadline {
            return Err("the broker's Bcode did not start in time".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let call = [
        "--request-timeout-secs",
        CALL_SECONDS,
        "plugin",
        "call",
        INTERFACE,
        "serve",
        "--daemon",
    ];
    let mut call = child(files, &call)?;
    let running = Running {
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    write(&files.running(), &running)?;
    tokio::select! {
        _ = call.wait() => Err(ENDED.to_owned()),
        _ = server.wait() => Err("the broker's Bcode ended".to_owned()),
    }
}

/// End the broker's Bcode in order, so that it saves what it has, and then for certain.
async fn stop(files: &Files, server: &mut Child) {
    if matches!(server.try_wait(), Ok(Some(_))) {
        return;
    }
    // Less than the service manager waits.
    let limit = END_LIMIT / 2;
    let ending = async {
        succeeds(files, &["--request-timeout-secs", "30", "server", "stop"]).await;
        let _ = server.wait().await;
    };
    if tokio::time::timeout(limit, ending).await.is_err() {
        let _ = server.kill().await;
    }
}
