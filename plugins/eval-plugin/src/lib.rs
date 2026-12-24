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

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_eval::load_sdk_eval_run;
use bcode_eval::sdk_artifact_contract::{self, v1::EvalSdkArtifact};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::activation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;
use std::time::Duration;

const PLUGIN_ID: &str = "bcode.eval";
const COMMAND_OPEN_PICKER: &str = "eval.open_picker";
const COMMAND_OPEN_LATEST: &str = "eval.open_latest";
const DEFAULT_RUNS_ROOT: &str = "target/bcode-evals/runs";

/// Eval plugin.
#[derive(Default)]
pub struct EvalPlugin {
    /// Runs are read here, off the host's executor.
    runtime: RetainedRuntime,
}

impl Plugin for EvalPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn EvalSdkArtifact>()
            .provide::<dyn Commands>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The eval commands, contributed when the plugin activates.
impl activation::point::Behavior for EvalPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &[open_picker_command(), open_latest_command()],
            &[],
        ))
    }
}

impl Commands for EvalPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported eval command operation",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(invoke_command(&request.command_id))
    }
}

impl EvalSdkArtifact for EvalPlugin {
    async fn load_run(
        &self,
        _cx: &Call,
        request: sdk_artifact_contract::LoadRunRequest,
    ) -> author::Result<sdk_artifact_contract::LoadRunResponse> {
        self.runtime
            .run_blocking(move || load_run(&request))
            .await
            .map_err(|_| author::Error::service("unavailable", "eval runtime unavailable"))?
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

fn load_run(
    request: &sdk_artifact_contract::LoadRunRequest,
) -> author::Result<sdk_artifact_contract::LoadRunResponse> {
    let run = load_sdk_eval_run(std::path::Path::new(&request.path))
        .map_err(|error| author::Error::service("artifact_unavailable", error.to_string()))?;
    let run = serde_json::to_value(&run)
        .map_err(|error| author::Error::service("encode_failed", error.to_string()))?;
    Ok(sdk_artifact_contract::LoadRunResponse { run })
}

fn invoke_command(command_id: &str) -> author::Result<InvokeCommandResponse> {
    let (message, effect) = match command_id {
        COMMAND_OPEN_PICKER => ("Opening eval run picker", open_picker_effect()),
        COMMAND_OPEN_LATEST => ("Opening latest eval run", open_latest_effect()),
        _ => {
            return Err(author::Error::service(
                "unknown_command",
                "unknown eval command",
            ));
        }
    };
    Ok(InvokeCommandResponse {
        success: true,
        message: Some(message.to_string()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![effect],
    })
}

fn open_latest_effect() -> CommandEffect {
    CommandEffect::OpenPluginSurface {
        surface_kind: tui::EVAL_RUN_PICKER_SURFACE_KIND.to_string(),
        instance_id: "eval-run-latest".to_string(),
        options: serde_json::json!({
            "runs_root": DEFAULT_RUNS_ROOT,
            "open_latest": true,
        }),
    }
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

/// The plugin's command line and terminal surfaces.
fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        frontend: Some(tui::tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    EvalPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            sdk_artifact_contract::SERVICE_DESCRIPTOR,
            bcode_eval::sdk_artifact_bpdl::SERVICE_PACKAGES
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
    use bcode_command::CommandEffect;

    #[test]
    fn open_picker_command_returns_picker_surface_effect() {
        let response = invoke_command(COMMAND_OPEN_PICKER).unwrap();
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
        let response = invoke_command(COMMAND_OPEN_LATEST).unwrap();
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
        let refused = invoke_command("eval.unknown").unwrap_err();
        assert_eq!(refused.service_code(), Some("unknown_command"));
    }

    #[tokio::test]
    async fn sdk_eval_artifact_service_loads_typed_run() {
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
        let plugin = EvalPlugin::default();
        let load = async |path: &std::path::Path| {
            let request = sdk_artifact_contract::LoadRunRequest {
                path: path.to_str().expect("UTF-8 directory").to_owned(),
            };
            plugin.load_run(&Call::detached(), request).await
        };
        let loaded = load(&directory).await.expect("loaded run");
        let loaded: bcode_eval::SdkEvalRun = serde_json::from_value(loaded.run).expect("typed run");
        assert_eq!(loaded, run);

        let missing = load(&directory.join("missing")).await.unwrap_err();
        assert_eq!(missing.service_code(), Some("artifact_unavailable"));
        std::fs::remove_dir_all(directory).expect("clean temporary artifact");
    }
}
