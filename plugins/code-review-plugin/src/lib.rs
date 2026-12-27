#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Local Git code review plugin for Bcode.
//!
//! The plugin serves `code-review/v1` (declared in BPDL with the review's model) over the
//! `bcode_code_review` data layer and Git topology discovery as `review-discovery/v1`, offers the
//! review to agents as `code_review.*` tools ([`tools`]), and contributes the `diff.toggle`
//! palette command. With the `tui` feature it also contributes the review app's keymap actions to
//! bcode's keymap and registers the `bcode review` command, which runs the `bcode_code_review_ui`
//! app in process.

#[cfg(feature = "tui")]
mod cli;

mod service;
pub mod tools;
#[cfg(feature = "tui")]
pub mod tui;

pub use bcode_code_review::{CodeReviewConfig, CodeReviewStateLocation};
use bcode_code_review_models::{code_review_contract, review_discovery_contract};
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::{PluginConfigContext, activation};
use bcode_tool::{
    ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::sync::Arc;
use std::time::Duration;

/// Local code review plugin.
#[derive(Default)]
pub struct CodeReviewPlugin {
    /// Repository read state (long-lived `cat-file` processes and bounded caches).
    data: Arc<bcode_code_review::ReviewData>,
    /// Review tools read repositories and wait for the host's answers here, not on the host's
    /// executor.
    runtime: RetainedRuntime,
}

/// Calls run side by side (a fan-out's children each read the review at once).
///
/// The repository read state synchronizes itself, and stored state is opened per call. Calls of
/// all sessions still take turns at blob reads and at the state database.
impl Plugin for CodeReviewPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn bcode_command::contract::v1::Commands>()
            .provide::<dyn code_review_contract::v1::CodeReview>()
            .provide::<dyn review_discovery_contract::v1::ReviewDiscovery>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// What the host resolved for the invocation `cx` serves.
fn invocation(cx: &Call) -> author::Result<bcode_plugin_sdk::definition::ProductInvocationContext> {
    bcode_plugin_sdk::definition::product_invocation(cx)
        .map_err(|error| author::Error::service("unavailable", error.message()))
}

/// The plugin settings the host resolved for the invocation `cx` serves.
fn settings(cx: &Call) -> author::Result<PluginConfigContext> {
    invocation(cx).map(|invocation| invocation.config)
}

/// The palette commands, contributed when the plugin activates.
impl activation::point::Behavior for CodeReviewPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[diff_toggle_command()], &[]))
    }
}

/// The review tools.
impl bcode_tool::contract::v2::Tool for CodeReviewPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(tools::list()))
    }

    fn prepare_tool(
        &self,
        cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(settings(cx).and_then(|settings| {
            tools::prepare_call(&settings, &request).map_err(author::Error::from)
        }))
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let invocation = invocation(cx)?;
        Ok(tools::invoke_call(
            &self.data,
            &self.runtime,
            &invocation.config,
            request,
            &invocation.host,
        )
        .await)
    }
}

/// The review commands. They are contributed at activation, so nothing lists them.
impl bcode_command::contract::v1::Commands for CodeReviewPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported code review command operation",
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

fn diff_toggle_command() -> CommandContribution {
    CommandContribution {
        id: "diff.toggle".to_string(),
        title: "Diff: Toggle Panel".to_string(),
        description: Some("Show or hide the inline diff review panel".to_string()),
        category: Some("diff".to_string()),
        surfaces: std::collections::BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: "bcode.code_review".to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: "bcode.code_review".to_string(),
            command_id: "diff.toggle".to_string(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    match request.command_id.as_str() {
        "diff.toggle" => Ok(InvokeCommandResponse {
            success: true,
            message: None,
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: vec![CommandEffect::ToggleSurface {
                surface_id: "diff".to_string(),
            }],
        }),
        _ => Err(author::Error::service(
            "unknown_command",
            "unknown code review command",
        )),
    }
}

/// Return the plugin-owned CLI grammar and invocation adapter.
#[cfg(feature = "tui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// Capabilities of the frontend component, which is separate from [`CodeReviewPlugin`].
///
/// With the `tui` feature these are the `bcode review` command and the review keymap actions;
/// without it there are none.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        frontend: Some(tui::tui_registry),
        ..registrations
    };
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    CodeReviewPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            code_review_contract::SERVICE_DESCRIPTOR,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES
        ),
        (
            review_discovery_contract::SERVICE_DESCRIPTOR,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(all(test, feature = "tui"))]
mod shared_definition_tests {
    #[test]
    fn review_cli_keeps_surface_only_start_without_daemon() {
        let registration = super::cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from(["review", "unstaged"])
            .expect("review grammar");
        assert!(!(registration.requires_daemon)(&matches));
        assert_eq!(
            super::plugin_definition().metadata.plugin_id,
            "bcode.code_review"
        );
    }
}

#[cfg(test)]
mod command_registration_tests {
    use super::*;

    #[test]
    fn code_review_plugin_contributes_diff_toggle_at_activation() {
        let contributed = futures::executor::block_on(activation::point::Behavior::contributions(
            &CodeReviewPlugin::default(),
            &Call::detached(),
        ))
        .expect("contributions");
        let mut registry = bcode_command::CommandRegistry::new();
        for command in contributed.commands {
            registry.register(serde_json::from_value(command).expect("command contribution"));
        }

        let commands = registry.commands_for_surface(&CommandSurface::Palette);

        assert!(commands.iter().any(|command| {
            command.id == "diff.toggle"
                && command.action
                    == CommandAction::Plugin {
                        plugin_id: "bcode.code_review".to_string(),
                        command_id: "diff.toggle".to_string(),
                    }
        }));
    }
}
