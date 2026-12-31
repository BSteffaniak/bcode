//! Optional progress while an automatic daemon start is pending.

use std::time::Duration;

/// Time before the caller is told that startup is still pending.
pub const NOTICE_DELAY: Duration = Duration::from_secs(5);

/// Report a slow start once while retaining the original acquisition.
pub async fn with_notice<T>(startup: impl Future<Output = T>, report: impl FnOnce()) -> T {
    tokio::pin!(startup);
    // Borrow the same attempt so the notice cannot reset its deadline or lose child exit.
    if let Ok(result) = tokio::time::timeout(NOTICE_DELAY, &mut startup).await {
        return result;
    }
    report();
    startup.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Instant, sleep, timeout};

    #[tokio::test(start_paused = true)]
    async fn slow_start_reports_once_at_five_seconds_and_keeps_waiting() {
        let start = Instant::now();
        let mut notices = Vec::new();
        with_notice(sleep(Duration::from_secs(45)), || {
            notices.push(start.elapsed());
        })
        .await;
        assert_eq!(start.elapsed(), Duration::from_secs(45));
        assert_eq!(notices, [Duration::from_secs(5)]);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_return_immediately_before_and_after_the_notice() {
        for seconds in [1, 40] {
            let start = Instant::now();
            let delay = Duration::from_secs(seconds);
            let mut notified = false;
            let result = with_notice(
                async {
                    sleep(delay).await;
                    Err::<(), _>("child exited")
                },
                || notified = true,
            )
            .await;
            assert_eq!(result, Err("child exited"));
            assert_eq!(start.elapsed(), delay);
            assert_eq!(notified, seconds > 5);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timeouts_keep_the_original_deadline_and_only_long_waits_report() {
        for seconds in [3, 5, 120] {
            let start = Instant::now();
            let mut notices = Vec::new();
            let budget = Duration::from_secs(seconds);
            let startup = timeout(budget, std::future::pending::<()>());
            let result = with_notice(startup, || notices.push(start.elapsed())).await;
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
