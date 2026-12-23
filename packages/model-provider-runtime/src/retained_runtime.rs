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

    /// Refuse to start a runtime from now on, and await the release of a started one as
    /// [`ProviderRuntime::shutdown_async`] does. Repeating it acknowledges a finished release.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`ProviderRuntime::shutdown_async`]; none when no runtime started.
    pub async fn release(&self, timeout: Duration) -> Result<(), ProviderRuntimeError> {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        match self.runtime.get() {
            Some(runtime) => runtime.shutdown_async(timeout).await,
            None => Ok(()),
        }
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
