//! The artifacts, input, exchanges and services of a plugin tool's invocation.
//!
//! The plugin's calls reach [`ToolHost`]; the loop that drives the tool answers them with
//! [`serve`], where the session, the turn and the invocation's identity are known.

use std::sync::Arc;
use std::time::Duration;

use bcode_plugin_sdk::definition::invocation_services::{Artifact, Exchange, HostAnswer};
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceOutcome};
use bcode_session_models::native_delegation_bpdl::native_delegation::client as delegation;
use bcode_tool::{
    ToolArtifactWriteResolution, ToolExchangeResolution, ToolInvocationInput,
    ToolInvocationInputResolution,
};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use tokio::sync::{Mutex, mpsc, oneshot};

use super::background_interactions;
use super::background_jobs;
use super::harness_dispatch;
use super::native_delegation;
use super::native_web_search;
use super::nested_services::{self, Asked, Caller, Owner, Service, ServiceHost};
use super::worktree_removal;
use super::{
    InvocationExchangeBroker as _, InvocationInputRouter as _, ServerExchangeBroker,
    ServerInputRouter, ServerState, SessionId, ToolPolicyAuthorizationMetadata, TurnCancelState,
    write_plugin_artifact,
};

/// One host call and where its answer goes.
pub enum HostCall {
    Artifact(Artifact, oneshot::Sender<ToolArtifactWriteResolution>),
    Input(
        Option<Duration>,
        oneshot::Sender<ToolInvocationInputResolution>,
    ),
    Exchange(Exchange, oneshot::Sender<ToolExchangeResolution>),
    Service(Asked),
}

/// Hands the plugin's host calls to the loop that drives the tool. A call that loop no longer
/// answers is cancelled.
pub struct ToolHost(mpsc::UnboundedSender<HostCall>);

/// The host of one invocation, and the calls it receives.
pub fn tool_host() -> (Arc<ToolHost>, mpsc::UnboundedReceiver<HostCall>) {
    let (sender, calls) = mpsc::unbounded_channel();
    (Arc::new(ToolHost(sender)), calls)
}

impl ToolHost {
    fn call<T: Send + 'static>(
        &self,
        call: impl FnOnce(oneshot::Sender<T>) -> HostCall,
        cancelled: T,
    ) -> HostAnswer<T> {
        let (sender, answer) = oneshot::channel();
        // A closed loop drops the call and with it the sender.
        let _ = self.0.send(call(sender));
        Box::pin(async move { answer.await.unwrap_or(cancelled) })
    }
}

impl InvocationHost for ToolHost {
    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        self.call(
            |answer| HostCall::Artifact(artifact, answer),
            ToolArtifactWriteResolution::Cancelled,
        )
    }

    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        self.call(
            |answer| HostCall::Input(timeout, answer),
            ToolInvocationInputResolution::Cancelled,
        )
    }

    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        self.call(
            |answer| HostCall::Exchange(exchange, answer),
            ToolExchangeResolution::Cancelled,
        )
    }

    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        ServiceHost::ask(call, |asked| drop(self.0.send(HostCall::Service(asked))))
    }
}

/// The invocation whose host calls are answered.
#[derive(Clone, Copy)]
pub struct ToolInvocation<'a> {
    pub state: &'a Arc<ServerState>,
    pub session_id: SessionId,
    /// The plugin that owns the tool.
    pub plugin_id: &'a str,
    pub call: &'a bcode_model::ToolCall,
    /// The facts the tool was authorized by.
    pub policy_metadata: &'a ToolPolicyAuthorizationMetadata,
    pub inputs: &'a Mutex<mpsc::Receiver<ToolInvocationInput>>,
    pub cancel_state: &'a TurnCancelState,
}

/// Answer `calls` for `invocation`, each as soon as it is resolved, until its host is gone.
pub async fn serve(invocation: ToolInvocation<'_>, mut calls: mpsc::UnboundedReceiver<HostCall>) {
    let mut open = futures::stream::FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            call = calls.recv() => match call {
                Some(call) => open.push(answer(invocation, call)),
                None => break,
            },
            Some(()) = open.next(), if !open.is_empty() => {}
        }
    }
    while open.next().await.is_some() {}
}

async fn answer(invocation: ToolInvocation<'_>, call: HostCall) {
    let ToolInvocation {
        state,
        session_id,
        call: tool,
        inputs,
        cancel_state,
        ..
    } = invocation;
    match call {
        // An artifact and a question that were asked for are completed, whoever still waits.
        HostCall::Artifact(artifact, answer) => {
            let request = artifact.into_request(tool.id.clone());
            let written = Box::pin(write_plugin_artifact(
                state,
                session_id,
                tool,
                cancel_state,
                request,
            ))
            .await
            .unwrap_or_else(|message| ToolArtifactWriteResolution::Failed {
                code: "artifact_store_unavailable".to_owned(),
                message,
            });
            let _ = answer.send(written);
        }
        HostCall::Exchange(exchange, answer) => {
            let request = exchange.into_request(tool.id.clone());
            let resolution = ServerExchangeBroker::new(state, session_id, tool, cancel_state)
                .request(request)
                .await;
            let _ = answer.send(resolution);
        }
        HostCall::Service(asked) => {
            // Boxed: one of these calls runs the whole turn of a delegated child's start.
            let answer: BoxFuture<'_, ()> = Box::pin(answer_service(invocation, asked));
            answer.await;
        }
        // An input nobody waits for any more stays for the next wait.
        HostCall::Input(timeout, mut answer) => {
            let router = ServerInputRouter::new(&tool.id, inputs, cancel_state);
            let expired = async {
                match timeout {
                    Some(timeout) => tokio::time::sleep(timeout).await,
                    None => std::future::pending().await,
                }
            };
            let received = tokio::select! {
                biased;
                () = answer.closed() => return,
                received = router.receive(&tool.id) => received,
                () = expired => ToolInvocationInputResolution::TimedOut,
            };
            let _ = answer.send(received);
        }
    }
}

/// Answer one typed service call of the tool `invocation`.
async fn answer_service(invocation: ToolInvocation<'_>, asked: Asked) {
    let ToolInvocation {
        state,
        session_id,
        plugin_id,
        call: tool,
        cancel_state,
        ..
    } = invocation;
    let service = Caller::Tool.admit(&asked.call);
    if service.is_some() && cancel_state.is_cancelled() {
        asked
            .answer(std::future::ready(ServiceOutcome::Cancelled))
            .await;
        return;
    }
    match service {
        Some(Service::ModelHost) => {
            let owner = Owner {
                plugin: plugin_id,
                invocation: &tool.id,
            };
            nested_services::answer_model_host(state, Some(owner), asked).await;
        }
        // A search that nobody waits for has no effect.
        Some(Service::NativeWebSearch) => {
            asked
                .serve(|call| async move {
                    native_web_search::answer(state, session_id, &tool.id, cancel_state, &call)
                        .await
                })
                .await;
        }
        Some(Service::ManagedSession) => {
            let caller = harness_dispatch::ManagedCaller::Invocation {
                session_id,
                plugin_id: plugin_id.to_owned(),
                invocation_id: tool.id.clone(),
            };
            asked
                .complete(|call, _| async move {
                    Box::pin(harness_dispatch::invocation(state, caller, &call)).await
                })
                .await;
        }
        Some(Service::NativeDelegation) => {
            let caller =
                native_delegation::Caller::new(session_id, plugin_id, &tool.id, cancel_state);
            let work = |call: NestedCall| async move {
                Box::pin(native_delegation::invocation(state, caller, &call)).await
            };
            // Waiting has no effect; everything else is completed once it has started.
            if asked.call.names::<delegation::WaitEndpoint>() {
                asked.serve(work).await;
            } else {
                asked.complete(|call, _| work(call)).await;
            }
        }
        Some(Service::BackgroundInteraction) => {
            let caller = background_interactions::Caller::new(session_id, plugin_id, &tool.id);
            asked
                .complete(|call, _| {
                    background_interactions::serve(state, caller, call, cancel_state)
                })
                .await;
        }
        Some(Service::BackgroundJob) => {
            asked
                .complete(|call, _| async move {
                    background_jobs::serve_host(state, session_id, plugin_id, &call).await
                })
                .await;
        }
        Some(Service::Admission) => admit_effect(invocation, asked).await,
        Some(Service::ReadAdmission) => admit_reads(invocation, asked).await,
        // Nothing is removed while sessions are looked for, and Git finishes what it started.
        Some(Service::WorktreeRemoval) => {
            asked
                .serve(|call| async move {
                    Box::pin(worktree_removal::serve_host(state, &call)).await
                })
                .await;
        }
        _ => {
            nested_services::answer_judgement(Caller::Tool, asked, |input| {
                judge(invocation, input)
            })
            .await;
        }
    }
}

/// The user may be asked, and is asked to the end like any question of the tool: the answer to a
/// call nobody waits for ends at the latest with the tool.
async fn admit_effect(invocation: ToolInvocation<'_>, asked: Asked) {
    asked
        .complete(|call, _| async move {
            Box::pin(super::admit_external_effect(
                invocation.state,
                invocation.session_id,
                invocation.call,
                invocation.plugin_id,
                &call,
                invocation.cancel_state,
            ))
            .await
        })
        .await;
}

/// Never prompts, so it ends when nobody waits for it any more.
async fn admit_reads(invocation: ToolInvocation<'_>, asked: Asked) {
    asked
        .serve(|call| async move {
            Box::pin(super::admit_plugin_reads(
                invocation.state,
                invocation.session_id,
                invocation.call,
                invocation.policy_metadata,
                &call,
                invocation.cancel_state,
            ))
            .await
        })
        .await;
}

/// Judge within the scope the turn authenticated for its tools.
async fn judge(
    invocation: ToolInvocation<'_>,
    input: bcode_model::judgement::OptionalRequest,
) -> ServiceOutcome {
    let ToolInvocation {
        state,
        session_id,
        cancel_state,
        ..
    } = invocation;
    let operation = cancel_state
        .judgement_observation
        .lock()
        .ok()
        .and_then(|observation| observation.as_ref()?.invocation_scope())
        .and_then(|scope| {
            super::plugin_operations::scoped_optional_operation(state, &scope, input.feature)
        });
    let config = state.session_config(session_id).await;
    let judged = super::plugin_operations::judge_correlated_optional(
        state,
        &config,
        input,
        operation.as_ref(),
    );
    let response = tokio::select! {
        biased;
        () = cancel_state.cancelled() => return ServiceOutcome::Cancelled,
        response = judged => response,
    };
    // Judging does not tell whether the tool applies the advice, so the operation stays
    // pending unless its producer acknowledges that.
    if let Some(operation) = operation {
        operation.finish(
            bcode_model::judgement::ApplicationDisposition::Unavailable,
            None,
        );
    }
    nested_services::judged(response)
}

#[cfg(test)]
#[path = "invocation_host_tests.rs"]
mod tests;
