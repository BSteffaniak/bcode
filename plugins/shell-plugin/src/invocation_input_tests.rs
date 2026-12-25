use super::*;
use bcode_plugin_sdk::InvocationHost;
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_tool::{ToolInvocationInput, ToolInvocationInputResolution};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PROMPT: Duration = Duration::from_secs(5);

/// Answers input waits in order, then never.
struct Scripted(Mutex<VecDeque<ToolInvocationInputResolution>>);

impl InvocationHost for Scripted {
    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        assert_eq!(timeout, None, "one wait stays open");
        let next = self.0.lock().expect("script").pop_front();
        match next {
            Some(resolution) => Box::pin(std::future::ready(resolution)),
            None => Box::pin(std::future::pending()),
        }
    }
}

fn host(
    script: impl IntoIterator<Item = ToolInvocationInputResolution>,
    cancellation: &ServiceCancellation,
) -> InvocationHostPort {
    let script = Mutex::new(script.into_iter().collect());
    InvocationHostPort::serving(Arc::new(Scripted(script)), cancellation.clone())
}

fn input(index: usize) -> ToolInvocationInputResolution {
    ToolInvocationInputResolution::Received {
        input: ToolInvocationInput {
            invocation_id: "call".to_owned(),
            input_id: index.to_string(),
            producer_id: "test".to_owned(),
            schema: "test".to_owned(),
            schema_version: 1,
            payload: serde_json::Value::Null,
        },
    }
}

#[tokio::test]
async fn every_input_reaches_the_command_in_order() {
    let cancellation = ServiceCancellation::default();
    // More than the queue holds, so the command's pace holds the host back.
    let count = QUEUED_INPUTS * 3;
    let script = (0..count)
        .map(input)
        .chain([ToolInvocationInputResolution::TimedOut, input(count)]);
    let host = host(script, &cancellation);
    let received = run(host, cancellation.clone(), true, move |mut inputs| {
        (0..=count)
            .map(|_| {
                inputs
                    .blocking_recv()
                    .expect("an input")
                    .expect("routed")
                    .input_id
            })
            .collect::<Vec<_>>()
    })
    .await
    .expect("the work ends");
    let expected: Vec<_> = (0..=count).map(|index| index.to_string()).collect();
    assert_eq!(received, expected);
    assert!(!cancellation.is_cancelled());
}

#[tokio::test]
async fn ended_and_failed_routing_reach_the_command() {
    let cancellation = ServiceCancellation::default();
    let take = |script: Vec<ToolInvocationInputResolution>, takes_input| {
        let host = host(script, &cancellation);
        run(host, cancellation.clone(), takes_input, |mut inputs| {
            std::thread::sleep(Duration::from_millis(20));
            inputs.try_recv()
        })
    };
    let failed = ToolInvocationInputResolution::Failed {
        code: "gone".to_owned(),
        message: "no route".to_owned(),
    };
    let failure = take(vec![failed], true).await.expect("the work ends");
    assert_eq!(
        failure.expect("told").expect_err("a failure"),
        "shell input routing failed (gone): no route"
    );
    let closed = take(vec![ToolInvocationInputResolution::Closed], true).await;
    assert!(closed.expect("the work ends").is_err(), "nothing to take");
    // A tool that takes no input leaves it with the host.
    let ignored = take(vec![input(0)], false).await;
    assert!(ignored.expect("the work ends").is_err(), "nothing to take");
    assert!(!cancellation.is_cancelled());
}

#[tokio::test]
async fn a_cancelled_wait_cancels_the_command() {
    let cancellation = ServiceCancellation::default();
    let observed = cancellation.clone();
    let host = host(
        [ToolInvocationInputResolution::Cancelled],
        &ServiceCancellation::default(),
    );
    let cancelled = run(host, cancellation, true, move |_inputs| {
        observed.wait_cancelled(PROMPT)
    })
    .await;
    assert_eq!(cancelled, Ok(true));
}

#[tokio::test]
async fn an_abandoned_call_cancels_the_command() {
    let cancellation = ServiceCancellation::default();
    let observed = cancellation.clone();
    let (ended, end) = std::sync::mpsc::channel();
    let host = host([], &cancellation);
    let mut call = Box::pin(run(host, cancellation, true, move |_inputs| {
        ended
            .send(observed.wait_cancelled(PROMPT))
            .expect("the test waits");
    }));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(call.as_mut().poll(&mut context).is_pending());
    drop(call);
    assert_eq!(end.recv_timeout(PROMPT), Ok(true));
}

#[tokio::test]
async fn a_command_that_panics_is_an_error() {
    let cancellation = ServiceCancellation::default();
    let host = host([], &cancellation);
    let ended = run(host, cancellation, true, |_inputs| panic!("synthetic")).await;
    assert_eq!(
        ended,
        Err::<(), _>("the shell tool ended without a result".to_owned())
    );
}
