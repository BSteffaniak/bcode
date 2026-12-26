#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Disableable usage reporting presentation.

mod cli;

/// Return the plugin-owned CLI grammar and its invocation adapter for static packaging.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}
pub mod tui;

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;

const OPEN_COMMAND: &str = "usage.open";

/// Usage dashboard command provider.
#[derive(Default)]
pub struct UsagePlugin;

impl Plugin for UsagePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for UsagePlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[open_command()], &[]))
    }
}

impl Commands for UsagePlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_interface",
            "unsupported usage operation",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(invoke_command(&request))
    }
}

fn open_command() -> CommandContribution {
    CommandContribution {
        id: OPEN_COMMAND.into(),
        title: "Usage: Open Dashboard".into(),
        description: Some("Compare recorded estimated model costs".into()),
        category: Some("usage".into()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: "usage".into(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: "bcode.usage".into(),
        },
        action: CommandAction::Plugin {
            plugin_id: "bcode.usage".into(),
            command_id: OPEN_COMMAND.into(),
        },
        caller_execution: false,
        // Only opens a surface; never reads or writes the workspace.
        workspace: bcode_command::CommandWorkspaceRequirement::None,
    }
}

fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    if request.command_id != OPEN_COMMAND {
        return Err(author::Error::service(
            "unknown_command",
            "unknown usage command",
        ));
    }
    Ok(InvokeCommandResponse {
        success: true,
        message: Some("Usage reports are estimated snapshots; collect sources explicitly.".into()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::OpenPluginSurface {
            surface_kind: "usage-dashboard".into(),
            instance_id: "usage-dashboard".into(),
            options: serde_json::json!({}),
        }],
    })
}

/// Capabilities of the plugin's frontend component, which is separate from its backend instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    UsagePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_command::contract::SERVICE_DESCRIPTOR,
        bcode_command::bpdl::SERVICE_PACKAGES
    )],
    frontend = product_registrations(),
);

#[cfg(test)]
mod shared_definition_tests {
    #[test]
    fn usage_cli_keeps_explicit_collection_conflicts() {
        let registration = super::cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from(["usage", "--summary", "--to-ms", "100"])
            .expect("usage summary grammar");
        assert!((registration.requires_daemon)(&matches));
        assert!(
            (registration.command)()
                .try_get_matches_from(["usage", "--summary", "--csv"])
                .is_err()
        );
        assert_eq!(super::plugin_definition().metadata.plugin_id, "bcode.usage");
    }

    #[test]
    fn opening_usage_returns_its_dashboard_surface() {
        let command = super::open_command();
        assert_eq!(command.id, super::OPEN_COMMAND);
        let response = super::invoke_command(&request(&command.id)).expect("usage opens");
        assert!(response.success);
        assert!(matches!(
            response.effects.as_slice(),
            [bcode_command::CommandEffect::OpenPluginSurface { surface_kind, .. }]
                if surface_kind == "usage-dashboard"
        ));
    }

    #[test]
    fn other_commands_are_refused_with_a_stable_code() {
        let error = super::invoke_command(&request("usage.other")).expect_err("unknown command");
        assert_eq!(error.service_code(), Some("unknown_command"));
    }

    fn request(command_id: &str) -> bcode_command::InvokeCommandRequest {
        bcode_command::InvokeCommandRequest {
            command_id: command_id.into(),
            args: std::collections::BTreeMap::new(),
            context: None,
        }
    }
}
