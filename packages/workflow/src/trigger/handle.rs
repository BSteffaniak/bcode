//! Running triggers and how they are stopped.

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::TriggerError;

/// Tells a running trigger to stop. Cloneable; every clone observes the same request.
#[derive(Debug, Clone)]
pub struct StopSignal(watch::Receiver<bool>);

impl StopSignal {
    /// Whether a stop was requested.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolve once a stop is requested, or at once if one was.
    pub async fn stopped(&mut self) {
        let _ = self.0.wait_for(|stopped| *stopped).await;
    }
}

/// A running trigger.
///
/// Dropping a handle aborts its task; [`stop`](Self::stop) asks it to finish and waits.
#[derive(Debug)]
pub struct TriggerHandle {
    stop: watch::Sender<bool>,
    /// Closes when the task ends, however it ends.
    running: watch::Receiver<()>,
    task: Option<JoinHandle<Result<(), TriggerError>>>,
}

impl TriggerHandle {
    /// Run `trigger` on its own task. It receives a [`StopSignal`] and should return `Ok(())`
    /// soon after a stop is requested; returning an error or panicking asks the supervisor to
    /// restart it with backoff, and returning `Ok(())` on its own marks the binding finished.
    ///
    /// # Panics
    ///
    /// * When called outside a Tokio runtime.
    pub fn spawn<F, Fut>(trigger: F) -> Self
    where
        F: FnOnce(StopSignal) -> Fut,
        Fut: Future<Output = Result<(), TriggerError>> + Send + 'static,
    {
        let (stop, stopped) = watch::channel(false);
        let (alive, running) = watch::channel(());
        let future = trigger(StopSignal(stopped));
        let task = tokio::spawn(async move {
            // Dropped on every way out of the task: a return, a panic and an abort.
            let _alive = alive;
            future.await
        });
        Self {
            stop,
            running,
            task: Some(task),
        }
    }

    /// A handle that produces nothing and runs until stopped.
    ///
    /// # Panics
    ///
    /// * When called outside a Tokio runtime.
    #[must_use]
    pub fn idle() -> Self {
        Self::spawn(|mut stop| async move {
            stop.stopped().await;
            Ok(())
        })
    }

    /// Whether the trigger's task has ended: by returning, by panicking or by being ended.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.running.has_changed().is_err()
    }

    /// Resolves when the trigger's task ends.
    pub(crate) fn finished(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut running = self.running.clone();
        async move { while running.changed().await.is_ok() {} }
    }

    /// Ask the trigger to stop and wait for it. Dropping this future aborts the task.
    ///
    /// # Errors
    ///
    /// * The trigger's own failure, or [`TriggerError::Failed`] when its task panicked.
    pub async fn stop(mut self) -> Result<(), TriggerError> {
        self.stop.send_replace(true);
        self.join().await
    }

    /// Ask the trigger to stop and wait up to `grace` for it; past that, end its task and wait
    /// up to `abort_grace` for it to be gone. Returns whether the task has ended: one that never
    /// yields cannot be ended.
    pub(crate) async fn stop_within(mut self, grace: Duration, abort_grace: Duration) -> bool {
        self.stop.send_replace(true);
        if tokio::time::timeout(grace, self.join()).await.is_ok() {
            return true;
        }
        if let Some(task) = &self.task {
            task.abort();
        }
        tokio::time::timeout(abort_grace, self.join()).await.is_ok()
    }

    /// Wait for the trigger's result. The task stays owned while this waits, so dropping the
    /// future leaves the handle able to end it.
    pub(crate) async fn join(&mut self) -> Result<(), TriggerError> {
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let ended = task.await;
        self.task = None;
        match ended {
            Ok(result) => result,
            Err(error) => Err(TriggerError::Failed(format!("trigger task ended: {error}"))),
        }
    }
}

impl Drop for TriggerHandle {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct Ended(Arc<AtomicBool>);

    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A trigger that ignores the stop request, and whether its task has ended.
    fn stubborn() -> (TriggerHandle, Arc<AtomicBool>) {
        let ended = Arc::new(AtomicBool::new(false));
        let guard = Ended(Arc::clone(&ended));
        let handle = TriggerHandle::spawn(move |_stop| async move {
            let _guard = guard;
            std::future::pending().await
        });
        (handle, ended)
    }

    #[tokio::test]
    async fn a_panic_ends_the_trigger_with_its_message() {
        let mut handle = TriggerHandle::spawn(|_stop| async { panic!("the stream is gone") });
        tokio::time::timeout(Duration::from_secs(10), handle.finished())
            .await
            .expect("the end is noticed");
        assert!(handle.is_finished());
        let error = handle.join().await.expect_err("a panic is a failure");
        assert!(error.to_string().contains("the stream is gone"), "{error}");
    }

    #[tokio::test]
    async fn a_trigger_that_does_not_stop_in_time_is_ended() {
        let (handle, ended) = stubborn();
        let grace = Duration::from_millis(20);
        assert!(handle.stop_within(grace, Duration::from_secs(10)).await);
        assert!(ended.load(Ordering::SeqCst), "its task is gone");

        // Giving up on `stop` ends the task too.
        let (handle, ended) = stubborn();
        assert!(tokio::time::timeout(grace, handle.stop()).await.is_err());
        for _ in 0..1_000 {
            if ended.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("the task was left running");
    }
}
