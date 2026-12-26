//! The artifacts, input and exchanges of an embedded plugin tool, answered by the
//! capabilities of its runtime scope. It has no nested services.

use std::future::Future;
use std::time::Duration;

use bcode_agent_runtime::InvocationScope;
use bcode_plugin_sdk::definition::invocation_services::{
    Artifact, Exchange, HostAnswer, InvocationHost,
};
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
