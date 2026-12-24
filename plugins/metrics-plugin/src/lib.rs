//! Metrics dashboard plugin for Bcode.

mod cli;

/// Return the plugin-owned CLI grammar and invocation adapter for either packaging mode.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

pub mod metrics_dashboard;
pub mod tui;

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;

const PLUGIN_ID: &str = "bcode.metrics";
const COMMAND_OPEN_DASHBOARD: &str = "metrics.open_dashboard";
const DEFAULT_METRICS_ROOT: &str = ".local/state/bcode/metrics/events.jsonl";

/// Metrics plugin.
#[derive(Default)]
pub struct MetricsPlugin;

impl Plugin for MetricsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for MetricsPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[open_dashboard_command()], &[]))
    }
}

impl Commands for MetricsPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "metrics commands are contributed, not listed",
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

fn open_dashboard_command() -> CommandContribution {
    CommandContribution {
        id: COMMAND_OPEN_DASHBOARD.to_owned(),
        title: "Metrics: Open Dashboard".to_owned(),
        description: Some("Inspect persisted Bcode performance metrics".to_owned()),
        category: Some("metrics".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: "metrics".to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
            command_id: COMMAND_OPEN_DASHBOARD.to_owned(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    match request.command_id.as_str() {
        COMMAND_OPEN_DASHBOARD => {
            let mut options = serde_json::json!({
                "metrics_path": DEFAULT_METRICS_ROOT,
            });
            let mut filters = Vec::new();
            for (key, value) in &request.args {
                if let Some(label_key) = key
                    .strip_prefix("label.")
                    .or_else(|| key.strip_prefix("filter."))
                {
                    filters.push(serde_json::json!({
                        "target": { "label": label_key },
                        "op": "equals",
                        "value": value,
                    }));
                }
            }
            if let Some(session_id) = request
                .context
                .as_ref()
                .and_then(|context| context.session_id)
            {
                filters.push(serde_json::json!({
                    "target": { "label": "session_id" },
                    "op": "equals",
                    "value": session_id.to_string(),
                }));
            }
            if !filters.is_empty() {
                options["query"] = serde_json::json!({ "filters": filters });
            }
            Ok(InvokeCommandResponse {
                success: true,
                message: Some("Opening metrics dashboard".to_owned()),
                updated_model: None,
                updated_provider: None,
                updated_thinking: None,
                effects: vec![CommandEffect::OpenPluginSurface {
                    surface_kind: tui::METRICS_DASHBOARD_SURFACE_KIND.to_owned(),
                    instance_id: "metrics-dashboard".to_owned(),
                    options,
                }],
            })
        }
        _ => Err(author::Error::service(
            "unknown_command",
            "unknown metrics command",
        )),
    }
}

#[cfg(test)]
mod shared_definition_tests {
    #[test]
    fn cli_registration_is_available_without_static_packaging() {
        let registration = super::cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from(["metrics", "--json"])
            .expect("metrics grammar");
        assert!((registration.requires_daemon)(&matches));
        assert!(matches.get_flag("json"));
        assert_eq!(
            super::plugin_definition().metadata.plugin_id,
            "bcode.metrics"
        );
    }

    fn request(command_id: &str) -> bcode_command::InvokeCommandRequest {
        bcode_command::InvokeCommandRequest {
            command_id: command_id.into(),
            args: [("label.tool".into(), "shell".into())].into(),
            context: Some(bcode_command::CommandInvocationContext {
                session_id: Some("00000000-0000-0000-0000-000000000001".parse().unwrap()),
                working_directory: "/work".into(),
                caller_execution: None,
            }),
        }
    }

    #[test]
    fn opening_the_dashboard_filters_by_labels_and_session() {
        let command = super::open_dashboard_command();
        let response = super::invoke_command(&request(&command.id)).expect("dashboard opens");
        assert!(response.success);
        let [bcode_command::CommandEffect::OpenPluginSurface { options, .. }] =
            response.effects.as_slice()
        else {
            panic!("one surface opens: {:?}", response.effects);
        };
        assert_eq!(
            options["query"]["filters"],
            serde_json::json!([
                { "target": { "label": "tool" }, "op": "equals", "value": "shell" },
                {
                    "target": { "label": "session_id" },
                    "op": "equals",
                    "value": "00000000-0000-0000-0000-000000000001",
                },
            ])
        );
    }

    #[test]
    fn other_commands_are_refused_with_a_stable_code() {
        let error = super::invoke_command(&request("metrics.other")).expect_err("unknown command");
        assert_eq!(error.service_code(), Some("unknown_command"));
    }
}

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        portable_cli: Some(cli::invoke_portable),
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    MetricsPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_command::contract::SERVICE_DESCRIPTOR,
        bcode_command::bpdl::SERVICE_PACKAGES
    )],
    frontend = product_registrations(),
);
