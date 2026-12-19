#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Eval run viewer plugin for Bcode.

mod cli;

/// Return the plugin-owned CLI grammar and invocation adapter for either packaging mode.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

pub mod eval_data;
pub mod eval_viewer;
mod keybindings;
pub mod tui;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandResponse,
};
use bcode_eval::{load_sdk_eval_run, sdk_artifact_contract};
use bcode_plugin_sdk::prelude::*;
use std::collections::BTreeSet;

const PLUGIN_ID: &str = "bcode.eval";
const COMMAND_OPEN_PICKER: &str = "eval.open_picker";
const COMMAND_OPEN_LATEST: &str = "eval.open_latest";
const DEFAULT_RUNS_ROOT: &str = "target/bcode-evals/runs";

/// Eval plugin.
#[derive(Default)]
pub struct EvalPlugin;

impl RustPlugin for EvalPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        registrar
            .register(&open_picker_command())
            .map_err(|error| PluginError::failed(error.to_string()))?;
        registrar
            .register(&open_latest_command())
            .map_err(|error| PluginError::failed(error.to_string()))
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id == sdk_artifact_contract::INTERFACE_ID_STR {
            return invoke_sdk_eval_artifact_service(&context.request);
        }
        if !command_service::is_command_request(&context.request) {
            return ServiceResponse::error(
                "unsupported_interface",
                "unsupported eval plugin service interface",
            );
        }
        invoke_command_service(&context.request)
    }
}

fn open_picker_command() -> CommandContribution {
    CommandContribution {
        id: COMMAND_OPEN_PICKER.to_string(),
        title: "Eval: Open Run Picker".to_string(),
        description: Some("Browse completed eval runs in the TUI viewer".to_string()),
        category: Some("eval".to_string()),
        surfaces: BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_string(),
            command_id: COMMAND_OPEN_PICKER.to_string(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

fn open_latest_command() -> CommandContribution {
    CommandContribution {
        id: COMMAND_OPEN_LATEST.to_string(),
        title: "Eval: Open Latest Run".to_string(),
        description: Some("Open the latest completed eval run in the TUI viewer".to_string()),
        category: Some("eval".to_string()),
        surfaces: BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_string(),
            command_id: COMMAND_OPEN_LATEST.to_string(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

type LoadRunEndpoint = sdk_artifact_contract::client::LoadRunEndpoint;

fn invoke_sdk_eval_artifact_service(request: &ServiceRequest) -> ServiceResponse {
    let request = match bcode_plugin_sdk::decode_endpoint_request::<LoadRunEndpoint>(request) {
        Ok(call) => call.request,
        Err(response) => return response,
    };
    let run = match load_sdk_eval_run(std::path::Path::new(&request.path)) {
        Ok(run) => run,
        Err(error) => return ServiceResponse::error("artifact_unavailable", error.to_string()),
    };
    match serde_json::to_value(&run) {
        Ok(run) => bcode_plugin_sdk::endpoint_response::<LoadRunEndpoint>(
            &sdk_artifact_contract::LoadRunResponse { run },
        ),
        Err(error) => ServiceResponse::error("encode_failed", error.to_string()),
    }
}

fn invoke_command_service(request: &ServiceRequest) -> ServiceResponse {
    if request.operation != bcode_command::contract::OP_INVOKE.as_str() {
        return ServiceResponse::error(
            "unsupported_operation",
            "unsupported eval command operation",
        );
    }
    let Ok(request) = command_service::decode_invoke(request) else {
        return ServiceResponse::error(
            "invalid_request",
            "invalid eval command invocation request",
        );
    };
    match request.command_id.as_str() {
        COMMAND_OPEN_PICKER => command_service::respond(&InvokeCommandResponse {
            success: true,
            message: Some("Opening eval run picker".to_string()),
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: vec![open_picker_effect()],
        }),
        COMMAND_OPEN_LATEST => open_latest_response(),
        _ => ServiceResponse::error("unknown_command", "unknown eval command"),
    }
}

fn open_latest_response() -> ServiceResponse {
    command_service::respond(&InvokeCommandResponse {
        success: true,
        message: Some("Opening latest eval run".to_string()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::OpenPluginSurface {
            surface_kind: tui::EVAL_RUN_PICKER_SURFACE_KIND.to_string(),
            instance_id: "eval-run-latest".to_string(),
            options: serde_json::json!({
                "runs_root": DEFAULT_RUNS_ROOT,
                "open_latest": true,
            }),
        }],
    })
}

fn open_picker_effect() -> CommandEffect {
    CommandEffect::OpenPluginSurface {
        surface_kind: tui::EVAL_RUN_PICKER_SURFACE_KIND.to_string(),
        instance_id: "eval-run-picker".to_string(),
        options: serde_json::json!({ "runs_root": DEFAULT_RUNS_ROOT }),
    }
}

#[cfg(test)]
mod shared_definition_tests {
    #[test]
    fn eval_cli_keeps_validation_grammar_without_running_evaluations() {
        let registration = super::cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from(["eval", "validate", "suite.toml"])
            .expect("eval validation grammar");
        assert_eq!(matches.subcommand_name(), Some("validate"));
        assert_eq!(super::plugin_definition().metadata.plugin_id, "bcode.eval");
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
        sdk_artifact_contract::INTERFACE_ID,
        sdk_artifact_contract::SERVICE_CONTRACT,
        bcode_eval::sdk_artifact_bpdl::SERVICE_PACKAGES,
    ))
}

bcode_plugin_sdk::define_plugin!(
    serial EvalPlugin, include_str!("../bcode-plugin.toml"),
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
    bcode_plugin_sdk::definition::rust_plugin_definition_with_registrations::<EvalPlugin>(
        plugin_definition().metadata,
        product_registrations(),
        host,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_command::CommandEffect;

    #[test]
    fn open_picker_command_returns_picker_surface_effect() {
        let response = invoke_command(COMMAND_OPEN_PICKER);
        assert!(response.success);
        assert_eq!(response.effects.len(), 1);
        assert_eq!(
            response.effects[0],
            CommandEffect::OpenPluginSurface {
                surface_kind: tui::EVAL_RUN_PICKER_SURFACE_KIND.to_string(),
                instance_id: "eval-run-picker".to_string(),
                options: serde_json::json!({ "runs_root": DEFAULT_RUNS_ROOT }),
            }
        );
    }

    #[test]
    fn open_latest_command_returns_auto_open_picker_surface_effect() {
        let response = invoke_command(COMMAND_OPEN_LATEST);
        assert!(response.success);
        assert_eq!(response.effects.len(), 1);
        assert_eq!(
            response.effects[0],
            CommandEffect::OpenPluginSurface {
                surface_kind: tui::EVAL_RUN_PICKER_SURFACE_KIND.to_string(),
                instance_id: "eval-run-latest".to_string(),
                options: serde_json::json!({
                    "runs_root": DEFAULT_RUNS_ROOT,
                    "open_latest": true,
                }),
            }
        );
    }

    #[test]
    fn unknown_eval_command_errors() {
        let request = service_request("eval.unknown");
        let response = invoke_command_service(&request);
        assert_eq!(
            response.error.as_ref().map(|error| error.code.as_str()),
            Some("unknown_command")
        );
    }

    #[test]
    fn sdk_eval_artifact_service_loads_typed_run() {
        let directory =
            std::env::temp_dir().join(format!("bcode-sdk-eval-plugin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let run = bcode_eval::SdkEvalRun {
            schema_version: bcode_eval::SDK_EVAL_RUN_SCHEMA_VERSION,
            run_id: "plugin-run".to_string(),
            fingerprint: "fingerprint".to_string(),
            configuration: bcode_eval::SdkEvalRunConfig {
                evaluator_id: "plugin-test".to_string(),
                evaluator_version: "v1".to_string(),
                metadata: std::collections::BTreeMap::new(),
            },
            cases: Vec::new(),
            passed: true,
            overall_score: 0.0,
        };
        bcode_eval::write_sdk_eval_run(&directory, &run).expect("write SDK eval artifact");
        let request = bcode_plugin_sdk::endpoint_request::<super::LoadRunEndpoint>(
            &sdk_artifact_contract::client::LoadRunRequest {
                request: sdk_artifact_contract::LoadRunRequest {
                    path: directory.to_str().expect("UTF-8 directory").to_owned(),
                },
            },
        )
        .expect("request frame");
        let response = invoke_sdk_eval_artifact_service(&request);
        assert_eq!(response.error, None);
        let loaded =
            bcode_plugin_sdk::decode_endpoint_response::<super::LoadRunEndpoint>(&response)
                .expect("response frame");
        let loaded: bcode_eval::SdkEvalRun = serde_json::from_value(loaded.run).expect("typed run");
        assert_eq!(loaded, run);

        let mut unchecked = request;
        unchecked.payload = br#"{"request":{"path":"/tmp"}}"#.to_vec();
        assert!(invoke_sdk_eval_artifact_service(&unchecked).error.is_some());
        std::fs::remove_dir_all(directory).expect("clean temporary artifact");
    }

    fn invoke_command(command_id: &str) -> InvokeCommandResponse {
        let request = service_request(command_id);
        let response = invoke_command_service(&request);
        assert_eq!(response.error, None);
        command_service::decode_response(&response.payload).expect("response frame")
    }

    fn service_request(command_id: &str) -> ServiceRequest {
        ServiceRequest {
            interface_id: bcode_command::contract::INTERFACE_ID_STR.to_string(),
            operation: bcode_command::contract::OP_INVOKE.as_str().to_string(),
            payload: bcode_plugin_sdk::command_service::invoke_payload(
                bcode_command::InvokeCommandRequest {
                    command_id: command_id.to_string(),
                    args: std::collections::BTreeMap::new(),
                    context: None,
                },
            )
            .expect("request json"),
        }
    }
}
