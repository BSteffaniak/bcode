//! What the plugins of an embedded agent may ask of their host.
//!
//! A tool has the artifacts, input and exchanges its runtime scope answers and no nested
//! services. A model provider has custody of its own credentials.

use std::future::Future;
use std::time::Duration;

use bcode_agent_runtime::InvocationScope;
use bcode_plugin_sdk::definition::invocation_services::{
    Artifact, Exchange, HostAnswer, InvocationHost,
};
#[cfg(feature = "config")]
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_tool::{
    ToolArtifactWriteResolution, ToolExchangeResolution, ToolInvocationInputResolution,
};
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinHandle};

/// Answers one plugin invocation within `scope`. The work runs on the application's own
/// runtime, whatever thread polls the plugin.
pub struct ScopeHost {
    scope: InvocationScope,
    runtime: Handle,
}

impl ScopeHost {
    pub const fn new(scope: InvocationScope, runtime: Handle) -> Self {
        Self { scope, runtime }
    }

    /// Run `work` to its end, also when its answer is no longer awaited.
    fn complete<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
        failed: impl FnOnce(JoinError) -> T + Send + 'static,
    ) -> HostAnswer<T> {
        let work = self.runtime.spawn(work);
        Box::pin(async move { work.await.unwrap_or_else(failed) })
    }
}

/// Ends the task when its answer is no longer awaited.
struct Awaited<T>(JoinHandle<T>);

impl<T> Drop for Awaited<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const FAILED: &str = "host_task_failed";

/// What the plugin is told; the panic itself stays with the host.
fn unresolved(_: JoinError) -> String {
    "the host task ended without an answer; effects may be unresolved".to_owned()
}

impl InvocationHost for ScopeHost {
    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        let scope = self.scope.clone();
        self.complete(
            async move {
                let request = artifact.into_request(scope.invocation_id().to_owned());
                scope.write_artifact(request).await
            },
            |error| ToolArtifactWriteResolution::Failed {
                code: FAILED.to_owned(),
                message: unresolved(error),
            },
        )
    }

    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        let scope = self.scope.clone();
        let mut received = Awaited(self.runtime.spawn(async move {
            let receive = scope.receive_input();
            match timeout {
                Some(timeout) => tokio::time::timeout(timeout, receive)
                    .await
                    .unwrap_or(ToolInvocationInputResolution::TimedOut),
                None => receive.await,
            }
        }));
        Box::pin(async move {
            (&mut received.0)
                .await
                .unwrap_or_else(|error| ToolInvocationInputResolution::Failed {
                    code: FAILED.to_owned(),
                    message: unresolved(error),
                })
        })
    }

    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        let scope = self.scope.clone();
        self.complete(
            async move {
                let request = exchange.into_request(scope.invocation_id().to_owned());
                scope.request_exchange(request).await
            },
            |error| ToolExchangeResolution::Failed {
                code: FAILED.to_owned(),
                message: unresolved(error),
            },
        )
    }
}

/// Answers one turn of the provider plugin `caller_plugin_id`.
#[cfg(feature = "config")]
pub struct ProviderHost {
    invoker: crate::PluginModelProviderInvoker,
    caller_plugin_id: String,
    runtime: Handle,
}

#[cfg(feature = "config")]
impl ProviderHost {
    pub const fn new(
        invoker: crate::PluginModelProviderInvoker,
        caller_plugin_id: String,
        runtime: Handle,
    ) -> Self {
        Self {
            invoker,
            caller_plugin_id,
            runtime,
        }
    }
}

#[cfg(feature = "config")]
impl InvocationHost for ProviderHost {
    /// Custody works on the blocking pool, and is completed also when the turn no longer
    /// waits: a rotated credential that is not stored loses the sign-in.
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        let invoker = self.invoker.clone();
        let caller_plugin_id = self.caller_plugin_id.clone();
        let work = self
            .runtime
            .spawn_blocking(move || invoker.answer_provider_auth(&caller_plugin_id, &call));
        Box::pin(async move {
            work.await
                .unwrap_or_else(|error| ServiceOutcome::failed(FAILED, unresolved(error)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_agent_runtime::{TurnGeneration, TurnScope};
    use bcode_plugin_sdk::{NestedCall, ServiceOutcome};

    #[tokio::test]
    async fn an_embedded_tool_has_no_nested_services() {
        let turn = TurnScope::without_events("turn", TurnGeneration::new(0));
        let scope = InvocationScope::new(turn, "call");
        let host = ScopeHost::new(scope, Handle::current());
        for (interface_id, operation) in [
            ("judgement-application/v1", "optional-judge"),
            ("session-derivation/v1", "snapshot"),
        ] {
            let call = NestedCall {
                interface_id: interface_id.to_owned(),
                operation: operation.to_owned(),
                request: Vec::new(),
            };
            assert_eq!(host.call_service(call).await, ServiceOutcome::Unsupported);
        }
    }
}
