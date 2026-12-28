//! What the plugins of an embedded agent may ask of their host.
//!
//! A tool has the artifacts, input, exchanges and typed services its runtime scope answers; the
//! application's [`InvocationServiceRouter`](bcode_agent_runtime::InvocationServiceRouter)
//! serves the services. Which paths a call may read is for whoever authorized the call to say:
//! the policy that judged it, or an application that authorizes calls itself. A model provider
//! has custody of its own credentials.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bcode_agent_runtime::InvocationScope;
use bcode_plugin_sdk::definition::invocation_services::{
    Artifact, Exchange, HostAnswer, InvocationHost,
};
use bcode_plugin_sdk::{
    NestedCall, ServiceOutcome, decode_endpoint_response_payload, read_admission,
};
use bcode_tool::admission::read_admission as contract;
use bcode_tool::admission::read_admission::client::SelectEndpoint;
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
    /// The call and the policy that judged it, unless the application authorizes calls itself.
    judged: Option<Arc<crate::JudgedCall>>,
}

impl ScopeHost {
    pub fn new(scope: InvocationScope, runtime: Handle, judged: Option<crate::JudgedCall>) -> Self {
        Self {
            scope,
            runtime,
            judged: judged.map(Arc::new),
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

/// Ask the application, which authorizes calls itself. Only an answer for each path that `call`
/// asks for says that one may be read.
async fn ask_application(scope: &InvocationScope, call: NestedCall) -> ServiceOutcome {
    let asked = match read_admission::requested(&call) {
        Ok(paths) => paths.len(),
        Err(refusal) => return refusal,
    };
    match scope.invoke_service(call).await {
        ServiceOutcome::Responded { response } => {
            let selection = decode_endpoint_response_payload::<SelectEndpoint>(&response);
            read_admission::answer(asked, selection.ok().map(|selection| selection.readable))
        }
        unanswered => unanswered,
    }
}

impl ScopeHost {
    /// Answer which paths the invocation's own call may read.
    fn admit(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        if !call.names::<SelectEndpoint>() {
            return Box::pin(std::future::ready(ServiceOutcome::Unsupported));
        }
        let scope = self.scope.clone();
        let judged = self.judged.clone();
        let mut answered = Awaited(self.runtime.spawn(async move {
            match judged {
                Some(judged) => admit_reads(&judged, &call).await,
                None => ask_application(&scope, call).await,
            }
        }));
        Box::pin(async move {
            (&mut answered.0)
                .await
                .unwrap_or_else(|error| ServiceOutcome::failed(FAILED, unresolved(error)))
        })
    }
}

impl InvocationHost for ScopeHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        if call.interface_id == contract::INTERFACE_ID_STR {
            return self.admit(call);
        }
        let scope = self.scope.clone();
        self.complete(async move { scope.invoke_service(call).await }, |error| {
            ServiceOutcome::failed(FAILED, unresolved(error))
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
    use bcode_tool::admission::read_admission::client::SelectRequest;

    fn host(capabilities: InvocationCapabilities, judged: Option<crate::JudgedCall>) -> ScopeHost {
        let turn = TurnScope::with_capabilities(
            "turn",
            TurnGeneration::new(0),
            Arc::new(crate::DiscardingSdkTurnEventSink),
            capabilities,
        );
        ScopeHost::new(
            InvocationScope::new(turn, "call"),
            Handle::current(),
            judged,
        )
    }

    fn select(paths: &[&str]) -> NestedCall {
        let paths = paths.iter().map(|path| (*path).to_owned()).collect();
        NestedCall::new::<SelectEndpoint>(&SelectRequest { paths }).expect("a call")
    }

    /// An application that lets the first path be read, and answers any other operation with
    /// its own request.
    struct First;

    impl InvocationServiceRouter for First {
        fn invoke(
            &self,
            invocation_id: &str,
            call: NestedCall,
        ) -> InvocationCapabilityFuture<'_, ServiceOutcome> {
            assert_eq!(invocation_id, "call");
            let outcome = if let Some(SelectRequest { paths }) = call.read::<SelectEndpoint>() {
                ServiceOutcome::answer::<SelectEndpoint>(&contract::ReadSelection {
                    readable: (0..paths.len()).map(|index| index == 0).collect(),
                })
            } else {
                ServiceOutcome::Responded {
                    response: call.request,
                }
            };
            Box::pin(std::future::ready(outcome))
        }
    }

    /// An application whose answers are always `0`.
    struct Always(ServiceOutcome);

    impl InvocationServiceRouter for Always {
        fn invoke(&self, _: &str, _: NestedCall) -> InvocationCapabilityFuture<'_, ServiceOutcome> {
            Box::pin(std::future::ready(self.0.clone()))
        }
    }

    fn application(router: impl InvocationServiceRouter + 'static) -> InvocationCapabilities {
        InvocationCapabilities::default().with_service_router(Arc::new(router))
    }

    #[tokio::test]
    async fn an_application_serves_any_service_to_its_tools() {
        let call = NestedCall {
            interface_id: "example.application/v1".to_owned(),
            operation: "echo".to_owned(),
            request: b"request".to_vec(),
        };
        let echoed = ServiceOutcome::Responded {
            response: b"request".to_vec(),
        };
        let served = host(application(First), None);
        assert_eq!(served.call_service(call.clone()).await, echoed);
        let unserved = host(InvocationCapabilities::default(), None);
        assert_eq!(
            unserved.call_service(call).await,
            ServiceOutcome::Unsupported
        );
    }

    #[tokio::test]
    async fn an_application_that_authorizes_calls_itself_says_what_may_be_read() {
        let served = host(application(First), None);
        assert_eq!(
            served.call_service(select(&["/a", "/b"])).await,
            ServiceOutcome::answer::<SelectEndpoint>(&contract::ReadSelection {
                readable: vec![true, false],
            })
        );
        assert!(matches!(
            served.call_service(select(&["relative"])).await,
            ServiceOutcome::Failed { code, .. } if code == "invalid_request"
        ));
        let mut other = select(&["/a"]);
        other.operation = "other".to_owned();
        assert_eq!(
            served.call_service(other).await,
            ServiceOutcome::Unsupported
        );
    }

    #[tokio::test]
    async fn without_a_whole_answer_no_path_may_be_read() {
        let short = ServiceOutcome::answer::<SelectEndpoint>(&contract::ReadSelection {
            readable: vec![true],
        });
        let garbage = ServiceOutcome::Responded {
            response: b"garbage".to_vec(),
        };
        for unusable in [short, garbage] {
            let answer = host(application(Always(unusable)), None)
                .call_service(select(&["/a", "/b"]))
                .await;
            assert!(matches!(
                answer,
                ServiceOutcome::Failed { code, .. } if code == "read_admission_unavailable"
            ));
        }
        for refusal in [
            ServiceOutcome::Unsupported,
            ServiceOutcome::Cancelled,
            ServiceOutcome::failed("refused", "no"),
        ] {
            let answer = host(application(Always(refusal.clone())), None)
                .call_service(select(&["/a"]))
                .await;
            assert_eq!(answer, refusal);
        }
        let absent = host(InvocationCapabilities::default(), None);
        assert_eq!(
            absent.call_service(select(&["/a"])).await,
            ServiceOutcome::Unsupported
        );
    }
}
