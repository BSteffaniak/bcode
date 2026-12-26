//! The daemon-side triage dispatcher.

use bcode_client::BcodeClient;
use bcode_feedback_client::worker::{WorkerOptions, run_with_candidates};
use bcode_model_provider_runtime::{ProviderRuntimeError, ProviderTask, RetainedRuntime};

/// Start delivering the queued triage requests and reports of this daemon's store on `runtime`,
/// until the runtime is released.
///
/// It connects to this process's default endpoint, which is scoped to the state location the
/// daemon serves. The daemon identifies that location either by its resolved location or by the
/// process's runtime scope, depending on how it started, and the handshake accepts only the
/// identity it uses; the dispatcher offers the resolved location first and the runtime scope
/// second, and either way the handshake rejects a daemon serving another location. The client
/// never starts a daemon.
///
/// # Errors
/// Returns why the state location does not resolve, the runtime does not start, or a released
/// runtime refuses the dispatcher.
pub fn start(runtime: &RetainedRuntime) -> Result<(), String> {
    let location = bcode_config::resolve_state_location_set(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(bcode_config::default_state_dir()),
            profile: None,
        },
    )
    .map_err(|error| error.to_string())?
    .primary()
    .clone();
    let clients = vec![
        BcodeClient::for_state_location(bcode_ipc::default_endpoint(), &location),
        BcodeClient::new(bcode_ipc::default_endpoint()),
    ];
    // Dropping the handle leaves the dispatcher running.
    dispatch(runtime, clients)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// Dispatch through `clients` on `runtime`, whose release ends the dispatcher whatever it is
/// waiting for.
fn dispatch(
    runtime: &RetainedRuntime,
    clients: Vec<BcodeClient>,
) -> Result<ProviderTask<()>, ProviderRuntimeError> {
    let options = WorkerOptions::new(bcode_feedback_client::holder("daemon"));
    runtime.get()?.try_spawn(run_with_candidates(
        clients,
        options,
        std::future::pending(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_the_runtime_ends_the_dispatcher() {
        let dir = tempfile::tempdir().unwrap();
        // No daemon listens here, so the dispatcher keeps waiting for its next pass.
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(dir.path().join("absent.sock"));
        let runtime = RetainedRuntime::default();
        let dispatcher = dispatch(&runtime, vec![BcodeClient::new(endpoint)]).unwrap();
        assert!(!dispatcher.is_finished());
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(runtime.release(std::time::Duration::from_secs(5)))
            .unwrap();
        assert!(dispatcher.is_finished());
        assert!(dispatch(&runtime, Vec::new()).is_err());
    }
}
