#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Advisory session progress monitoring and tool result triage for Bcode sessions.

use bcode_plugin_sdk::prelude::*;
use serde::Serialize;

#[cfg(test)]
const PLUGIN_ID: &str = "bcode.loop";

/// Typed advisory progress service for ordinary sessions.
pub mod session_progress;
/// Typed loop-owned settled-result advisory service.
pub mod tool_result_triage;

#[derive(Default)]
struct LoopPlugin;

impl RustPlugin for LoopPlugin {
    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id == session_progress::INTERFACE_ID
            && context.request.operation == session_progress::OP_OBSERVE
        {
            return session_progress::invoke(&context);
        }
        if context.request.interface_id == tool_result_triage::INTERFACE_ID
            && context.request.operation == tool_result_triage::OP_TRIAGE
        {
            return tool_result_triage::invoke(&context);
        }
        ServiceResponse::error("unsupported_operation", "unsupported loop operation")
    }
}

fn json_response<T: Serialize>(value: &T) -> ServiceResponse {
    ServiceResponse::json(value)
        .unwrap_or_else(|error| ServiceResponse::error("encode_failed", error.to_string()))
}

bcode_plugin_sdk::define_plugin!(serial LoopPlugin, include_str!("../bcode-plugin.toml"));
