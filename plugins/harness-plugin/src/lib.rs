#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! External-session entry points. This plugin owns no process, session store or scheduler.
//! The invocation-scoped application bridge owns admission and canonical receipts.

pub mod configuration;
mod delegation;
mod ledger;
mod native;
mod notifications;
mod protocol;
mod queue;
mod tools;
pub use delegation::{CONTINUE_TOOL, DELEGATE_TOOL, RESULT_TOOL, SIMPLE_TOOLS};

pub use protocol::{
    MANAGED_SESSION_INTERFACE_ID, MAX_REQUEST_BYTES, ManagedSessionRequest, OPERATIONS,
    validated_payload,
};

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandResponse,
};
use bcode_plugin_sdk::prelude::*;
use std::collections::BTreeSet;

/// Manifest identity of the disableable generic harness integration.
pub const PLUGIN_ID: &str = "bcode.harness";

/// Stateless integration; canonical history and recovery stay host-owned.
#[derive(Default)]
pub struct HarnessPlugin;

impl RustPlugin for HarnessPlugin {
    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        self.register_commands_concurrent(registrar)
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        self.invoke_service_concurrent(context)
    }
}

/// Calls run side by side: the plugin holds no state, and a call that waits (a
/// `harness.wait` blocking until children finish, a delegation's admission round trip) must
/// never hold up another session's or the same turn's other harness calls.
impl ConcurrentRustPlugin for HarnessPlugin {
    fn register_commands_concurrent(&self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        for operation in OPERATIONS {
            let id = format!("harness.{operation}");
            registrar.register(&CommandContribution {
                id: id.clone(),
                title: format!("External Session: {operation}"),
                description: Some("Use the managed-session application boundary; retain mutation identities to reconcile lost acknowledgements".into()),
                category: Some("harness".into()),
                surfaces: BTreeSet::from([CommandSurface::Palette]),
                slash: None,
                arguments: vec![bcode_command::CommandArgumentContribution {
                    name: "request_json".into(), kind: bcode_command::CommandArgumentKind::Json,
                    required: true, description: Some("Bounded ManagedSessionRequest; no sensitive auth material".into()),
                }],
                session: bcode_command::CommandSessionRequirement::Optional,
                execution: bcode_command::CommandExecution::Normal,
                owner: CommandOwner::Plugin { plugin_id: PLUGIN_ID.into() },
                action: CommandAction::Plugin { plugin_id: PLUGIN_ID.into(), command_id: id },
                caller_execution: false,
                workspace: bcode_command::CommandWorkspaceRequirement::Required,
            }).map_err(|_| PluginError::failed("harness command registration failed"))?;
        }
        Ok(())
    }

    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        let interface = context.request.interface_id.as_str();
        match interface {
            _ if interface == bcode_harness_models::configuration_contract::INTERFACE_ID_STR
                || interface == bcode_harness_models::registrations_contract::INTERFACE_ID_STR =>
            {
                configuration::invoke(&context)
            }
            bcode_plugin_sdk::child_outcome::contract::INTERFACE_ID_STR => {
                notifications::invoke(&context)
            }
            bcode_plugin_sdk::dispatch_notification::contract::INTERFACE_ID_STR => {
                notifications::invoke_dispatch(&context)
            }
            _ if bcode_plugin_sdk::tool_service::is_tool_request(&context.request) => {
                tools::invoke(&context)
            }
            _ if command_service::is_command_request(&context.request) => invoke_command(&context),
            _ => ServiceResponse::error(
                "unsupported_operation",
                "unsupported managed harness operation",
            ),
        }
    }
}

fn invoke_command(context: &NativeServiceContext) -> ServiceResponse {
    let Ok(request) = command_service::decode_invoke(&context.request) else {
        return ServiceResponse::error("invalid_request", "invalid harness command");
    };
    let Some(operation) = request
        .command_id
        .strip_prefix("harness.")
        .filter(|op| OPERATIONS.contains(op))
    else {
        return ServiceResponse::error("unknown_command", "unknown harness command");
    };
    // Command args carry no route or caller authority. The host verifies the active command
    // invocation and separately admits the operation, just as for prepared tools.
    let Some(encoded) = request
        .args
        .get("request_json")
        .filter(|text| text.len() <= MAX_REQUEST_BYTES)
    else {
        return ServiceResponse::error(
            "invalid_request",
            "supply bounded request_json with retained mutation identities",
        );
    };
    if request.args.len() != 1 {
        return ServiceResponse::error("invalid_request", "unexpected harness command arguments");
    }
    let Ok(value) = serde_json::from_str(encoded) else {
        return ServiceResponse::error("invalid_request", "invalid harness request JSON");
    };
    let Ok(payload) = validated_payload(operation, value) else {
        return ServiceResponse::error("invalid_request", "invalid managed harness request");
    };
    // Correlation is not authority; the command bridge must bind its active caller independently.
    let invocation_id = payload["harness"]["request_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    match tools::bridge(context, invocation_id, None, operation, payload) {
        Ok(payload) => command_service::respond(&InvokeCommandResponse {
            success: true,
            message: Some(
                "Managed session operation acknowledged; receipt is not assignment completion"
                    .into(),
            ),
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: vec![CommandEffect::AppendText {
                text: payload.to_string(),
                format: bcode_command::CommandTextFormat::Json,
            }],
        }),
        Err(()) => ServiceResponse::error(
            "managed_session_unavailable",
            "managed session application rejected or could not reconcile this operation",
        ),
    }
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
/// The generated contracts the plugin serves beyond those the SDK declares itself.
fn registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    use bcode_plugin_sdk::definition::{ProductRegistrations, ProductServiceContract};
    use bcode_plugin_sdk::{child_outcome, dispatch_notification};
    ProductRegistrations::default()
        .with_service_contract(ProductServiceContract::new(
            child_outcome::contract::INTERFACE_ID,
            child_outcome::contract::SERVICE_CONTRACT,
            child_outcome::bpdl::SERVICE_PACKAGES,
        ))
        .with_service_contract(ProductServiceContract::new(
            dispatch_notification::contract::INTERFACE_ID,
            dispatch_notification::contract::SERVICE_CONTRACT,
            child_outcome::bpdl::SERVICE_PACKAGES,
        ))
}

bcode_plugin_sdk::define_plugin!(
    concurrent HarnessPlugin, include_str!("../bcode-plugin.toml"),
    registrations = registrations(),
);
