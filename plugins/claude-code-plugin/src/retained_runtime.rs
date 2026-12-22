//! The plugin's one runtime: started by the first operation needing it, closed for good by a
//! release.

use bcode_model_provider_runtime::{ProviderRuntime, ProviderRuntimeError};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Holds a started runtime. A failed start is not kept: the next operation tries again.
#[derive(Debug, Default)]
pub struct RetainedRuntime {
    /// Whether the plugin was released. Held while starting, so concurrent first operations
    /// start one runtime and none starts after a release.
    released: Mutex<bool>,
    runtime: OnceLock<ProviderRuntime>,
}

impl RetainedRuntime {
    /// The runtime, started with `start` when none is running yet.
    ///
    /// `None` when it cannot start now, or when the plugin was released before it ever did. A
    /// runtime released after it started is still returned; it refuses new work itself.
    pub fn get_or_start(
        &self,
        start: impl FnOnce() -> Result<ProviderRuntime, ProviderRuntimeError>,
    ) -> Option<&ProviderRuntime> {
        if let Some(runtime) = self.runtime.get() {
            return Some(runtime);
        }
        let released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        if self.runtime.get().is_none() && !*released {
            let _ = self.runtime.set(start().ok()?);
        }
        drop(released);
        self.runtime.get()
    }

    /// Refuse to start a runtime from now on, and return the started one for its shutdown.
    pub fn release(&self) -> Option<&ProviderRuntime> {
        *self.released.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.runtime.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn a_failed_start_is_retried_by_the_next_operation() {
        let retained = RetainedRuntime::default();
        assert!(
            retained
                .get_or_start(|| Err(ProviderRuntimeError::StartupDropped))
                .is_none()
        );
        let started = retained.get_or_start(ProviderRuntime::new);
        assert!(started.is_some(), "one failed start is not permanent");
        let kept = retained.get_or_start(|| panic!("a started runtime is kept"));
        assert!(std::ptr::eq(started.unwrap(), kept.unwrap()));
    }

    #[test]
    fn concurrent_first_operations_start_one_runtime() {
        let retained = RetainedRuntime::default();
        let starts = AtomicUsize::new(0);
        let together = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    together.wait();
                    let runtime = retained.get_or_start(|| {
                        starts.fetch_add(1, Ordering::SeqCst);
                        ProviderRuntime::new()
                    });
                    assert!(runtime.is_some());
                });
            }
        });
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_release_before_any_operation_leaves_nothing_to_start() {
        let retained = RetainedRuntime::default();
        assert!(retained.release().is_none());
        assert!(
            retained
                .get_or_start(|| panic!("a released plugin starts no runtime"))
                .is_none()
        );
    }

    #[test]
    fn a_released_runtime_refuses_work_and_is_not_replaced() {
        let retained = RetainedRuntime::default();
        retained.get_or_start(ProviderRuntime::new).unwrap();
        let wait = Duration::from_secs(5);
        retained.release().unwrap().shutdown(wait).unwrap();
        let runtime = retained
            .get_or_start(|| panic!("a released plugin starts no runtime"))
            .unwrap();
        let host = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(host.block_on(runtime.spawn(async {})).is_err());
        // A repeated release acknowledges the finished shutdown.
        retained.release().unwrap().shutdown(wait).unwrap();
    }
}
