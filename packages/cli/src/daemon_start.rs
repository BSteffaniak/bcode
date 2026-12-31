//! Progress belongs to the command that owns stderr. `TerminalShell` draws its own wait screen.

use super::{BcodeClient, CliError};
use std::ffi::OsString;
use std::io::Write;
use std::time::Duration;

const NOTICE_DELAY: Duration = Duration::from_secs(5);

/// Wait for the command’s daemon, reserving stderr for structured errors when requested.
pub async fn ensure_server_running() -> Result<(), CliError> {
    StartupOutput::for_command(std::env::args_os())
        .ensure()
        .await
}

/// Let the terminal shell present its own wait screen.
pub async fn ensure_server_running_in_shell() -> Result<(), CliError> {
    StartupOutput::Quiet.ensure().await
}

#[derive(Clone, Copy)]
enum StartupOutput {
    Quiet,
    Progress,
}

impl StartupOutput {
    fn for_command(mut args: impl Iterator<Item = OsString>) -> Self {
        // Match the executable's error routing even for plugin commands.
        if args.any(|arg| arg == "--json-errors") {
            Self::Quiet
        } else {
            Self::Progress
        }
    }

    async fn ensure(self) -> Result<(), CliError> {
        let client = BcodeClient::default_endpoint();
        self.wait(Box::pin(client.ensure_daemon_available()), |message| {
            let _ = writeln!(std::io::stderr(), "{message}");
        })
        .await?;
        Ok(())
    }

    async fn wait<T>(self, startup: impl Future<Output = T>, report: impl FnOnce(&str)) -> T {
        tokio::pin!(startup);
        if matches!(self, Self::Progress) {
            // Borrow the same attempt so the notice cannot reset its deadline or lose child exit.
            if let Ok(result) = tokio::time::timeout(NOTICE_DELAY, &mut startup).await {
                return result;
            }
            report("bcode: daemon is still starting…");
        }
        startup.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Instant, sleep, timeout};

    #[tokio::test(start_paused = true)]
    async fn slow_start_reports_once_at_five_seconds_and_keeps_waiting() {
        let start = Instant::now();
        let mut notices = Vec::new();
        let output = StartupOutput::for_command(["bcode", "run"].into_iter().map(Into::into));
        output
            .wait(sleep(Duration::from_secs(45)), |message| {
                notices.push((start.elapsed(), message.to_owned()));
            })
            .await;
        assert_eq!(start.elapsed(), Duration::from_secs(45));
        assert_eq!(
            notices,
            [(
                Duration::from_secs(5),
                "bcode: daemon is still starting…".to_owned()
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failures_return_immediately_and_respect_the_output_mode() {
        let json = StartupOutput::for_command(
            ["bcode", "--json-errors", "run"]
                .into_iter()
                .map(Into::into),
        );
        for (output, seconds, expect_notice) in [
            (json, 40, false),
            (StartupOutput::Quiet, 40, false),
            (StartupOutput::Progress, 1, false),
            (StartupOutput::Progress, 40, true),
        ] {
            let start = Instant::now();
            let delay = Duration::from_secs(seconds);
            let mut notified = false;
            let result = output
                .wait(
                    async {
                        sleep(delay).await;
                        Err::<(), _>("child exited")
                    },
                    |_| notified = true,
                )
                .await;
            assert_eq!(result, Err("child exited"));
            assert_eq!(start.elapsed(), delay);
            assert_eq!(notified, expect_notice);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timeouts_keep_the_original_deadline_and_only_long_waits_report() {
        for seconds in [3, 5, 120] {
            let start = Instant::now();
            let mut notices = Vec::new();
            let budget = Duration::from_secs(seconds);
            let startup = timeout(budget, std::future::pending::<()>());
            let result = StartupOutput::Progress
                .wait(startup, |_| notices.push(start.elapsed()))
                .await;
            assert!(result.is_err());
            assert_eq!(start.elapsed(), budget);
            if seconds > 5 {
                assert_eq!(notices, [Duration::from_secs(5)]);
            } else {
                assert_eq!(notices, [] as [Duration; 0]);
            }
        }
    }
}
