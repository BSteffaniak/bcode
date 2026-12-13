#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! bcode's workflow plugin: hosts the durable workflow engine in the daemon and serves it.
//!
//! * [`host`]: the engine's thread in the daemon, with its store in bcode's state directory,
//!   run driving, lease heartbeats, trigger supervision and catalog discovery from the
//!   standard roots;
//! * the `bcode.workflow/v1` service, whose requests and responses are in
//!   `bcode_workflow_plugin_models`;
//! * [`registration`]: the step kinds, script runtimes and trigger kinds the engine is built
//!   with;
//! * [`agent`]: the `agent` step, a child bcode session;
//! * `bcode workflows`, the command line over the service.
//!
//! The server only routes service calls here; it holds no workflow logic. Disabling the
//! plugin removes workflows and nothing else: runs stay in the store, and a daemon with the
//! plugin enabled picks them up.

pub mod agent;
mod cli;
pub mod config;
pub mod host;
pub mod plugin_services;
pub mod registration;

use std::sync::{Arc, Mutex, PoisonError};

use bcode_plugin_sdk::prelude::*;
use bcode_workflow_plugin_models::{WORKFLOW_SERVICE_INTERFACE_ID, error};

use crate::agent::sessions::{
    AgentSessions, ApplicationSessions, Attach, Attachment, CandidateSessions,
    INCOMPATIBLE_STATE_LOCATION, SessionError,
};
use crate::config::WorkflowConfig;
use crate::host::{Autostart, HostOptions, HostStorage, WorkflowHost, process_owner};
use crate::registration::builtin_registrations;

pub use bcode_workflow_plugin_models as models;

/// The workflow plugin.
#[derive(Default)]
pub struct WorkflowPlugin {
    host: Mutex<Option<Arc<WorkflowHost>>>,
}

/// The session application agent steps use in this process: a client of the daemon serving
/// this process's state location, offering the resolved location first and the process's
/// runtime scope second.
fn daemon_sessions() -> Result<Arc<dyn AgentSessions>, String> {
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
    let located =
        bcode_client::BcodeClient::for_state_location(bcode_ipc::default_endpoint(), &location);
    let scoped = bcode_client::BcodeClient::new(bcode_ipc::default_endpoint());
    Ok(Arc::new(CandidateSessions::new(vec![
        client_sessions(located),
        client_sessions(scoped),
    ])))
}

/// Sessions through `client`, attaching to a session (as a viewer would) to have the daemon
/// schedule it while its awaited turn runs.
fn client_sessions(client: bcode_client::BcodeClient) -> Arc<dyn AgentSessions> {
    let attacher = client.clone();
    let attach: Attach = Arc::new(move |session| {
        let client = attacher.clone();
        Box::pin(async move {
            client
                .watch_session(session, 1)
                .await
                .map(|watcher| Box::new(watcher) as Attachment)
                .map_err(|error| {
                    let message = error.to_string();
                    if message.contains(INCOMPATIBLE_STATE_LOCATION) {
                        SessionError::terminal(INCOMPATIBLE_STATE_LOCATION, message)
                    } else {
                        SessionError::transient("attach_failed", message)
                    }
                })
        })
    });
    Arc::new(ApplicationSessions::new(client).with_attach(attach))
}

/// Start the engine host for this process, as configured.
fn start_host() -> Result<Option<WorkflowHost>, String> {
    let config = WorkflowConfig::load()?;
    if !config.host {
        return Ok(None);
    }
    let sessions = daemon_sessions()?;
    WorkflowHost::start(HostOptions {
        storage: HostStorage::Directory(config.state_dir()),
        registrations: Box::new(move || builtin_registrations(sessions)),
        owner: process_owner(),
        config_dir: Some(bcode_config::default_config_dir()),
        state_dir: Some(bcode_config::default_state_dir()),
        autostart: Autostart::WhenDaemon,
        config,
    })
    .map(Some)
}

impl WorkflowPlugin {
    fn host(&self) -> Option<Arc<WorkflowHost>> {
        self.host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RustPlugin for WorkflowPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn activate(&mut self) -> Result<(), PluginError> {
        self.activate_concurrent()
    }

    fn deactivate(&mut self) -> Result<(), PluginError> {
        self.deactivate_concurrent()
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        self.invoke_service_concurrent(context)
    }
}

impl ConcurrentRustPlugin for WorkflowPlugin {
    /// Start the engine host. Activation runs only for the backend component; the engine
    /// begins driving runs after the configured start delay or at the first service call.
    fn activate_concurrent(&self) -> Result<(), PluginError> {
        let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        if host.is_none() {
            match start_host() {
                Ok(started) => *host = started.map(Arc::new),
                // Workflows are unavailable; the rest of bcode keeps working.
                Err(error) => tracing::warn!(%error, "workflow: engine host not started"),
            }
        }
        Ok(())
    }

    fn deactivate_concurrent(&self) -> Result<(), PluginError> {
        let host = self
            .host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(host) = host {
            host.stop();
        }
        Ok(())
    }

    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id != WORKFLOW_SERVICE_INTERFACE_ID {
            return ServiceResponse::error(
                "unsupported_interface",
                "unsupported workflow plugin service interface",
            );
        }
        let Some(host) = self.host() else {
            return ServiceResponse::error(
                error::UNAVAILABLE,
                "the workflow engine is not hosted in this process",
            );
        };
        match host.call(&context.request.operation, &context.request.payload) {
            Ok(payload) => ServiceResponse::ok(payload),
            Err(failure) => ServiceResponse::error(failure.code, failure.message),
        }
    }
}

/// The plugin-owned `bcode workflows` command.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// Component capabilities retained by the shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::define_plugin!(
    concurrent WorkflowPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

#[cfg(test)]
mod tests;
