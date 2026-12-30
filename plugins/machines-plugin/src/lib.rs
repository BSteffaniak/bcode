#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! `bcode machine`: create, reach and remove remote machines that run Bcode.
//!
//! This plugin knows no service. Every enabled plugin that serves `machine-provider/v1` offers its
//! machines here. With the feature `tui` it also has a control panel for them, which `bcode machine`
//! and `/machines` show.

mod accounts;
mod again;
mod begin;
mod care;
mod carry;
mod channel;
mod choose;
mod claude;
mod clear;
pub mod cli;
mod config;
mod copy;
mod credentials;
mod ending;
mod find;
#[cfg(test)]
#[path = "fleet_tests.rs"]
mod fleet;
mod folder;
mod github;
mod held;
mod idle;
mod install;
mod known_sessions;
mod layers;
mod limit;
mod look;
mod next;
mod now;
mod overview;
#[cfg(test)]
mod own_broker_tests;
mod packs;
#[cfg(feature = "tui")]
mod panel;
mod placement;
mod private;
mod providers;
mod put;
mod record;
mod resize;
mod rest;
mod run;
mod runs;
mod service;
mod setup;
mod share;
mod short;
mod sign_ins;
mod sizing;
mod stores;
mod talk;
mod task;
mod timing;
mod unsaved;
mod work;
mod written;

/// What other plugins need to run Bcode on a machine that they reach.
pub mod there {
    pub use crate::{
        config::{local_path, user_config},
        install::release_script,
        setup::{login, quote},
    };
}

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::{
    ServiceCancellation,
    activation::{self, ActivationContributions},
    notifications,
};
use bmux_plugin_sdk::{
    author::{self, Call, Declarations, Plugin},
    typed_dispatch::TypedServiceEventSink,
};
use std::{
    collections::BTreeSet,
    future::{Future, ready},
};

const PLUGIN_ID: &str = "bcode.machines";
/// The command that opens the control panel, and the kind of its surface.
const OPEN: &str = "machines.open";
const SURFACE: &str = "machines";

/// Machine commands.
#[derive(Default)]
pub struct MachinesPlugin {
    runs: runs::service::Runs,
}

impl MachinesPlugin {
    const fn runs(&self) -> &runs::service::Runs {
        &self.runs
    }
}

impl Plugin for MachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_command::contract::v1::Commands>()
            .provide::<dyn bcode_machine_models::accounts::v1::Accounts>()
            .provide::<dyn bcode_machine_models::runs::v1::MachineRuns>()
            .provide::<dyn bcode_machine_models::folders::v1::MachineFolders>()
            .provide::<dyn notifications::contract::v1::PluginNotificationProvider>()
            .provide::<dyn bcode_session_elsewhere::contract::v1::ElsewhereSessions>()
            .extend::<activation::point::Point>();
    }

    /// Go on with the work of machines that ended while this computer was off. This runs as the
    /// daemon starts.
    fn activate(
        &self,
        _cx: &mut author::Activation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        carry::wake();
        self.runs.wake();
        ready(Ok(()))
    }
}

impl activation::point::Behavior for MachinesPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        ready(activation::contributions(&[open_command()], &[]))
    }
}

/// Tells of commands on machines that began or ended, for as long as the host wants to know.
impl notifications::contract::v1::PluginNotificationProvider for MachinesPlugin {
    fn watch(
        &self,
        _cx: &Call,
        request: notifications::WatchSubject,
        events: TypedServiceEventSink<notifications::PluginNotification>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        ready(
            if request.interface_id == bcode_machine_models::runs::INTERFACE_ID_STR {
                let cancellation = ServiceCancellation::from_shared(cancellation);
                self.runs.feed().serve(&events, &cancellation);
                Ok(())
            } else {
                Err(author::Error::service(
                    "unsupported_interface",
                    "the machines plugin tells only of the commands on machines",
                ))
            },
        )
    }
}

/// `/machines`. It is contributed, not listed.
impl bcode_command::contract::v1::Commands for MachinesPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        ready(Err(author::Error::service(
            "unsupported_operation",
            "the command is contributed instead of listed",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        ready(Ok(invoke(&request)))
    }
}

/// The sessions on machines, for Bcode's session list.
impl bcode_session_elsewhere::contract::v1::ElsewhereSessions for MachinesPlugin {
    fn list_sessions(
        &self,
        _cx: &Call,
        request: bcode_session_elsewhere::ListElsewhereSessionsRequest,
    ) -> impl Future<Output = author::Result<bcode_session_elsewhere::ListElsewhereSessionsResponse>>
    + Send {
        ready(Ok(known_sessions::list(&request)))
    }
}

fn open_command() -> CommandContribution {
    CommandContribution {
        id: OPEN.to_owned(),
        title: "Machines".to_owned(),
        description: Some("See and steer all machines and the agents on them".to_owned()),
        category: Some("machines".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
            command_id: OPEN.to_owned(),
        },
        slash: Some(SlashCommandContribution {
            name: "machines".to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::None,
    }
}

fn invoke(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    let known = request.command_id == OPEN;
    InvokeCommandResponse {
        success: known,
        message: (!known).then(|| "unknown machines command".to_owned()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: if known {
            vec![CommandEffect::OpenPluginSurface {
                surface_kind: SURFACE.to_owned(),
                instance_id: SURFACE.to_owned(),
                options: serde_json::json!({}),
            }]
        } else {
            Vec::new()
        },
    }
}

/// The control panel inside Bcode's terminal interface.
#[cfg(feature = "tui")]
#[must_use]
pub fn tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    panel::surface::tui_registry()
}

/// Return the plugin-owned local CLI contribution for bundled hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// The same for `bcode accounts`.
#[must_use]
pub fn accounts_cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    accounts::registration()
}

bcode_plugin_sdk::declared_plugin!(
    MachinesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::accounts::SERVICE_DESCRIPTOR,
            bcode_machine_models::accounts_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::runs::SERVICE_DESCRIPTOR,
            bcode_machine_models::runs_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::folders::SERVICE_DESCRIPTOR,
            bcode_machine_models::runs_bpdl::SERVICE_PACKAGES
        ),
        (
            notifications::contract::SERVICE_DESCRIPTOR,
            bcode_plugin_models::notification::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_session_elsewhere::contract::SERVICE_DESCRIPTOR,
            bcode_session_elsewhere::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        #[cfg(feature = "tui")]
        frontend: Some(tui_registry),
        ..Default::default()
    },
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_opens_the_declared_surface() {
        let request = |id: &str| InvokeCommandRequest {
            command_id: id.to_owned(),
            args: std::collections::BTreeMap::new(),
            context: None,
        };
        let opened = invoke(&request(OPEN));
        assert!(opened.success);
        let manifest: toml::Table = PLUGIN_MANIFEST.parse().expect("manifest");
        let declared = manifest["tui_surfaces"][0]["kind"].as_str();
        assert!(matches!(
            &opened.effects[..],
            [CommandEffect::OpenPluginSurface { surface_kind, .. }]
                if Some(&**surface_kind) == declared
        ));
        assert!(!invoke(&request("other")).success);
    }

    #[test]
    fn definition_is_the_embedded_declaration() {
        assert_eq!(plugin_definition().metadata.plugin_id, "bcode.machines");
    }
}
