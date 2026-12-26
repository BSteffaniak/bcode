#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bcode-review`: the bcode code review app as a standalone binary.
//!
//! It takes the same subcommands as `bcode review`. Its sessions and plugin services are
//! served by Bcode's daemon hosted inside the app itself, unless `--bcode` or `BCODE_BIN`
//! names an installed Bcode to use instead. A daemon that already answers at the app's
//! endpoint, such as one hosted by another running `bcode-review`, is used rather than
//! starting one. Sessions open in the installed Bcode's terminal app either way.

use std::process::ExitCode;
use std::time::Duration;

use bcode_server::embedded_host::{EmbeddedDaemonHost, EmbeddedDaemonHostOptions};

/// How long background work may run once the app has exited (a save finishing), before the
/// process exits anyway. The terminal is restored before this.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// How long the embedded daemon may take to stop (releasing sessions and plugins) on exit.
const EMBEDDED_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Name of the embedded daemon's threads.
const DAEMON_THREAD_NAME: &str = "bcode-review-daemon";

/// Log of panics on the embedded daemon's threads, in Bcode's log directory.
const DAEMON_PANIC_LOG: &str = "bcode-review-embedded.log";

/// Host Bcode's daemon in this process: clients started by the review start it here.
fn embed_bcode() -> Result<(), String> {
    let options = EmbeddedDaemonHostOptions {
        server: bcode_server::InProcessServerOptions {
            static_plugins: bcode_bundled_plugins::static_bundled_plugins(),
            host_name: "bcode-review".to_owned(),
            bcode_cli: bcode_client::installed_bcode_executable(),
            // The review's lifetime bounds the daemon.
            idle_shutdown: false,
            private_env: Vec::new(),
        },
        thread_name: DAEMON_THREAD_NAME.to_owned(),
    };
    EmbeddedDaemonHost::register(options)
        .map(drop)
        .map_err(|error| error.to_string())?;
    log_daemon_panics();
    Ok(())
}

/// Keep panics on the embedded daemon's threads (which Bcode recovers from) off the review's
/// terminal: they go to [`DAEMON_PANIC_LOG`] instead.
fn log_daemon_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let on_daemon = std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with(DAEMON_THREAD_NAME));
        if !on_daemon {
            previous(info);
            return;
        }
        let directory = bcode_config::default_state_dir().join("logs");
        if std::fs::create_dir_all(&directory).is_ok()
            && let Ok(mut log) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join(DAEMON_PANIC_LOG))
        {
            use std::io::Write as _;
            let _ = writeln!(log, "{info}");
        }
    }));
}

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("bcode-review: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(async {
        let code = bcode_code_review_ui_cli::run(embed_bcode).await;
        if let Some(host) = EmbeddedDaemonHost::get() {
            host.shutdown(EMBEDDED_SHUTDOWN_GRACE).await;
        }
        code
    });
    // Blocking work still running (a provider call, a large diff) would otherwise hold the
    // process open after the review closed; it gets a short grace period instead.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    code
}
