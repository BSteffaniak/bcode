//! A plugin's one provider runtime: started by the first operation needing it, closed for good
//! by a release.

use crate::{ProviderRuntime, ProviderRuntimeError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

/// Holds a started runtime. A failed start is not kept: the next operation tries again.
#[derive(Debug)]
pub struct RetainedRuntime {
    /// Whether the plugin was released. Held while starting, so concurrent first operations
    /// start one runtime and none starts after a release.
    released: Mutex<bool>,
    runtime: OnceLock<ProviderRuntime>,
    start: fn() -> Result<ProviderRuntime, ProviderRuntimeError>,
}

impl Default for RetainedRuntime {
    fn default() -> Self {
        Self::starting_with(ProviderRuntime::new)
    }
}

impl RetainedRuntime {
    /// A runtime started with `start`, for tests of a start that fails.
    #[must_use]
    pub const fn starting_with(
        start: fn() -> Result<ProviderRuntime, ProviderRuntimeError>,
    ) -> Self {
        Self {
            released: Mutex::new(false),
            runtime: OnceLock::new(),
            start,
        }
    }

    /// The runtime, started when none is running yet.
    ///
    /// A runtime released after it started is still returned; it refuses new work itself.
    ///
    /// # Errors
    ///
    /// Returns why the runtime could not start now, or
    /// [`ProviderRuntimeError::ShuttingDown`] when it was released before it ever did.
    pub fn get(&self) -> Result<&ProviderRuntime, ProviderRuntimeError> {
        if let Some(runtime) = self.runtime.get() {
            return Ok(runtime);
        }
        let released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        if self.runtime.get().is_none() && !*released {
            let _ = self.runtime.set((self.start)()?);
        }
        drop(released);
        self.runtime.get().ok_or(ProviderRuntimeError::ShuttingDown)
    }

    /// Run `work`, which may block (on a process, a file or the host's answer), on a thread of
    /// the runtime, so that neither the host's executor nor the runtime's own tasks wait for it.
    ///
    /// Work an abandoned call left running is still awaited by [`Self::release`].
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::get`] and [`ProviderRuntime::execute`]; work that panicked
    /// is [`ProviderRuntimeError::TaskDropped`].
    pub async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ProviderRuntimeError> {
        self.get()?
            .execute(async move { tokio::task::spawn_blocking(work).await })
            .await?
            .map_err(|_| ProviderRuntimeError::TaskDropped)
    }

    /// Refuse to start a runtime from now on, and await the release of a started one as
    /// [`ProviderRuntime::shutdown_async`] does. Repeating it acknowledges a finished release.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`ProviderRuntime::shutdown_async`]; none when no runtime started.
    ///
    /// # Panics
    ///
    /// Panics as [`ProviderRuntime::shutdown_async`] does.
    pub async fn release(&self, timeout: Duration) -> Result<(), ProviderRuntimeError> {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        match self.runtime.get() {
            Some(runtime) => runtime.shutdown_async(timeout).await,
            None => Ok(()),
        }
    }

    /// Run `work`, which ends what the plugin's operations left behind, on a started runtime,
    /// then [`Self::release`] it.
    ///
    /// No runtime is started for it: a plugin that never ran an operation left nothing behind.
    /// After an earlier release has requested shutdown, `work` is not run. `timeout` bounds only
    /// the release, not `work`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::run_blocking`], except
    /// [`ProviderRuntimeError::ShuttingDown`], and of [`Self::release`]. The runtime is released
    /// even when `work` panicked.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::release`] does.
    pub async fn release_after(
        &self,
        work: impl FnOnce() + Send + 'static,
        timeout: Duration,
    ) -> Result<(), ProviderRuntimeError> {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        let ended = if self.runtime.get().is_some() {
            match self.run_blocking(work).await {
                Err(ProviderRuntimeError::ShuttingDown) => Ok(()),
                ended => ended,
            }
        } else {
            Ok(())
        };
        self.release(timeout).await?;
        ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const WAIT: Duration = Duration::from_secs(5);

    fn unexpected() -> Result<ProviderRuntime, ProviderRuntimeError> {
        panic!("a released plugin starts no runtime")
    }

    fn host() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn a_failed_start_is_retried_by_the_next_operation() {
        static FAILED: AtomicBool = AtomicBool::new(false);
        let retained = RetainedRuntime::starting_with(|| {
            if FAILED.swap(true, Ordering::SeqCst) {
                ProviderRuntime::new()
            } else {
                Err(ProviderRuntimeError::StartupDropped)
            }
        });
        assert!(matches!(
            retained.get(),
            Err(ProviderRuntimeError::StartupDropped)
        ));
        let started = retained.get().expect("one failed start is not permanent");
        assert!(std::ptr::eq(started, retained.get().unwrap()));
    }

    #[test]
    fn concurrent_first_operations_start_one_runtime() {
        static STARTS: AtomicUsize = AtomicUsize::new(0);
        let retained = RetainedRuntime::starting_with(|| {
            STARTS.fetch_add(1, Ordering::SeqCst);
            ProviderRuntime::new()
        });
        let together = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    together.wait();
                    assert!(retained.get().is_ok());
                });
            }
        });
        assert_eq!(STARTS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_release_before_any_operation_leaves_nothing_to_start() {
        let retained = RetainedRuntime::starting_with(unexpected);
        host().block_on(retained.release(WAIT)).unwrap();
        assert!(matches!(
            retained.get(),
            Err(ProviderRuntimeError::ShuttingDown)
        ));
    }

    #[test]
    fn a_release_ends_what_operations_left_behind_once_and_starts_nothing() {
        let ends = std::sync::Arc::new(AtomicUsize::new(0));
        let end = || {
            let ends = std::sync::Arc::clone(&ends);
            move || {
                ends.fetch_add(1, Ordering::SeqCst);
            }
        };
        let unused = RetainedRuntime::starting_with(unexpected);
        host().block_on(unused.release_after(end(), WAIT)).unwrap();
        assert_eq!(ends.load(Ordering::SeqCst), 0);
        let used = RetainedRuntime::default();
        host().block_on(async {
            used.run_blocking(|| ()).await.unwrap();
            used.release_after(end(), WAIT).await.unwrap();
            used.release_after(end(), WAIT).await.unwrap();
        });
        assert_eq!(ends.load(Ordering::SeqCst), 1);
        let failing = RetainedRuntime::default();
        host().block_on(async {
            failing.run_blocking(|| ()).await.unwrap();
            let failed = failing
                .release_after(|| panic!("a failing end"), WAIT)
                .await;
            assert!(matches!(failed, Err(ProviderRuntimeError::TaskDropped)));
            let refused = failing.run_blocking(|| ()).await;
            assert!(matches!(refused, Err(ProviderRuntimeError::ShuttingDown)));
        });
    }

    #[test]
    fn blocking_work_runs_side_by_side_and_reports_a_panic() {
        let retained = RetainedRuntime::default();
        let together = std::sync::Arc::new(Barrier::new(2));
        let meet = || {
            let together = std::sync::Arc::clone(&together);
            retained.run_blocking(move || {
                together.wait();
            })
        };
        let (first, second) = host().block_on(async { tokio::join!(meet(), meet()) });
        first.unwrap();
        second.unwrap();
        let panicked = host().block_on(retained.run_blocking(|| panic!("a failing operation")));
        assert!(matches!(panicked, Err(ProviderRuntimeError::TaskDropped)));
    }

    #[test]
    fn a_release_waits_for_blocking_work_of_an_abandoned_call() {
        let retained = RetainedRuntime::default();
        let (started, running) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let (ended, end) = std::sync::mpsc::channel();
        let mut call = Box::pin(retained.run_blocking(move || {
            started.send(()).unwrap();
            let _ = finished.recv();
            ended.send(()).unwrap();
        }));
        let host = host();
        host.block_on(async {
            assert!(
                std::future::poll_fn(|context| {
                    std::task::Poll::Ready(call.as_mut().poll(context).is_pending())
                })
                .await
            );
        });
        running.recv().unwrap();
        drop(call);
        finish.send(()).unwrap();
        host.block_on(retained.release(WAIT)).unwrap();
        end.try_recv().expect("the release waited for the work");
        assert!(matches!(
            host.block_on(retained.run_blocking(|| ())),
            Err(ProviderRuntimeError::ShuttingDown)
        ));
    }

    #[test]
    fn a_released_runtime_ends_its_work_and_is_not_replaced() {
        let retained = RetainedRuntime::default();
        let host = host();
        let task = retained.get().unwrap().spawn(std::future::pending::<()>());
        host.block_on(retained.release(WAIT)).unwrap();
        assert!(task.is_finished());
        assert!(
            host.block_on(retained.get().unwrap().spawn(async {}))
                .is_err()
        );
        // A repeated release acknowledges the finished shutdown.
        host.block_on(retained.release(WAIT)).unwrap();
    }
}
