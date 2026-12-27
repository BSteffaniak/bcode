//! Inputs sent to a running shell command.
//!
//! A command runs on a thread of its own, which watches its terminal, its deadline and its
//! cancellation. The plugin's call waits for that thread and, meanwhile, for the invocation's
//! next input, which it hands over, and for what the command's thread asks the host about its
//! background job. No wait blocks the thread that polls the call.

use bcode_plugin_sdk::background_job::RegisterRequest;
use bcode_plugin_sdk::background_job::host_contract::client;
use bcode_plugin_sdk::definition::invocation_services::{Input, InputOutcome};
use bcode_plugin_sdk::{InvocationHostPort, NestedServiceError, ServiceCancellation};
use tokio::sync::{mpsc, oneshot};

use crate::background::JobHost;

/// Inputs that wait for the command; more stay with the host.
const QUEUED_INPUTS: usize = 32;

/// The inputs of one running command: the next one, or why there will be none.
pub type Inputs = mpsc::Receiver<Result<Input, String>>;

/// Asks the invocation's host about background jobs from the command's thread, which waits for
/// the answers.
pub struct JobAsks(mpsc::UnboundedSender<JobAsk>);

enum JobAsk {
    Register(RegisterRequest, oneshot::Sender<Result<(), String>>),
    InputWaiting(oneshot::Sender<bool>),
}

impl JobHost for JobAsks {
    fn register(&self, job_id: &str, holds_turn: bool) -> Result<(), String> {
        let (answer, answered) = oneshot::channel();
        let request = RegisterRequest {
            job_id: job_id.to_owned(),
            holds_turn: Some(holds_turn),
        };
        let _ = self.0.send(JobAsk::Register(request, answer));
        answered.blocking_recv().unwrap_or_else(|_| {
            Err("the host did not accept the background job: the call ended".to_owned())
        })
    }

    fn input_waiting(&self) -> bool {
        let (answer, answered) = oneshot::channel();
        let _ = self.0.send(JobAsk::InputWaiting(answer));
        answered.blocking_recv().unwrap_or(false)
    }
}

impl JobAsk {
    async fn answer(self, host: &InvocationHostPort) {
        match self {
            Self::Register(request, answer) => {
                let registered = host
                    .invoke::<client::RegisterEndpoint>(&client::RegisterRequest { request })
                    .await
                    .map_err(|error| match error {
                        NestedServiceError::Failed { message, .. } => {
                            format!("the host refused the background job: {message}")
                        }
                        NestedServiceError::Unsupported | NestedServiceError::Cancelled => {
                            "the host does not run background jobs for this invocation".to_owned()
                        }
                        NestedServiceError::Host(error) => {
                            format!("the host did not accept the background job: {error}")
                        }
                    });
                let _ = answer.send(registered);
            }
            Self::InputWaiting(answer) => {
                let response = host.invoke::<client::InputWaitingEndpoint>(&()).await;
                let _ = answer.send(response.is_ok_and(|response| response.waiting));
            }
        }
    }
}

/// Run `work` on its own thread, handing it the invocation's inputs when it `takes_input`.
/// Dropping the returned future cancels the invocation, which `work` observes.
///
/// # Errors
///
/// Returns why `work` did not run to its end.
pub async fn run<T: Send + 'static>(
    host: InvocationHostPort,
    cancellation: ServiceCancellation,
    takes_input: bool,
    work: impl FnOnce(Inputs, &JobAsks) -> T + Send + 'static,
) -> Result<T, String> {
    let (sender, inputs) = mpsc::channel(QUEUED_INPUTS);
    let (asks, mut asked) = mpsc::unbounded_channel();
    let (finish, finished) = oneshot::channel();
    std::thread::Builder::new()
        .name("bcode-shell-tool".to_owned())
        .spawn(move || finish.send(work(inputs, &JobAsks(asks))).is_ok())
        .map_err(|error| format!("the shell tool could not start: {error}"))?;
    let mut abandoned = CancelOnDrop(Some(cancellation.clone()));
    let forwarding = async {
        if takes_input {
            forward(&host, &cancellation, &sender).await;
        }
        std::future::pending::<()>().await;
    };
    let answering = async {
        while let Some(ask) = asked.recv().await {
            ask.answer(&host).await;
        }
        std::future::pending::<()>().await;
    };
    let result = tokio::select! {
        biased;
        result = finished => result.map_err(|_| "the shell tool ended without a result".to_owned()),
        () = forwarding => unreachable!("forwarding never ends"),
        () = answering => unreachable!("answering never ends"),
    };
    abandoned.0 = None;
    result
}

/// Hand over inputs until there are none, the command no longer takes them, or routing fails.
/// One wait stays open the whole time, so no input is lost between two of them.
async fn forward(
    host: &InvocationHostPort,
    cancellation: &ServiceCancellation,
    inputs: &mpsc::Sender<Result<Input, String>>,
) {
    loop {
        let input = match host.receive_input(None).await {
            Ok(InputOutcome::Received { input }) => Ok(input),
            Ok(InputOutcome::TimedOut) => continue,
            Ok(InputOutcome::Closed) => return,
            // The command ends as a cancelled one, with the output it has.
            Ok(InputOutcome::Cancelled) => {
                cancellation.cancel();
                return;
            }
            Ok(InputOutcome::Failed { code, message }) => {
                Err(format!("shell input routing failed ({code}): {message}"))
            }
            Err(error) => Err(format!("shell input routing failed: {error}")),
        };
        let failed = input.is_err();
        if inputs.send(input).await.is_err() || failed {
            return;
        }
    }
}

struct CancelOnDrop(Option<ServiceCancellation>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.0 {
            cancellation.cancel();
        }
    }
}

#[cfg(test)]
#[path = "invocation_input_tests.rs"]
mod tests;
