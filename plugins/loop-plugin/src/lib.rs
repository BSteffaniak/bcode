#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Loops and goals for Bcode, plus advisory session progress monitoring and tool result
//! triage.
//!
//! * [`templates`]: the `loop` and `goal` workflow templates, contributed to the workflow
//!   engine through `workflow-template/v1`;
//! * [`judge`]: the `loop.judge` workflow step (`workflow-step/v1`) the templates run
//!   after every iteration;
//! * [`commands`]: `/loop` and `/goal`, which start those templates through the workflow
//!   service, and `bcode goal` on the command line;
//! * [`continuation`]: continuing a finished run and answering a goal's clarification;
//! * [`session_progress`] and [`tool_result_triage`]: advisory services for ordinary sessions;
//! * [`continuation_gate`]: a settled-turn observer that keeps coordinator sessions from ending
//!   a turn while requested work remains actionable.

use bcode_plugin_sdk::prelude::*;
use bcode_workflow_models::contract::{step, template};
use serde::Serialize;

mod cli;
pub mod commands;
pub mod continuation;
pub mod continuation_gate;
pub mod judge;
pub mod runs;
/// Typed advisory progress service for ordinary sessions.
pub mod session_progress;
pub mod templates;
/// Typed loop-owned settled-result advisory service.
pub mod tool_result_triage;

#[cfg(test)]
const PLUGIN_ID: &str = commands::PLUGIN_ID;

/// The loop plugin. It holds no state, so calls run concurrently.
#[derive(Default)]
pub struct LoopPlugin;

impl RustPlugin for LoopPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        self.register_commands_concurrent(registrar)
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        self.invoke_service_concurrent(context)
    }
}

impl ConcurrentRustPlugin for LoopPlugin {
    fn register_commands_concurrent(&self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        for command in commands::contributions() {
            registrar
                .register(&command)
                .map_err(|error| PluginError::failed(error.to_string()))?;
        }
        Ok(())
    }

    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        let request = &context.request;
        match request.interface_id.as_str() {
            session_progress::INTERFACE_ID if request.operation == session_progress::OP_OBSERVE => {
                session_progress::invoke(&context)
            }
            tool_result_triage::INTERFACE_ID
                if request.operation == tool_result_triage::OP_TRIAGE =>
            {
                tool_result_triage::invoke(&context)
            }
            bcode_plugin_sdk::settled_turn::contract::INTERFACE_ID_STR => {
                continuation_gate::invoke(&context)
            }
            step::INTERFACE_ID_STR => judge::invoke(&context),
            template::INTERFACE_ID_STR => templates::invoke(&context),
            _ if command_service::is_command_request(request) => {
                command_service::serve(request, |command| Ok(commands::respond(&command)))
            }
            _ => ServiceResponse::error("unsupported_operation", "unsupported loop operation"),
        }
    }
}

fn json_response<T: Serialize>(value: &T) -> ServiceResponse {
    ServiceResponse::json(value)
        .unwrap_or_else(|error| ServiceResponse::error("encode_failed", error.to_string()))
}

/// The plugin-owned `bcode goal` command.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// Component capabilities retained by the shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
    .with_service_contract(bcode_plugin_sdk::settled_turn::service_contract())
    .with_service_contract(bcode_plugin_sdk::definition::ProductServiceContract::new(
        step::INTERFACE_ID,
        step::SERVICE_CONTRACT,
        bcode_workflow_models::bpdl::SERVICE_PACKAGES,
    ))
    .with_service_contract(bcode_plugin_sdk::definition::ProductServiceContract::new(
        template::INTERFACE_ID,
        template::SERVICE_CONTRACT,
        bcode_workflow_models::bpdl::SERVICE_PACKAGES,
    ))
}

bcode_plugin_sdk::define_plugin!(
    concurrent LoopPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);
