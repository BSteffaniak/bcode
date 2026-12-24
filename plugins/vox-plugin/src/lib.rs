#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! User-operated Vox integration. The daemon never owns microphone capture.

pub mod frontend;
pub mod service;
#[cfg(feature = "tui")]
pub mod tui;
#[cfg(feature = "tui")]
pub use tui::tui_registry;

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandExecution, CommandList, CommandOwner,
    CommandSessionRequirement, CommandSurface, InvokeCommandRequest, InvokeCommandResponse,
    SlashCommandContribution,
};
use bcode_plugin_sdk::activation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use service::contract::vox_actions::{self, v1::VoxActions};
use service::contract::vox_status::{self, v1::VoxStatus};
use std::collections::BTreeSet;

/// Owning plugin identity.
pub const PLUGIN_ID: &str = "bcode.vox";

/// Discoverable user commands; none is a model-callable tool.
#[must_use]
pub fn commands() -> Vec<CommandContribution> {
    ["start", "stop", "toggle", "cancel", "status"]
        .into_iter()
        .map(|name| {
            let id = format!("vox.{name}");
            CommandContribution {
                id: id.clone(),
                title: format!("Vox: {name}"),
                description: Some("Control dictation on the attached local frontend only".into()),
                category: Some("vox".into()),
                surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
                slash: Some(SlashCommandContribution {
                    name: format!("vox-{name}"),
                    aliases: BTreeSet::new(),
                }),
                arguments: Vec::new(),
                session: CommandSessionRequirement::Optional,
                execution: CommandExecution::Normal,
                owner: CommandOwner::Plugin {
                    plugin_id: PLUGIN_ID.into(),
                },
                action: CommandAction::Plugin {
                    plugin_id: PLUGIN_ID.into(),
                    command_id: id,
                },
                caller_execution: false,
                workspace: bcode_command::CommandWorkspaceRequirement::Required,
            }
        })
        .collect()
}

/// Daemon-side discovery and fail-closed service provider.
///
/// There is deliberately no installation API for microphone resources here.
#[derive(Default)]
pub struct VoxPlugin;

impl Plugin for VoxPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .provide::<dyn VoxActions>()
            .provide::<dyn VoxStatus>()
            .extend::<activation::point::Point>();
    }
}

/// The Vox commands, contributed when the plugin activates.
impl activation::point::Behavior for VoxPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&commands(), &[]))
    }
}

impl Commands for VoxPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "Unsupported Vox command operation",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(
            service::check_command_size(&request)
                .and_then(|()| service::command(&request, None))
                .map_err(|(code, message)| author::Error::service(code, message)),
        )
    }
}

impl VoxActions for VoxPlugin {
    fn action(
        &self,
        _cx: &Call,
        action: service::Action,
    ) -> impl Future<
        Output = author::Result<Result<service::ActionResponse, vox_actions::VoxFailure>>,
    > + Send {
        std::future::ready(Ok(service::accept_action(action, None)))
    }
}

impl VoxStatus for VoxPlugin {
    fn status(
        &self,
        _cx: &Call,
    ) -> impl Future<
        Output = author::Result<Result<service::StatusResponse, vox_status::VoxFailure>>,
    > + Send {
        std::future::ready(Ok(service::read_status(None)))
    }
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    VoxPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            vox_actions::SERVICE_DESCRIPTOR,
            service::contract::SERVICE_PACKAGES
        ),
        (
            vox_status::SERVICE_DESCRIPTOR,
            service::contract::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(tui_registry),
        ..registrations
    };
    registrations
}
