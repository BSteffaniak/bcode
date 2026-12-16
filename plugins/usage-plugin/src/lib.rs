#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Disableable usage reporting presentation.

mod cli;

/// Return the plugin-owned CLI grammar and invocation adapter for either packaging mode.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}
pub mod tui;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::prelude::*;
use std::collections::BTreeSet;

/// Usage dashboard command provider.
#[derive(Default)]
pub struct UsagePlugin;
impl RustPlugin for UsagePlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        registrar
            .register(&CommandContribution {
                id: "usage.open".into(),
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
                    command_id: "usage.open".into(),
                },
                caller_execution: false,
                // Only opens a surface; never reads or writes the workspace.
                workspace: bcode_command::CommandWorkspaceRequirement::None,
            })
            .map_err(|error| PluginError::failed(error.to_string()))
    }
    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if !command_service::is_command_request(&context.request)
            || context.request.operation != bcode_command::contract::OP_INVOKE.as_str()
        {
            return ServiceResponse::error("unsupported_interface", "unsupported usage operation");
        }
        let Ok(request) = command_service::decode_invoke(&context.request) else {
            return ServiceResponse::error("invalid_request", "invalid usage command");
        };
        if request.command_id != "usage.open" {
            return ServiceResponse::error("unknown_command", "unknown usage command");
        }
        command_service::respond(&InvokeCommandResponse {
            success: true,
            message: Some(
                "Usage reports are estimated snapshots; collect sources explicitly.".into(),
            ),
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
}

/// Static bundled plugin entry point.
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
}

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::define_plugin!(
    serial UsagePlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);
/// Bind host-authorized invocation capabilities to the shared definition.
#[must_use]
pub fn plugin_definition_with_host(
    host: impl Fn(
        bcode_plugin_sdk::definition::PluginCreateContext,
    ) -> std::sync::Arc<dyn bcode_plugin_sdk::definition::ProductInvocationHost>
    + Send
    + Sync
    + 'static,
) -> bcode_plugin_sdk::definition::PluginDefinition {
    bcode_plugin_sdk::definition::rust_plugin_definition_with_registrations::<UsagePlugin>(
        plugin_definition().metadata,
        product_registrations(),
        host,
    )
}
