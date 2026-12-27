//! The typed services a plugin's invocation may call beside its own.
//!
//! What a plugin may call depends on what the host admitted its invocation for, never on what
//! the call says: a call names no invocation, plugin or route. [`Caller::admit`] is the one
//! list of what each kind of invocation reaches, and everything else is
//! [`ServiceOutcome::Unsupported`]. A served call still passes its service's own checks.
//!
//! Harness transports have no such services: they have no invocation host.

use std::sync::Arc;
use std::time::Duration;

use bcode_model::host_operation::contract as model_host;
use bcode_model::judgement::{self, application_contract};
use bcode_plugin::PluginInvocationBridge;
use bcode_plugin_sdk::background_interaction::host_contract as interaction_host;
use bcode_plugin_sdk::background_job::host_contract as job_host;
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::managed_session;
use bcode_plugin_sdk::milestones;
use bcode_plugin_sdk::session_derivation::contract as derivation;
use bcode_plugin_sdk::workspace_access::contract as workspace_access;
use bcode_plugin_sdk::worktree_host::contract as worktree_host;
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceCancellation, ServiceOutcome};
use bcode_provider_auth_models::{grants_contract as grants, host_contract};
use bcode_session_models::SessionId;
use bcode_session_models::native_delegation_bpdl::native_delegation;
use bcode_tool::admission::{process_admission, read_admission, web_admission};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use tokio::sync::{mpsc, oneshot};

/// The plugin and invocation a call comes from, as the host admitted them.
#[derive(Debug, Clone, Copy)]
pub struct Owner<'a> {
    pub plugin: &'a str,
    pub invocation: &'a str,
}

/// What the host admitted an invocation for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// A tool call of a turn.
    Tool,
    /// A command the host bound to a client and its session.
    Command,
    /// A service call without a client's context.
    Service,
    /// A composer call in a client's context, or a service that such a call or a command calls.
    Context,
    /// The review of a settled turn.
    Review,
    /// An advisory feature of a turn.
    Advisory,
    /// A model provider serving a turn.
    ProviderTurn,
}

/// A service the host offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// `judgement-application/v1`'s `optional-judge`.
    Judgement,
    /// `session-derivation/v1`, for the invocation's own session.
    SessionDerivation,
    /// `model-host/v1`, for the plugin the configuration admits.
    ModelHost,
    /// `model-host/v1` `native-web-search`, with the provider of the tool's session.
    NativeWebSearch,
    /// `credential-grants/v1`, for what the configuration grants the plugin.
    CredentialGrants,
    /// `provider-auth/v1`, for the credentials of the plugin's own providers.
    ProviderAuth,
    /// `process-admission/v1` and `web-admission/v1`, for effects of the tool's own call.
    Admission,
    /// `read-admission/v1`, for paths the tool's own call found.
    ReadAdmission,
    /// `worktree-host/v1`, for removing a worktree that no session uses.
    WorktreeRemoval,
    /// `workspace-access/v1`, for the workspace of a client's context.
    WorkspaceAccess,
    /// `background-interaction-host/v1`, for questions the session keeps open.
    BackgroundInteraction,
    /// `background-job-host/v1`, for jobs that outlive the tool's call.
    BackgroundJob,
    /// `managed-session/v1`, for the external sessions of the invocation's session.
    ManagedSession,
    /// `native-delegation/v1`, for the child sessions of the tool's session.
    NativeDelegation,
    /// `session-milestones-host/v1`, for the milestones of the command's session.
    Milestones,
    /// A service of another plugin, which declares the operation as callable by plugins.
    Plugin,
}

impl Service {
    /// The service `call` names. An interface the host does not serve is a plugin's.
    fn named(call: &NestedCall) -> Option<Self> {
        match call.interface_id.as_str() {
            application_contract::INTERFACE_ID_STR => call
                .names::<application_contract::client::OptionalJudgeEndpoint>()
                .then_some(Self::Judgement),
            // The other services refuse operations they do not have.
            derivation::INTERFACE_ID_STR => Some(Self::SessionDerivation),
            model_host::INTERFACE_ID_STR => Some(
                if call.names::<model_host::client::NativeWebSearchEndpoint>() {
                    Self::NativeWebSearch
                } else {
                    Self::ModelHost
                },
            ),
            grants::INTERFACE_ID_STR => Some(Self::CredentialGrants),
            host_contract::INTERFACE_ID_STR => Some(Self::ProviderAuth),
            process_admission::INTERFACE_ID_STR | web_admission::INTERFACE_ID_STR => {
                Some(Self::Admission)
            }
            read_admission::INTERFACE_ID_STR => Some(Self::ReadAdmission),
            worktree_host::INTERFACE_ID_STR => Some(Self::WorktreeRemoval),
            workspace_access::INTERFACE_ID_STR => Some(Self::WorkspaceAccess),
            milestones::contract::INTERFACE_ID_STR => Some(Self::Milestones),
            managed_session::INTERFACE_ID_STR => Some(Self::ManagedSession),
            native_delegation::INTERFACE_ID_STR => Some(Self::NativeDelegation),
            interaction_host::INTERFACE_ID_STR => Some(Self::BackgroundInteraction),
            job_host::INTERFACE_ID_STR => Some(Self::BackgroundJob),
            _ => Some(Self::Plugin),
        }
    }
}

impl Caller {
    /// The service `call` names, when this kind of invocation may call it.
    pub fn admit(self, call: &NestedCall) -> Option<Service> {
        let offered: &[Service] = match self {
            Self::Tool => &[
                Service::Judgement,
                Service::ModelHost,
                Service::NativeWebSearch,
                Service::Admission,
                Service::ReadAdmission,
                Service::WorktreeRemoval,
                Service::BackgroundInteraction,
                Service::BackgroundJob,
                Service::ManagedSession,
                Service::NativeDelegation,
            ],
            // Without a client's context a command has no workspace and calls no plugin.
            Self::Command => &[
                Service::SessionDerivation,
                Service::ModelHost,
                Service::ManagedSession,
                Service::Milestones,
                Service::WorkspaceAccess,
                Service::Plugin,
            ],
            Self::Context => &[Service::WorkspaceAccess, Service::Plugin],
            Self::Service => &[
                Service::Judgement,
                Service::ModelHost,
                Service::CredentialGrants,
            ],
            Self::Review | Self::Advisory => &[Service::Judgement],
            Self::ProviderTurn => &[Service::ProviderAuth],
        };
        Service::named(call).filter(|service| offered.contains(service))
    }
}

/// One call, and where its answer goes.
pub struct Asked {
    pub call: NestedCall,
    answer: oneshot::Sender<ServiceOutcome>,
    /// Cancelled when the host stops answering this invocation.
    stopped: ServiceCancellation,
}

impl Asked {
    /// Answer with `outcome`; its work ends when nobody waits for it any more.
    pub async fn answer(self, outcome: impl Future<Output = ServiceOutcome> + Send) {
        self.serve(|_| outcome).await;
    }

    /// Answer with the outcome of `work`, which ends when nobody waits for it any more.
    pub async fn serve<F>(mut self, work: impl FnOnce(NestedCall) -> F)
    where
        F: Future<Output = ServiceOutcome> + Send,
    {
        let outcome = tokio::select! {
            biased;
            () = Self::abandoned(&mut self.answer, &self.stopped) => return,
            outcome = work(self.call) => outcome,
        };
        let _ = self.answer.send(outcome);
    }

    /// Answer with the outcome of `work`, which is completed also when nobody waits for it any
    /// more: its cancellation tells it then.
    pub async fn complete<F>(mut self, work: impl FnOnce(NestedCall, ServiceCancellation) -> F)
    where
        F: Future<Output = ServiceOutcome> + Send,
    {
        let cancellation = ServiceCancellation::default();
        let work = work(self.call, cancellation.clone());
        tokio::pin!(work);
        let outcome = tokio::select! {
            biased;
            outcome = &mut work => outcome,
            () = Self::abandoned(&mut self.answer, &self.stopped) => {
                cancellation.cancel();
                work.await
            }
        };
        let _ = self.answer.send(outcome);
    }

    async fn abandoned(
        answer: &mut oneshot::Sender<ServiceOutcome>,
        stopped: &ServiceCancellation,
    ) {
        tokio::select! {
            () = answer.closed() => {}
            () = stopped.cancelled() => {}
        }
    }
}

/// Hands an invocation's calls to the loop that drives it. A call that loop no longer answers
/// is cancelled.
pub struct ServiceHost(mpsc::UnboundedSender<Asked>);

impl ServiceHost {
    pub const fn new(calls: mpsc::UnboundedSender<Asked>) -> Self {
        Self(calls)
    }

    /// Give `send` one call to answer; dropping it cancels the call.
    pub fn ask(call: NestedCall, send: impl FnOnce(Asked)) -> HostAnswer<ServiceOutcome> {
        let (answer, answered) = oneshot::channel();
        send(Asked {
            call,
            answer,
            stopped: ServiceCancellation::default(),
        });
        Box::pin(async move { answered.await.unwrap_or(ServiceOutcome::Cancelled) })
    }
}

impl InvocationHost for ServiceHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        // A closed loop drops the call and with it the answer's sender.
        Self::ask(call, |asked| drop(self.0.send(asked)))
    }
}

/// The calls one invocation makes, received by the loop that drives it.
pub type Calls = mpsc::UnboundedReceiver<Asked>;

/// A bridge that offers an invocation nothing but typed services.
pub fn services_only() -> (PluginInvocationBridge, Calls) {
    let (sender, calls) = mpsc::unbounded_channel();
    (typed_only(Arc::new(ServiceHost::new(sender))), calls)
}

/// A bridge that offers an invocation nothing but what `host` answers.
pub fn typed_only(host: Arc<dyn InvocationHost>) -> PluginInvocationBridge {
    PluginInvocationBridge::new(|_, _| Err("this invocation has no other host services".to_owned()))
        .with_host(host)
}

/// The calls of one invocation being answered, each on its own.
pub struct Answering<'a, A> {
    calls: Calls,
    answer: A,
    open: FuturesUnordered<BoxFuture<'a, ()>>,
    stop: ServiceCancellation,
}

impl<'a, A: Fn(Asked) -> BoxFuture<'a, ()>> Answering<'a, A> {
    pub fn new(calls: Calls, answer: A) -> Self {
        Self {
            calls,
            answer,
            open: FuturesUnordered::new(),
            stop: ServiceCancellation::default(),
        }
    }

    /// Answer calls for as long as this is polled. Dropping the future loses nothing.
    pub async fn run(&mut self) {
        loop {
            tokio::select! {
                biased;
                Some(mut asked) = self.calls.recv() => {
                    asked.stopped = self.stop.clone();
                    self.open.push((self.answer)(asked));
                }
                Some(()) = self.open.next() => {}
                else => std::future::pending().await,
            }
        }
    }

    /// Take no more calls, tell the open ones to stop and wait for those that complete their
    /// work, at most for `limit`.
    pub async fn stop(mut self, limit: Duration) {
        self.calls.close();
        self.stop.cancel();
        let _ = tokio::time::timeout(limit, self.settled()).await;
    }

    /// Take no more calls and complete the work of the open ones, which nobody waits for.
    pub async fn finish(mut self) {
        self.calls.close();
        self.stop.cancel();
        self.settled().await;
    }

    async fn settled(&mut self) {
        while self.open.next().await.is_some() {}
    }
}

/// The optional judgement `caller` asks for with `call`, or the answer that refuses it.
pub fn judgement_request(
    caller: Caller,
    call: &NestedCall,
) -> Result<judgement::OptionalRequest, ServiceOutcome> {
    if caller.admit(call) != Some(Service::Judgement) {
        return Err(ServiceOutcome::Unsupported);
    }
    call.read::<application_contract::client::OptionalJudgeEndpoint>()
        .map(|call| call.request.into())
        .ok_or_else(|| {
            ServiceOutcome::failed("invalid_request", "invalid optional judgement request")
        })
}

/// Answer a call of `caller`, which may only ask for an optional judgement, with what `judge`
/// answers.
pub async fn answer_judgement<F: Future<Output = ServiceOutcome> + Send>(
    caller: Caller,
    asked: Asked,
    judge: impl FnOnce(judgement::OptionalRequest) -> F,
) {
    match judgement_request(caller, &asked.call) {
        Ok(input) => asked.answer(Box::pin(judge(input))).await,
        Err(refusal) => asked.answer(std::future::ready(refusal)).await,
    }
}

/// The answer carrying `response`.
pub fn judged(response: judgement::OptionalResponse) -> ServiceOutcome {
    ServiceOutcome::answer::<application_contract::client::OptionalJudgeEndpoint>(&response.into())
}

/// Answer a model-host call of `owner`, which lives as long as its invocation; without one
/// nothing is admitted.
pub async fn answer_model_host(state: &super::ServerState, owner: Option<Owner<'_>>, asked: Asked) {
    asked
        .serve(|call| async move {
            let Some(owner) = owner else {
                return ServiceOutcome::failed(
                    "model_host_not_admitted",
                    "model host invocation ownership is unavailable",
                );
            };
            Box::pin(Arc::clone(&state.model_host).dispatch(owner.plugin, owner.invocation, &call))
                .await
        })
        .await;
}

/// Read a credential granted to the plugin of `owner`.
async fn answer_grant(state: &super::ServerState, owner: Option<Owner<'_>>, asked: Asked) {
    asked
        .serve(|call| async move {
            let Some(owner) = owner else {
                return ServiceOutcome::failed(
                    "credential_not_granted",
                    "credential invocation ownership is unavailable",
                );
            };
            // Its own task: losing this caller must not cancel a renewal.
            tokio::spawn(super::credential_grants::resolve(
                state.plugins.clone(),
                state.startup_config.clone(),
                owner.plugin.to_owned(),
                call,
            ))
            .await
            .unwrap_or(ServiceOutcome::Cancelled)
        })
        .await;
}

/// Answer the typed calls of a service invocation, which carries no turn or session. `owner`
/// is known only for a service the administrator's configuration started.
pub async fn answer_service(state: &super::ServerState, owner: Option<Owner<'_>>, asked: Asked) {
    match Caller::Service.admit(&asked.call) {
        Some(Service::ModelHost) => answer_model_host(state, owner, asked).await,
        Some(Service::CredentialGrants) => answer_grant(state, owner, asked).await,
        _ => {
            answer_judgement(Caller::Service, asked, |input| async move {
                let config = &state.startup_config;
                judged(
                    super::plugin_operations::judge_correlated_optional(state, config, input, None)
                        .await,
                )
            })
            .await;
        }
    }
}

/// Answer a managed-session call of the command `owner`, which acts for `session`.
async fn command_managed_session(
    state: &super::ServerState,
    session: Option<SessionId>,
    owner: Owner<'_>,
    call: &NestedCall,
) -> ServiceOutcome {
    let Some(session_id) = session else {
        return ServiceOutcome::failed(
            "managed_session_authenticated_caller_required",
            "a managed command needs its canonical session",
        );
    };
    // The registration is what the canonical admission recognizes the command by; it stays
    // for as long as the operation does.
    let registered = super::ActivePluginInvocationRegistration::register(
        Arc::clone(&state.active_plugin_invocations),
        Arc::clone(&state.active_artifacts),
        session_id,
        owner.invocation,
        super::ActivePluginInvocation {
            producer_plugin_id: owner.plugin.to_owned(),
            inputs: mpsc::channel(1).0,
        },
        None,
    );
    let _registration = match registered {
        Ok(registration) => registration,
        Err(message) => return ServiceOutcome::failed("managed_session_unavailable", message),
    };
    let caller = super::harness_dispatch::ManagedCaller::Invocation {
        session_id,
        plugin_id: owner.plugin.to_owned(),
        invocation_id: owner.invocation.to_owned(),
    };
    super::harness_dispatch::invocation(state, caller, call).await
}

/// Answer the typed calls of the admitted command `command`, bound to `session`. Its model-host
/// calls belong to `owner`, when it may have any.
pub async fn answer_command(
    state: &super::ServerState,
    session: Option<SessionId>,
    owner: Option<Owner<'_>>,
    command: Owner<'_>,
    asked: Asked,
) {
    match Caller::Command.admit(&asked.call) {
        Some(Service::SessionDerivation) => {
            asked
                .complete(|call, cancellation| async move {
                    super::derivation_service::answer(
                        &state.sessions,
                        session,
                        &call,
                        &cancellation,
                    )
                    .await
                })
                .await;
        }
        Some(Service::ModelHost) => answer_model_host(state, owner, asked).await,
        Some(Service::Milestones) => {
            asked
                .complete(|call, cancellation| async move {
                    Box::pin(super::milestones::answer(
                        state,
                        session,
                        &call,
                        cancellation,
                    ))
                    .await
                })
                .await;
        }
        // An operation that has started is completed, within the deadline of its transport.
        Some(Service::ManagedSession) => {
            asked
                .complete(|call, _| async move {
                    Box::pin(command_managed_session(state, session, command, &call)).await
                })
                .await;
        }
        _ => {
            asked
                .answer(std::future::ready(ServiceOutcome::Unsupported))
                .await;
        }
    }
}

#[cfg(test)]
#[path = "nested_services_tests.rs"]
mod tests;
