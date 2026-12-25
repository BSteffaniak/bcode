#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! bcode's workflow plugin: hosts the durable workflow engine in the daemon and serves it.
//!
//! * [`host`]: the engine's thread in the daemon, with its store in bcode's state directory,
//!   run driving, lease heartbeats, trigger supervision and catalog discovery from the
//!   standard roots;
//! * the `workflow/v1` service, whose BPDL contract is generated into
//!   `bcode_workflow_plugin_models::contract`, and the plugin's other services ([`provider`]);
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
mod provider;
pub mod registration;
pub mod tools;
#[cfg(feature = "tui")]
pub mod tui;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_workflow::PluginServices;
use bcode_workflow::models::Diagnostic;
use bcode_workflow::plugin::ContributionOptions;
use bcode_workflow_plugin_models::contract;

use crate::agent::sessions::{AgentSessions, ApplicationSessions, CandidateSessions, Release};
use crate::config::WorkflowConfig;
use crate::host::{Autostart, HostOptions, HostStorage, WorkflowHost, process_owner};
use crate::plugin_services::ApplicationPluginServices;
use crate::registration::{Registrations, collect_registrations, linked_runtimes};

pub use bcode_workflow_plugin_models as models;

/// The workflow plugin.
#[derive(Default)]
pub struct WorkflowPlugin {
    /// Calls wait here for the engine and the host, not on the host's executor.
    runtime: RetainedRuntime,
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
async fn daemon_plugin_services() -> (Arc<dyn PluginServices>, Vec<Diagnostic>) {
    let mut failures = Vec::new();
    match daemon_clients() {
        Ok(clients) => {
            for client in clients {
                let listed = client.plugin_services().await;
                client.release_idle_connections();
                match listed {
                    Ok(listing) => {
                        let release = releasing(&client);
                        let services =
                            ApplicationPluginServices::new(client, listing).with_release(release);
                        return (Arc::new(services), Vec::new());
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
    (Arc::new(services), vec![diagnostic])
}

/// What this process's engine runs: the base kinds and agent step over `sessions`, plus what
/// the daemon's enabled plugins contribute.
async fn hosted_registrations(sessions: Arc<dyn AgentSessions>) -> Registrations {
    let (services, diagnostics) = daemon_plugin_services().await;
    collect_registrations(
        &services,
        sessions,
        &linked_runtimes(),
        ContributionOptions::default(),
    )
    .await
    .with_diagnostics(diagnostics)
}

/// Sessions through `client`. The daemon reschedules a session whose previous daemon died
/// on its own, so nothing needs to stay attached to it.
fn client_sessions(client: bcode_client::BcodeClient) -> Arc<dyn AgentSessions> {
    let release = releasing(&client);
    Arc::new(ApplicationSessions::new(client).with_release(release))
}

/// Give back `client`'s idle connections. The daemon counts every open connection as an
/// attached client, and attached clients keep it from stopping when idle; the engine's own
/// connections to its daemon must not, so they are held only while a call runs.
fn releasing(client: &bcode_client::BcodeClient) -> Release {
    let client = client.clone();
    Arc::new(move || client.release_idle_connections())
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
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

/// The plugin-owned `bcode workflows` command.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// The plugin's command line, terminal surfaces and composer grammar.
fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        #[cfg(feature = "tui")]
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
    .with_composer(completion::composer_registry)
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    WorkflowPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_workflow_plugin_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_plugin_sdk::composer::contract::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::composer::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod tests;
