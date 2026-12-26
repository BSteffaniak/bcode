//! Service invocations a plugin holds open until it has something to answer.
//!
//! A held invocation is a bounded long poll that replaces frequent short ones. It is mostly idle,
//! so it is admitted through its own bounded lane and never occupies global or per-session
//! capacity reserved for tool, model or query work. Only plugins that run without a concurrency
//! limit may hold one: an exclusive plugin's single worker, or one of a limited plugin's declared
//! slots, would otherwise be taken from the very call that ends the wait.
//!
//! Reserving a place never waits. A caller refused one asks the plugin not to wait instead.
//!
//! Deactivating the runtime closes the lane and cancels every held invocation before plugins are
//! deactivated, so a wait never holds plugin shutdown.

use std::sync::Arc;

use bcode_plugin_sdk::ServiceResponse;
use tokio::sync::watch;

use crate::{
    PluginExecutorHandle, PluginExecutorKind, PluginInvocationClass, PluginInvocationScope,
    PluginLoadError, PluginResourceLimiter, PluginResourcePermit, PluginRuntimeHost,
};

/// Invocations one runtime holds open at most, across all plugins.
///
/// Each occupies one sleeping thread of the host's blocking pool while it waits. The bound leaves
/// most of that pool (512 threads by default) to other work. The daemon admits no more live tool
/// queues than this, so each of them can hold its drain.
pub const MAX_HELD_INVOCATIONS: usize = 128;

/// The runtime's lane for held invocations.
#[derive(Debug)]
pub struct HeldInvocations {
    limiter: PluginResourceLimiter,
    closed: watch::Sender<bool>,
}

impl Default for HeldInvocations {
    fn default() -> Self {
        Self {
            limiter: PluginResourceLimiter::new(MAX_HELD_INVOCATIONS, MAX_HELD_INVOCATIONS),
            closed: watch::Sender::new(false),
        }
    }
}

impl HeldInvocations {
    /// Reject new held invocations and cancel every open one.
    pub fn close(&self) {
        self.limiter.close();
        self.closed.send_replace(true);
    }
}

/// A place in the lane for one held invocation of one plugin.
#[derive(Debug)]
pub struct HeldInvocationPlace {
    executor: Arc<PluginExecutorHandle>,
    permit: PluginResourcePermit,
    closed: watch::Receiver<bool>,
}

impl HeldInvocationPlace {
    /// Invoke a service operation the plugin may hold open. Dropping the future cancels it.
    ///
    /// # Errors
    ///
    /// Returns an error when the invocation fails or the runtime is shutting down.
    pub async fn invoke(
        self,
        interface_id: impl Into<String> + Send,
        operation: impl Into<String> + Send,
        payload: Vec<u8>,
        scope: PluginInvocationScope,
    ) -> Result<ServiceResponse, PluginLoadError> {
        let Self {
            executor,
            permit,
            mut closed,
        } = self;
        let invocation = Box::pin(executor.invoke_service_scoped(
            interface_id.into(),
            operation.into(),
            payload,
            PluginInvocationClass::Service,
            scope,
            None,
            None,
            Arc::new(permit),
            None,
        ));
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => {
                Err(PluginLoadError::PluginNotLoaded(executor.manifest.id.clone()))
            }
            response = invocation => response,
        }
    }
}

impl PluginRuntimeHost {
    /// Reserve a place to hold one invocation of `plugin_id` open, without waiting for one.
    ///
    /// `None` when the plugin is not loaded or declares a concurrency limit, when
    /// [`MAX_HELD_INVOCATIONS`] are open, and when the runtime is shutting down. The caller then
    /// invokes the operation the ordinary way, asking the plugin not to wait.
    #[must_use]
    pub fn reserve_held_invocation(&self, plugin_id: &str) -> Option<HeldInvocationPlace> {
        let executor = Arc::clone(self.executors.get(plugin_id)?);
        if !matches!(executor.executor, PluginExecutorKind::Concurrent(_, None)) {
            return None;
        }
        let lane = &self.held_invocations;
        let global = Arc::clone(&lane.limiter.global).try_acquire_owned().ok()?;
        Some(HeldInvocationPlace {
            executor,
            permit: PluginResourcePermit {
                _global: global,
                _session: None,
                plugin: None,
                wait_ms: 0,
                active_global: MAX_HELD_INVOCATIONS
                    .saturating_sub(lane.limiter.global.available_permits()),
                active_session: None,
            },
            closed: lane.closed.subscribe(),
        })
    }
}

#[cfg(test)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "a runtime and its places live as long as their test"
)]
mod tests {
    use super::*;
    use crate::{
        LoadedPlugin, LoadedPluginBackend, PluginConcurrencyConfig, PluginHost,
        ResolvedPluginConfig, test_backend,
    };
    use std::time::Duration;

    const PLUGIN: &str = "hold-test";

    /// `hold` answers once it is cancelled, everything else at once.
    fn service(invocation: &mut test_backend::TestInvocation<'_>) -> ServiceResponse {
        if invocation.context.request.operation == "hold" {
            let _ = invocation
                .context
                .cancellation
                .wait_cancelled(Duration::from_secs(60));
        }
        ServiceResponse::json(&()).unwrap()
    }

    fn runtime(concurrency: PluginConcurrencyConfig) -> PluginRuntimeHost {
        let mut manifest = crate::tests::test_manifest(PLUGIN);
        manifest.concurrency = concurrency;
        let mut host = PluginHost::default();
        host.activate_plugin(LoadedPlugin {
            config: ResolvedPluginConfig::default(),
            manifest,
            backend: LoadedPluginBackend::Test(test_backend::TestBackend {
                activate: || 0,
                deactivate: || 0,
                register_commands: None,
                register_auth_providers: None,
                invoke: service,
                handle_event: |_| 0,
            }),
        })
        .unwrap();
        PluginRuntimeHost::from(host)
    }

    fn hold(
        runtime: &PluginRuntimeHost,
    ) -> tokio::task::JoinHandle<Result<ServiceResponse, PluginLoadError>> {
        let place = runtime.reserve_held_invocation(PLUGIN).expect("a place");
        tokio::spawn(place.invoke(PLUGIN, "hold", Vec::new(), session()))
    }

    fn session() -> PluginInvocationScope {
        PluginInvocationScope::session("session")
    }

    #[tokio::test]
    async fn only_plugins_without_a_concurrency_limit_may_hold() {
        for limited in [
            PluginConcurrencyConfig::Exclusive,
            PluginConcurrencyConfig::Limited { max: 8 },
        ] {
            assert!(runtime(limited).reserve_held_invocation(PLUGIN).is_none());
        }
        let runtime = runtime(PluginConcurrencyConfig::Concurrent);
        assert!(runtime.reserve_held_invocation("unknown").is_none());
        assert!(runtime.reserve_held_invocation(PLUGIN).is_some());
    }

    #[tokio::test]
    async fn held_invocations_are_bounded_and_leave_ordinary_capacity_alone() {
        let runtime = runtime(PluginConcurrencyConfig::Concurrent);
        let held: Vec<_> = (0..MAX_HELD_INVOCATIONS).map(|_| hold(&runtime)).collect();
        assert!(runtime.reserve_held_invocation(PLUGIN).is_none());
        // Far more than one session's ordinary slots are held by this session.
        runtime
            .invoke_service_scoped(PLUGIN, PLUGIN, "answer", Vec::new(), session())
            .await
            .expect("ordinary call");

        // Dropping an invocation cancels it and frees its place.
        for held in held {
            held.abort();
            assert!(held.await.unwrap_err().is_cancelled());
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while runtime.reserve_held_invocation(PLUGIN).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a freed place");
    }

    #[tokio::test]
    async fn deactivation_ends_held_invocations_and_refuses_new_ones() {
        let runtime = runtime(PluginConcurrencyConfig::Concurrent);
        let held = hold(&runtime);
        let unused = runtime.reserve_held_invocation(PLUGIN).expect("a place");
        tokio::time::timeout(Duration::from_secs(30), runtime.deactivate_all())
            .await
            .expect("a held invocation must not hold deactivation")
            .unwrap();
        assert!(held.await.unwrap().is_err());
        assert!(runtime.reserve_held_invocation(PLUGIN).is_none());
        assert!(
            unused
                .invoke(PLUGIN, "answer", Vec::new(), session())
                .await
                .is_err()
        );
    }
}
