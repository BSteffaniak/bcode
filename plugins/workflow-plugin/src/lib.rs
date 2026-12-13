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
//!   with, collected from the enabled plugins through [`plugin_services`];
//! * [`agent`]: the `agent` step, a child bcode session;
//! * [`tools`]: the agent tools (`workflow.run`, `workflow.spawn`, `workflow.edit_plan`,
//!   `workflow.context`, `workflow.signal`);
//! * `bcode workflows`, the command line over the service;
//! * `/workflows` (with the `tui` feature): the workflow UI as a bcode surface, and run cards
//!   in the transcript ([`tui`]); its argument completes in the composer ([`completion`]).
//!
//! The server only routes service calls here; it holds no workflow logic. Disabling the
//! plugin removes workflows and nothing else: runs stay in the store, and a daemon with the
//! plugin enabled picks them up.

pub mod agent;
mod cli;
pub mod completion;
pub mod config;
pub mod glance;
pub mod host;
pub mod plugin_services;
pub mod registration;
pub mod tools;
#[cfg(feature = "tui")]
pub mod tui;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use bcode_plugin_sdk::prelude::*;
use bcode_workflow::PluginServices;
use bcode_workflow::models::Diagnostic;
use bcode_workflow::plugin::ContributionOptions;
use bcode_workflow_plugin_models::{WORKFLOW_SERVICE_INTERFACE_ID, error};

use crate::agent::sessions::{
    AgentSessions, ApplicationSessions, Attach, Attachment, CandidateSessions,
    INCOMPATIBLE_STATE_LOCATION, SessionError,
};
use crate::config::WorkflowConfig;
use crate::host::{Autostart, HostOptions, HostStorage, WorkflowHost, process_owner};
use crate::plugin_services::ApplicationPluginServices;
use crate::registration::{Registrations, collect_registrations, linked_runtimes, linked_steps};

pub use bcode_workflow_plugin_models as models;

/// The workflow plugin.
#[derive(Default)]
pub struct WorkflowPlugin {
    host: Mutex<Option<Arc<WorkflowHost>>>,
}

/// Clients of the daemon serving this process: one bound to the resolved state location, then
/// one in the process's runtime scope.
fn daemon_clients() -> Result<[bcode_client::BcodeClient; 2], String> {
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
    Ok([located, scoped])
}

/// The session application agent steps use in this process: a client of the daemon serving
/// this process's state location, offering the resolved location first and the process's
/// runtime scope second.
fn daemon_sessions() -> Result<Arc<dyn AgentSessions>, String> {
    let [located, scoped] = daemon_clients()?;
    Ok(Arc::new(CandidateSessions::new(vec![
        client_sessions(located),
        client_sessions(scoped),
    ])))
}

/// The daemon's enabled plugins as the engine reaches them: through the first daemon client
/// that lists them. When none does, no plugin is enabled and a diagnostic says why.
async fn daemon_plugin_services() -> (Arc<dyn PluginServices>, BTreeSet<String>, Vec<Diagnostic>) {
    let mut failures = Vec::new();
    match daemon_clients() {
        Ok(clients) => {
            for client in clients {
                match client.plugin_services().await {
                    Ok(listing) => {
                        let services = ApplicationPluginServices::new(client, listing);
                        let enabled = services.enabled_plugins();
                        return (Arc::new(services), enabled, Vec::new());
                    }
                    Err(error) => failures.push(error.to_string()),
                }
            }
        }
        Err(error) => failures.push(error),
    }
    let services = ApplicationPluginServices::new(
        bcode_client::BcodeClient::new(bcode_ipc::default_endpoint()),
        Vec::new(),
    );
    let diagnostic = Diagnostic::warning(
        "plugin_services_unavailable",
        format!(
            "the daemon's plugins could not be listed, so no plugin contributes to workflows: {}",
            failures.join("; ")
        ),
    );
    (Arc::new(services), BTreeSet::new(), vec![diagnostic])
}

/// What this process's engine runs: the base kinds and agent step over `sessions`, plus what
/// the daemon's enabled plugins contribute.
async fn hosted_registrations(sessions: Arc<dyn AgentSessions>) -> Registrations {
    let (services, enabled, diagnostics) = daemon_plugin_services().await;
    collect_registrations(
        &services,
        &enabled,
        sessions,
        &linked_steps(),
        &linked_runtimes(),
        ContributionOptions::default(),
    )
    .await
    .with_diagnostics(diagnostics)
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
        registrations: Box::new(move || Box::pin(hosted_registrations(sessions))),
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

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        self.register_commands_concurrent(registrar)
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
    /// begins driving runs (and the webhook listener, when configured) after the configured
    /// start delay or at the first service call.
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

    fn register_commands_concurrent(&self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        registrar
            .register(&open_command())
            .map_err(|error| PluginError::failed(error.to_string()))
    }

    /// Stop the engine host, its triggers and its webhook listener.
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
        if context.request.interface_id == bcode_tool::TOOL_SERVICE_INTERFACE_ID {
            return tools::invoke_service(self.host().as_deref(), &context);
        }
        if context.request.interface_id == bcode_command::COMMAND_INTERFACE_ID {
            return invoke_command(&context.request);
        }
        if context.request.interface_id == bcode_plugin_sdk::composer::COMPOSER_INTERFACE_ID {
            return complete(self.host().as_deref(), &context);
        }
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
        if context.request.operation == bcode_workflow_plugin_models::op::SESSION_GLANCE {
            return session_glance(&host, &context.request);
        }
        match host.call(&context.request.operation, &context.request.payload) {
            Ok(payload) => ServiceResponse::ok(payload),
            Err(failure) => ServiceResponse::error(failure.code, failure.message),
        }
    }
}

/// The command `/workflows` (and the palette's "Workflows: Open") runs.
pub const OPEN_COMMAND: &str = "workflows.open";

/// The surface it opens.
pub const SURFACE_KIND: &str = bcode_workflow_plugin_models::SURFACE_KIND;

/// Surface option naming a catalog entry to launch or a run to open.
pub const TARGET_OPTION: &str = bcode_workflow_plugin_models::SURFACE_TARGET_OPTION;

/// The `/workflows` command: opens the workflow UI, at the launch form of the catalog entry
/// or the run its argument names.
#[must_use]
pub fn open_command() -> bcode_command::CommandContribution {
    bcode_command::CommandContribution {
        id: OPEN_COMMAND.into(),
        title: "Workflows: Open".into(),
        description: Some(
            "Discover, start and watch workflows; a workflow name opens its launch form, a \
             run id its run"
                .into(),
        ),
        category: Some("workflow".into()),
        surfaces: BTreeSet::from([
            bcode_command::CommandSurface::Palette,
            bcode_command::CommandSurface::Slash,
        ]),
        slash: Some(bcode_command::SlashCommandContribution {
            name: "workflows".into(),
            aliases: BTreeSet::new(),
        }),
        arguments: vec![bcode_command::CommandArgumentContribution {
            name: "target".into(),
            kind: bcode_command::CommandArgumentKind::String,
            required: false,
            description: Some("A workflow name or a run id".into()),
        }],
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: bcode_command::CommandOwner::Plugin {
            plugin_id: bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID.into(),
        },
        action: bcode_command::CommandAction::Plugin {
            plugin_id: bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID.into(),
            command_id: OPEN_COMMAND.into(),
        },
    }
}

/// Answer `/workflows`: open the workflow surface, at the catalog entry or run its argument
/// names.
fn invoke_command(request: &ServiceRequest) -> ServiceResponse {
    if request.operation != bcode_command::OP_INVOKE_COMMAND {
        return ServiceResponse::error("unsupported_operation", "unsupported workflow command");
    }
    let Ok(request) = request.payload_json::<bcode_command::InvokeCommandRequest>() else {
        return ServiceResponse::error("invalid_request", "invalid workflow command");
    };
    if request.command_id != OPEN_COMMAND {
        return ServiceResponse::error("unknown_command", "unknown workflow command");
    }
    let target = ["arguments", "target"]
        .iter()
        .find_map(|name| request.args.get(*name))
        .map(|text| text.trim())
        .filter(|text| !text.is_empty());
    let options = target.map_or_else(
        || serde_json::json!({}),
        |target| serde_json::json!({ TARGET_OPTION: target }),
    );
    ServiceResponse::json(&bcode_command::InvokeCommandResponse {
        success: true,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![bcode_command::CommandEffect::OpenPluginSurface {
            surface_kind: SURFACE_KIND.into(),
            instance_id: SURFACE_KIND.into(),
            options,
        }],
    })
    .unwrap_or_else(|error| ServiceResponse::error("encode_failed", error.to_string()))
}

/// Answer a glance at an agent step's session, read through this process's daemon clients.
fn session_glance(host: &WorkflowHost, request: &ServiceRequest) -> ServiceResponse {
    let Ok(request) = request.payload_json::<bcode_workflow_plugin_models::SessionGlanceRequest>()
    else {
        return ServiceResponse::error(error::INVALID_REQUEST, "invalid session glance request");
    };
    let clients = match daemon_clients() {
        Ok(clients) => clients,
        Err(message) => return ServiceResponse::error(error::UNAVAILABLE, message),
    };
    let mut failures = Vec::new();
    for client in clients {
        let session = request.session.clone();
        match host.run_blocking(async move { glance::read(&client, &session).await }) {
            Ok(Ok(glance)) => {
                return ServiceResponse::json(&glance).unwrap_or_else(|failure| {
                    ServiceResponse::error(error::FAILED, failure.to_string())
                });
            }
            Ok(Err(message)) => failures.push(message),
            Err(failure) => return ServiceResponse::error(failure.code, failure.message),
        }
    }
    ServiceResponse::error(error::NOT_FOUND, failures.join("; "))
}

/// Answer a composer search for `/workflows <target>`.
fn complete(host: Option<&WorkflowHost>, context: &NativeServiceContext) -> ServiceResponse {
    use bcode_plugin_sdk::composer::{ComposerSearchRequest, OP_COMPOSER_SEARCH};
    let request = &context.request;
    if request.operation != OP_COMPOSER_SEARCH {
        return ServiceResponse::error("unsupported_operation", "unsupported composer operation");
    }
    let Ok(request) = request.payload_json::<ComposerSearchRequest>() else {
        return ServiceResponse::error("invalid_request", "invalid composer request");
    };
    if (!request.contribution_id.is_empty()
        && request.contribution_id != completion::CONTRIBUTION_ID)
        || request.validate().is_err()
    {
        return ServiceResponse::error("invalid_request", "invalid composer request");
    }
    let workspace = completion::workspace(context);
    ServiceResponse::json(&completion::search(host, workspace, &request)).unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "could not encode composer snapshot")
    })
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
        #[cfg(feature = "tui")]
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
    .with_composer(completion::composer_registry)
}

bcode_plugin_sdk::define_plugin!(
    concurrent WorkflowPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

#[cfg(test)]
mod tests;
