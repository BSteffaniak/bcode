//! What each kind of invocation may call, and how its calls are answered.
use super::*;
use bcode_plugin_sdk::background_job::host_contract;
use std::sync::atomic::{AtomicUsize, Ordering};

const PROMPT: Duration = Duration::from_secs(5);

fn call(interface_id: &str, operation: &str) -> NestedCall {
    NestedCall {
        interface_id: interface_id.to_owned(),
        operation: operation.to_owned(),
        request: Vec::new(),
    }
}

#[test]
fn each_kind_of_invocation_reaches_only_its_own_services() {
    let judge = call(
        application_contract::INTERFACE_ID_STR,
        application_contract::OP_OPTIONAL_JUDGE.as_str(),
    );
    let derive = call(derivation::INTERFACE_ID_STR, derivation::OP_DERIVE.as_str());
    for (caller, offered) in [
        (Caller::Tool, Service::Judgement),
        (Caller::Service, Service::Judgement),
        (Caller::Review, Service::Judgement),
        (Caller::Advisory, Service::Judgement),
        (Caller::Command, Service::SessionDerivation),
    ] {
        let admitted = [&judge, &derive].map(|call| caller.admit(call));
        let expected = [Service::Judgement, Service::SessionDerivation]
            .map(|service| (service == offered).then_some(service));
        assert_eq!(admitted, expected, "{caller:?}");
        for unknown in [
            call(application_contract::INTERFACE_ID_STR, "judge"),
            call(host_contract::INTERFACE_ID_STR, "register"),
            call("example/v1", "optional-judge"),
        ] {
            assert_eq!(caller.admit(&unknown), None, "{caller:?}");
        }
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
