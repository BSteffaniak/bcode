//! What the plugins of an embedded agent may ask of their host.
//!
//! A tool has the artifacts, input and exchanges its runtime scope answers. Its only nested
//! service is `read-admission/v1`, for the paths its own call found. A model provider has custody of its own credentials.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bcode_agent_runtime::InvocationScope;
use bcode_plugin_sdk::definition::invocation_services::{
    Artifact, Exchange, HostAnswer, InvocationHost,
};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome, read_admission};
use bcode_tool::admission::read_admission as contract;
use bcode_tool::{
    ToolArtifactWriteResolution, ToolExchangeResolution, ToolInvocationInputResolution,
    ToolInvocationServiceRequest, ToolInvocationServiceResolution,
};
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinHandle};

/// Answers one plugin invocation within `scope`. The work runs on the application's own
/// runtime, whatever thread polls the plugin.
pub struct ScopeHost {
    scope: InvocationScope,
    runtime: Handle,
    /// The call and the policy that judged it, unless the application authorizes calls itself.
    judged: Option<Arc<crate::JudgedCall>>,
    asked: AtomicU64,
}

impl ScopeHost {
    pub fn new(scope: InvocationScope, runtime: Handle, judged: Option<crate::JudgedCall>) -> Self {
        Self {
            scope,
            runtime,
            judged: judged.map(Arc::new),
            asked: AtomicU64::new(0),
        }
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

/// Answer which of the paths that a call found it may read, by the policy that judged the call.
async fn admit_reads((policy, judged): &crate::JudgedCall, call: &NestedCall) -> ServiceOutcome {
    let paths = match read_admission::requested(call) {
        Ok(paths) => paths,
        Err(refusal) => return refusal,
    };
    let readable = policy.readable_paths(judged, &paths).await;
    read_admission::answer(paths.len(), readable.ok().flatten())
}

/// Ask the application, which authorizes calls itself, through its own service router.
async fn ask_application(
    scope: &InvocationScope,
    request_id: String,
    call: &NestedCall,
) -> ServiceOutcome {
    let paths = match read_admission::requested(call) {
        Ok(paths) => paths,
        Err(refusal) => return refusal,
    };
    let asked = paths.len();
    let resolution = scope
        .invoke_service(ToolInvocationServiceRequest {
            invocation_id: scope.invocation_id().to_owned(),
            request_id,
            route_id: None,
            interface_id: contract::INTERFACE_ID_STR.to_owned(),
            operation: contract::OP_SELECT.as_str().to_owned(),
            payload: serde_json::json!({ "paths": paths }),
        })
        .await;
    match resolution {
        ToolInvocationServiceResolution::Responded { payload } => {
            let selection = serde_json::from_value::<contract::ReadSelection>(payload);
            read_admission::answer(asked, selection.ok().map(|selection| selection.readable))
        }
        ToolInvocationServiceResolution::Cancelled => ServiceOutcome::Cancelled,
        ToolInvocationServiceResolution::Unsupported => ServiceOutcome::Unsupported,
        ToolInvocationServiceResolution::Failed { code, message } => {
            ServiceOutcome::failed(code, message)
        }
    }
}

impl InvocationHost for ScopeHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        if !call.names::<contract::client::SelectEndpoint>() {
            return Box::pin(std::future::ready(ServiceOutcome::Unsupported));
        }
        let scope = self.scope.clone();
        let judged = self.judged.clone();
        let request_id = format!("read-{}", self.asked.fetch_add(1, Ordering::Relaxed));
        let mut answered = Awaited(self.runtime.spawn(async move {
            match judged {
                Some(judged) => admit_reads(&judged, &call).await,
                None => ask_application(&scope, request_id, &call).await,
            }
        }));
        Box::pin(async move {
            (&mut answered.0)
                .await
                .unwrap_or_else(|error| ServiceOutcome::failed(FAILED, unresolved(error)))
        })
    }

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
    use bcode_agent_runtime::{
        InvocationCapabilities, InvocationCapabilityFuture, InvocationServiceRouter,
        TurnGeneration, TurnScope,
    };

    #[tokio::test]
    async fn an_embedded_tool_may_only_ask_which_paths_it_may_read() {
        let turn = TurnScope::without_events("turn", TurnGeneration::new(0));
        let scope = InvocationScope::new(turn, "call");
        let host = ScopeHost::new(scope, Handle::current(), None);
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

    /// An application that lets the first path be read.
    struct First;

    impl InvocationServiceRouter for First {
        fn invoke(
            &self,
            request: ToolInvocationServiceRequest,
        ) -> InvocationCapabilityFuture<'_, ToolInvocationServiceResolution> {
            assert_eq!(request.invocation_id, "call");
            let asked = request.payload["paths"].as_array().expect("paths").len();
            let readable = (0..asked).map(|index| index == 0).collect::<Vec<_>>();
            Box::pin(std::future::ready(
                ToolInvocationServiceResolution::Responded {
                    payload: serde_json::json!({ "readable": readable }),
                },
            ))
        }
    }

    #[tokio::test]
    async fn an_application_that_authorizes_calls_itself_answers_itself() {
        use contract::client::{SelectEndpoint, SelectRequest};
        let ask = async |capabilities: InvocationCapabilities, paths: &[&str]| {
            let turn = TurnScope::with_capabilities(
                "turn",
                TurnGeneration::new(0),
                Arc::new(crate::DiscardingSdkTurnEventSink),
                capabilities,
            );
            let scope = InvocationScope::new(turn, "call");
            let host = ScopeHost::new(scope, Handle::current(), None);
            let paths = paths.iter().map(|path| (*path).to_owned()).collect();
            let call = NestedCall::new::<SelectEndpoint>(&SelectRequest { paths });
            host.call_service(call.expect("a call")).await
        };
        let application = || InvocationCapabilities::default().with_service_router(Arc::new(First));
        assert_eq!(
            ask(application(), &["/a", "/b"]).await,
            ServiceOutcome::answer::<SelectEndpoint>(&contract::ReadSelection {
                readable: vec![true, false],
            })
        );
        assert!(matches!(
            ask(application(), &["relative"]).await,
            ServiceOutcome::Failed { code, .. } if code == "invalid_request"
        ));
        assert_eq!(
            ask(InvocationCapabilities::default(), &["/a"]).await,
            ServiceOutcome::Unsupported
        );
    }
}
