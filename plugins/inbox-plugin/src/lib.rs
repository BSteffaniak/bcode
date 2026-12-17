#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The inbox: everything in the daemon waiting on a person, in one place, with actions.
//!
//! * [`collect`] aggregates pending permissions, pending tool exchanges (questions and forms)
//!   and open workflow gates into [`bcode_inbox_plugin_models::AttentionItem`]s, related to
//!   the viewing session and ordered "mine first, oldest first".
//! * [`actions`] routes a decision to the item's own source; the inbox grants no authority.
//! * `bcode inbox` lists and acts from the command line; `/inbox` opens the [`tui`] surface.
//! * The `inbox/v1` service answers `summary` with counts
//!   and the first few items, for cheap indicators.

pub mod actions;
mod cli;
pub mod collect;
mod error;
mod service;
pub mod source;
pub mod tui;

#[cfg(test)]
mod test_support;

pub use error::InboxError;

pub use bcode_inbox_plugin_models as models;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_inbox_plugin_models::{INBOX_PLUGIN_ID, INBOX_SURFACE_KIND, contract};
use bcode_plugin_sdk::prelude::*;
use std::collections::BTreeSet;

/// The command `/inbox` (and the palette's "Inbox: Open") runs.
pub const OPEN_COMMAND: &str = bcode_inbox_plugin_models::INBOX_OPEN_COMMAND;

/// Return the plugin-owned CLI grammar and invocation adapter.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// The inbox plugin.
#[derive(Default)]
pub struct InboxPlugin;

impl RustPlugin for InboxPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        registrar
            .register(&open_command())
            .map_err(|error| PluginError::failed(error.to_string()))
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if command_service::is_command_request(&context.request) {
            return command_service::serve(&context.request, |request| {
                Ok(invoke_command(&request))
            });
        }
        if context.request.interface_id == contract::INTERFACE_ID.as_str() {
            return service::invoke(&context.request);
        }
        ServiceResponse::error(
            "unsupported_interface",
            "unsupported inbox plugin service interface",
        )
    }
}

/// The `/inbox` command contribution.
#[must_use]
pub fn open_command() -> CommandContribution {
    CommandContribution {
        id: OPEN_COMMAND.to_owned(),
        title: "Inbox: Open".to_owned(),
        description: Some(
            "Permissions, questions and workflow gates waiting on you, with actions".to_owned(),
        ),
        category: Some("inbox".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: "inbox".to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: INBOX_PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: INBOX_PLUGIN_ID.to_owned(),
            command_id: OPEN_COMMAND.to_owned(),
        },
        caller_execution: false,
        // Only opens a surface; never reads or writes the workspace.
        workspace: bcode_command::CommandWorkspaceRequirement::None,
    }
}

fn invoke_command(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    if request.command_id != OPEN_COMMAND {
        return InvokeCommandResponse::new(false, Some("unknown inbox command".to_owned()));
    }
    let options = request
        .context
        .as_ref()
        .and_then(bcode_command::CommandInvocationContext::session)
        .map_or_else(
            || serde_json::json!({}),
            |session_id| serde_json::json!({ tui::SESSION_OPTION: session_id.to_string() }),
        );
    InvokeCommandResponse {
        effects: vec![CommandEffect::OpenPluginSurface {
            surface_kind: INBOX_SURFACE_KIND.to_owned(),
            instance_id: "inbox".to_owned(),
            options,
        }],
        ..InvokeCommandResponse::new(true, Some("Opening inbox".to_owned()))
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
    .with_service_contract(bcode_plugin_sdk::definition::ProductServiceContract::new(
        contract::INTERFACE_ID,
        contract::SERVICE_CONTRACT,
        bcode_inbox_plugin_models::bpdl::SERVICE_PACKAGES,
    ))
}

bcode_plugin_sdk::define_plugin!(
    serial InboxPlugin, include_str!("../bcode-plugin.toml"),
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
    bcode_plugin_sdk::definition::rust_plugin_definition_with_registrations::<InboxPlugin>(
        plugin_definition().metadata,
        product_registrations(),
        host,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_and_command_are_the_inbox() {
        assert_eq!(plugin_definition().metadata.plugin_id, INBOX_PLUGIN_ID);
        let command = open_command();
        assert_eq!(command.slash.as_ref().unwrap().name, "inbox");
        // The host runs `/inbox` even from a session whose working directory is gone, as it
        // reads the declaration the registrar delivers.
        let delivered: CommandContribution =
            serde_json::from_value(serde_json::to_value(&command).unwrap()).unwrap();
        assert_eq!(
            delivered.workspace,
            bcode_command::CommandWorkspaceRequirement::None
        );
    }

    #[test]
    fn slash_command_opens_the_surface_for_the_invoking_session() {
        let session_id = bcode_session_models::SessionId::new();
        let request = InvokeCommandRequest {
            command_id: OPEN_COMMAND.to_owned(),
            args: std::collections::BTreeMap::new(),
            context: Some(bcode_command::CommandInvocationContext::new(
                Some(session_id),
                std::path::Path::new("/tmp"),
            )),
        };
        let mut plugin = InboxPlugin;
        let response = plugin.invoke_service(NativeServiceContext {
            plugin_id: INBOX_PLUGIN_ID.to_owned(),
            request: command_service::invoke_request(request).unwrap(),
            config: bcode_plugin_sdk::PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: ServiceBridge::new(
                None,
                std::ptr::null_mut(),
                bcode_plugin_sdk::ServiceCancellation::default(),
            ),
            transient_progress_limits: TransientProgressLimits::default(),
        });
        assert!(response.error.is_none());
        let response = command_service::decode_response(&response.payload).unwrap();
        assert_eq!(
            response.effects,
            [CommandEffect::OpenPluginSurface {
                surface_kind: INBOX_SURFACE_KIND.to_owned(),
                instance_id: "inbox".to_owned(),
                options: serde_json::json!({ tui::SESSION_OPTION: session_id.to_string() }),
            }]
        );
    }
}
