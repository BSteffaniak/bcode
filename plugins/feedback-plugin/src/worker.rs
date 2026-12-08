//! The daemon-side triage dispatcher thread.

use std::path::Path;

use bcode_client::BcodeClient;
use bcode_feedback_client::worker::{WorkerOptions, run_with_candidates};

/// A running dispatcher; stops when told to or when its plugin is dropped.
pub struct Dispatcher {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Dispatcher {
    /// Start delivering the queued triage requests and reports of this daemon's store.
    ///
    /// It connects to this process's default endpoint, which is scoped to the state location
    /// the daemon serves. The daemon identifies that location either by its resolved location
    /// or by the process's runtime scope, depending on how it started, and the handshake
    /// accepts only the identity it uses; the dispatcher offers the resolved location first
    /// and the runtime scope second, and either way the handshake rejects a daemon serving
    /// another location. With no explicit directory, the location is this process's default.
    /// The client never starts a daemon.
    pub fn start(state_dir: Option<&Path>) -> Result<Self, String> {
        let root = state_dir.map_or_else(bcode_config::default_state_dir, Path::to_owned);
        let location = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(root),
                profile: None,
            },
        )
        .map_err(|error| error.to_string())?
        .primary()
        .clone();
        let mut clients = vec![BcodeClient::for_state_location(
            bcode_ipc::default_endpoint(),
            &location,
        )];
        if state_dir.is_none() {
            clients.push(BcodeClient::new(bcode_ipc::default_endpoint()));
        }
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let options = WorkerOptions::new(bcode_feedback_client::holder("daemon"));
        std::thread::Builder::new()
            .name("bcode-feedback-dispatch".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "feedback: triage dispatcher has no runtime");
                        return;
                    }
                };
                runtime.block_on(run_with_candidates(clients, options, async move {
                    let _ = stopped.await;
                }));
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { stop: Some(stop) })
    }

    /// Stop after the current pass.
    pub fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
