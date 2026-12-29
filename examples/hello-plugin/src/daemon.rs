//! Ask Bcode's daemon something over an own connection, from the command line and from a surface.
use bcode_client::{BcodeClient, DaemonAvailability};

/// How many clients the running daemon has. None is started for the question.
///
/// It is asked in a task, as most code with a connection does it: in an installed plugin the
/// program polls the task, on a thread of its own.
pub async fn ask() -> Result<String, String> {
    let question = switchy_async::task::spawn(async {
        BcodeClient::default_endpoint_without_runtime_context()
            .with_daemon_availability(DaemonAvailability::RequireRunning)
            .server_status()
            .await
    });
    match question.await {
        Ok(Ok(status)) => Ok(format!(
            "The daemon has {} clients.",
            status.connected_client_count
        )),
        Ok(Err(_)) => Err("no daemon answers".to_owned()),
        Err(_) => Err("the question ended early".to_owned()),
    }
}
