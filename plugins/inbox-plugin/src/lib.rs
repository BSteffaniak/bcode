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

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_inbox_plugin_models::{
    INBOX_PLUGIN_ID, INBOX_SURFACE_KIND, InboxSummary, SummaryRequest, contract,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;
use std::time::Duration;

/// The command `/inbox` (and the palette's "Inbox: Open") runs.
pub const OPEN_COMMAND: &str = bcode_inbox_plugin_models::INBOX_OPEN_COMMAND;

/// Return the plugin-owned CLI grammar and invocation adapter.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// The inbox plugin.
#[derive(Default)]
pub struct InboxPlugin {
    runtime: RetainedRuntime,
}

impl Plugin for InboxPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .provide::<dyn contract::v1::Inbox>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl activation::point::Behavior for InboxPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[open_command()], &[]))
    }
}

impl Commands for InboxPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "inbox commands are contributed, not listed",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(Ok(invoke_command(&request)))
    }
}

impl contract::v1::Inbox for InboxPlugin {
    fn summary(
        &self,
        _cx: &Call,
        request: SummaryRequest,
    ) -> impl Future<Output = author::Result<InboxSummary>> + Send {
        service::summary(&self.runtime, request)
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
}

bcode_plugin_sdk::declared_plugin!(
    InboxPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_inbox_plugin_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_and_command_are_the_inbox() {
        assert_eq!(plugin_definition().metadata.plugin_id, INBOX_PLUGIN_ID);
        let command = open_command();
        assert_eq!(command.slash.as_ref().unwrap().name, "inbox");
        // The host runs `/inbox` even from a session whose working directory is gone, as it
        // reads the declaration the plugin contributes.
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
        let response = invoke_command(&request);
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
