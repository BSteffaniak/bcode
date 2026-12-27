//! What each kind of invocation may call, and how its calls are answered.
use super::*;
use bcode_provider_auth_models::host_contract as provider_auth;
use std::sync::atomic::{AtomicUsize, Ordering};

const PROMPT: Duration = Duration::from_secs(5);

fn call(interface_id: &str, operation: &str) -> NestedCall {
    NestedCall {
        interface_id: interface_id.to_owned(),
        operation: operation.to_owned(),
        request: Vec::new(),
    }
}

/// A call of each service, and the service.
fn calls() -> Vec<(Service, NestedCall)> {
    let mut calls: Vec<_> = [
        (
            Service::Judgement,
            application_contract::INTERFACE_ID_STR,
            application_contract::OP_OPTIONAL_JUDGE,
        ),
        (
            Service::SessionDerivation,
            derivation::INTERFACE_ID_STR,
            derivation::OP_DERIVE,
        ),
        (
            Service::ModelHost,
            model_host::INTERFACE_ID_STR,
            model_host::OP_ADMISSION,
        ),
        (
            Service::CredentialGrants,
            grants::INTERFACE_ID_STR,
            grants::OP_READ,
        ),
        (
            Service::ProviderAuth,
            provider_auth::INTERFACE_ID_STR,
            provider_auth::OP_UPDATE_CREDENTIALS,
        ),
        (
            Service::NativeWebSearch,
            model_host::INTERFACE_ID_STR,
            model_host::OP_NATIVE_WEB_SEARCH,
        ),
        (
            Service::Admission,
            process_admission::INTERFACE_ID_STR,
            process_admission::OP_AUTHORIZE,
        ),
        (
            Service::Admission,
            web_admission::INTERFACE_ID_STR,
            web_admission::OP_AUTHORIZE,
        ),
        (
            Service::ReadAdmission,
            read_admission::INTERFACE_ID_STR,
            read_admission::OP_SELECT,
        ),
        (
            Service::WorktreeRemoval,
            worktree_host::INTERFACE_ID_STR,
            worktree_host::OP_REMOVE,
        ),
        (
            Service::WorkspaceAccess,
            workspace_access::INTERFACE_ID_STR,
            workspace_access::OP_AUTHORIZE,
        ),
        (
            Service::BackgroundInteraction,
            interaction_host::INTERFACE_ID_STR,
            interaction_host::OP_OPEN,
        ),
        (
            Service::BackgroundJob,
            job_host::INTERFACE_ID_STR,
            job_host::OP_REGISTER,
        ),
        (
            Service::Milestones,
            milestones::contract::INTERFACE_ID_STR,
            milestones::contract::OP_READ,
        ),
        (
            Service::ManagedSession,
            managed_session::INTERFACE_ID_STR,
            managed_session::contract::OP_START,
        ),
        (
            Service::NativeDelegation,
            native_delegation::INTERFACE_ID_STR,
            native_delegation::OP_DELEGATE,
        ),
    ]
    .into_iter()
    .map(|(service, interface_id, operation)| (service, call(interface_id, operation.as_str())))
    .collect();
    let plugin = call("filesystem-paths/v1", "search-paths");
    calls.push((Service::Plugin, plugin));
    calls
}

#[test]
fn each_kind_of_invocation_reaches_only_its_own_services() {
    let calls = calls();
    for (caller, offered) in [
        (
            Caller::Tool,
            &[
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
            ][..],
        ),
        (
            Caller::Command,
            &[
                Service::SessionDerivation,
                Service::ModelHost,
                Service::ManagedSession,
                Service::Milestones,
                Service::WorkspaceAccess,
                Service::Plugin,
            ],
        ),
        (
            Caller::Context,
            &[Service::WorkspaceAccess, Service::Plugin],
        ),
        (
            Caller::Service,
            &[
                Service::Judgement,
                Service::ModelHost,
                Service::CredentialGrants,
            ],
        ),
        (Caller::Review, &[Service::Judgement]),
        (Caller::Advisory, &[Service::Judgement]),
        (Caller::ProviderTurn, &[Service::ProviderAuth]),
    ] {
        for (service, call) in &calls {
            let expected = offered.contains(service).then_some(*service);
            assert_eq!(caller.admit(call), expected, "{caller:?} {service:?}");
        }
        // The host's own interface is never looked for among the plugins.
        let other = call(application_contract::INTERFACE_ID_STR, "judge");
        assert_eq!(caller.admit(&other), None, "{caller:?}");
    }
}

/// A host whose calls `answer` settles, and what drives them.
fn answering<'a, A: Fn(Asked) -> BoxFuture<'a, ()>>(answer: A) -> (ServiceHost, Answering<'a, A>) {
    let (sender, calls) = mpsc::unbounded_channel();
    (ServiceHost::new(sender), Answering::new(calls, answer))
}

#[tokio::test]
async fn a_waiting_call_delays_no_other_answer_and_ends_when_abandoned() {
    let (host, mut answering) = answering(|asked| {
        Box::pin(async move {
            let waits = asked.call.operation == "wait";
            asked
                .answer(async move {
                    if waits {
                        std::future::pending::<()>().await;
                    }
                    ServiceOutcome::Unsupported
                })
                .await;
        })
    });
    let calls = async {
        let mut waiting = host.call_service(call("example/v1", "wait"));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert_eq!(
            host.call_service(call("example/v1", "answer")).await,
            ServiceOutcome::Unsupported
        );
        drop(waiting);
    };
    tokio::select! {
        () = answering.run() => unreachable!("calls are taken until the invocation ends"),
        () = calls => {}
    }
    // The abandoned call is over, so nothing holds the end of the invocation.
    tokio::time::timeout(PROMPT, answering.finish())
        .await
        .expect("settles");
}

#[tokio::test]
async fn an_ended_invocation_completes_work_that_has_effects() {
    let done = Arc::new(AtomicUsize::new(0));
    let (host, mut answering) = answering(|asked| {
        let done = Arc::clone(&done);
        Box::pin(asked.complete(|_, cancellation| async move {
            cancellation.cancelled().await;
            tokio::task::yield_now().await;
            done.fetch_add(1, Ordering::SeqCst);
            ServiceOutcome::Cancelled
        }))
    });
    let mut first = host.call_service(call("example/v1", "first"));
    let mut second = host.call_service(call("example/v1", "second"));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    assert!(futures::poll!(Box::pin(answering.run())).is_pending());
    drop(first);
    let settled = async {
        answering.finish().await;
        // A call that comes after the end is not taken.
        host.call_service(call("example/v1", "late")).await
    };
    let settled = tokio::time::timeout(PROMPT, settled).await;
    assert_eq!(settled.expect("settles"), ServiceOutcome::Cancelled);
    assert_eq!(second.await, ServiceOutcome::Cancelled);
    assert_eq!(done.load(Ordering::SeqCst), 2);
}

const COMMAND: Owner<'_> = Owner {
    plugin: "example.plugin",
    invocation: "command:1",
};

/// The refusal's code of what `answer` makes of `call`.
async fn refusal<F: Future<Output = ()>>(
    call: NestedCall,
    answer: impl FnOnce(Asked) -> F,
) -> Option<String> {
    let mut asked = None;
    let outcome = ServiceHost::ask(call, |call| asked = Some(call));
    answer(asked.expect("asked")).await;
    match outcome.await {
        ServiceOutcome::Unsupported => None,
        ServiceOutcome::Failed { code, .. } => Some(code),
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn the_model_host_and_granted_credentials_need_an_admitted_owner() {
    let state = crate::tests::test_server_state_with_fake_provider(
        bcode_session::SessionManager::default(),
    );
    let admission = || {
        call(
            model_host::INTERFACE_ID_STR,
            model_host::OP_ADMISSION.as_str(),
        )
    };
    let read = || call(grants::INTERFACE_ID_STR, grants::OP_READ.as_str());
    let refused = |code: &str| Some(code.to_owned());
    let owner = Some(Owner {
        plugin: "example.plugin",
        invocation: "call",
    });
    // The configuration admits no plugin here, so also a known owner is refused.
    for owner in [None, owner] {
        let service = |asked| answer_service(&state, owner, asked);
        assert_eq!(
            refusal(admission(), service).await,
            refused("model_host_not_admitted")
        );
        let command = |asked| answer_command(&state, None, owner, COMMAND, asked);
        assert_eq!(
            refusal(admission(), command).await,
            refused("model_host_not_admitted")
        );
        assert_eq!(refusal(read(), command).await, None);
    }
    let service = |asked| answer_service(&state, None, asked);
    assert_eq!(
        refusal(read(), service).await,
        refused("credential_not_granted")
    );
}

#[tokio::test]
async fn a_command_acts_only_for_its_own_session() {
    use bcode_plugin_sdk::managed_session::contract as managed;
    use milestones::contract::{self, client};
    let state = crate::tests::test_server_state(bcode_session::SessionManager::default());
    let (own, other) = (SessionId::new(), SessionId::new());
    let request = |session: SessionId| contract::MilestonesHostRequest {
        session_id: session.into(),
    };
    let read = |session| {
        let request = request(session);
        NestedCall::new::<client::ReadEndpoint>(&client::ReadRequest { request }).unwrap()
    };
    let generate = |session| {
        let request = request(session);
        NestedCall::new::<client::GenerateEndpoint>(&client::GenerateRequest { request }).unwrap()
    };
    let evaluate =
        NestedCall::new::<client::EvaluateSettledEndpoint>(&client::EvaluateSettledRequest {
            request: request(own),
        })
        .unwrap();
    let command = |session| {
        let state = &state;
        move |asked| Box::pin(answer_command(state, session, None, COMMAND, asked))
    };
    let mismatch = Some("session_scope_mismatch".to_owned());
    for call in [read(other), generate(other)] {
        assert_eq!(refusal(call.clone(), command(Some(own))).await, mismatch);
        assert_eq!(refusal(call, command(None)).await, mismatch);
    }
    // Only the observer of a settled turn has its session evaluated.
    assert_eq!(refusal(evaluate, command(Some(own))).await, None);
    // An external session needs the session it is a child of, and a plugin the host knows.
    let start = || {
        call(
            managed_session::INTERFACE_ID_STR,
            managed::OP_START.as_str(),
        )
    };
    assert_eq!(
        refusal(start(), command(None)).await.as_deref(),
        Some("managed_session_authenticated_caller_required")
    );
    assert_eq!(
        refusal(start(), command(Some(own))).await.as_deref(),
        Some("managed_session_scope_mismatch")
    );
    drop(state);
}
