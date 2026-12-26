//! Running triggers and how they are stopped.

use std::future::Future;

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
    done: watch::Receiver<bool>,
    task: Option<JoinHandle<Result<(), TriggerError>>>,
}

impl TriggerHandle {
    /// Run `trigger` on its own task. It receives a [`StopSignal`] and should return `Ok(())`
    /// soon after a stop is requested; returning an error asks the supervisor to restart it
    /// with backoff, and returning `Ok(())` on its own marks the binding finished.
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
        let (finished, done) = watch::channel(false);
        let future = trigger(StopSignal(stopped));
        let task = tokio::spawn(async move {
            let result = future.await;
            finished.send_replace(true);
            result
        });
        Self {
            stop,
            done,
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

    /// Whether the trigger's task has ended.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        *self.done.borrow()
    }

    /// Resolves when the trigger's task ends.
    pub(crate) fn finished(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut done = self.done.clone();
        async move {
            let _ = done.wait_for(|done| *done).await;
        }
    }

    /// Ask the trigger to stop and wait for it. Dropping this future once it has started
    /// waiting leaves the task running rather than aborting it.
    ///
    /// # Errors
    ///
    /// * The trigger's own failure, or [`TriggerError::Failed`] when its task panicked.
    pub async fn stop(mut self) -> Result<(), TriggerError> {
        self.stop.send_replace(true);
        self.join().await
    }

    /// Wait for the trigger's result.
    pub(crate) async fn join(&mut self) -> Result<(), TriggerError> {
        match self.task.take() {
            Some(task) => match task.await {
                Ok(result) => result,
                Err(error) => Err(TriggerError::Failed(format!("trigger task ended: {error}"))),
            },
            None => Ok(()),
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
