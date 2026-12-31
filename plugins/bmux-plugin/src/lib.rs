#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Optional BMUX integration plugin for Bcode.
//!
//! * **Environment & availability detection** (`bmux/v1` service): detects BMUX pane and runtime
//!   environment variables (redacting secret tokens such as `BMUX_SHELL_MARKER`) and optionally
//!   probes the local `bmux` CLI with bounded non-mutating queries (`list-sessions`, `list-tabs`,
//!   `agents status`), allowlisted secret-safe diagnostics, and cancellation support.
//! * **Session & tool exposure** (`prompt-contribution/v1`, `tool/v2`): contributes a short,
//!   prompt-cache-stable BMUX environment section only when BMUX context is detected, and exposes
//!   the `bmux.context` tool (read-only for environment inspection by default; requires
//!   authorization when `include_live: true`).
//! * **Terminal pane status reporting** (`tui` feature): reports session title and activity to
//!   the enclosing BMUX pane via OSC 2 / OSC 633 when `BMUX_SHELL_MARKER` is present.
//!
//! BMUX is strictly optional: Bcode works normally without BMUX installed or running, and this
//! plugin can be disabled independently via `[plugins] disabled = ["bcode.bmux"]`.

pub mod context;
pub mod guidance;
#[cfg(feature = "tui")]
mod report;
pub mod tools;

use std::future::Future;

use bcode_plugin_sdk::{PluginConfigContext, prompt_contribution};
use bcode_tool::{
    ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::Deserialize;

/// Stable plugin identifier.
pub const PLUGIN_ID: &str = "bcode.bmux";

/// Generated `bmux/v1` BPDL service contract (`bpdl/bmux.bpdl`).
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/bmux.rs"));
}

/// Versioned `bmux/v1` plugin service contract.
pub use bpdl::bmux as contract;

/// Configuration delivered under `[plugins.config."bcode.bmux"]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PluginBmuxConfig {
    /// Whether to contribute a short BMUX environment section to system prompts when BMUX context
    /// is detected (defaults to `true`).
    prompt_context: Option<bool>,
}

impl PluginBmuxConfig {
    fn of(settings: &PluginConfigContext) -> Result<Self, String> {
        if settings.config.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(settings.config.clone())
            .map_err(|error| format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}"))
    }

    const fn prompt_context_enabled(&self) -> bool {
        match self.prompt_context {
            Some(enabled) => enabled,
            None => true,
        }
    }
}

/// BMUX integration plugin.
#[derive(Debug, Clone, Default)]
pub struct BmuxPlugin {
    runtime: context::BmuxRuntime,
}

impl BmuxPlugin {
    /// Construct a plugin backed by an explicit [`context::BmuxRuntime`] (for deterministic tests).
    #[must_use]
    pub const fn with_runtime(runtime: context::BmuxRuntime) -> Self {
        Self { runtime }
    }
}

fn configuration(cx: &Call) -> author::Result<PluginBmuxConfig> {
    bcode_plugin_sdk::definition::product_invocation(cx).and_then(|invocation| {
        PluginBmuxConfig::of(&invocation.config)
            .map_err(|error| author::Error::service("invalid_configuration", error))
    })
}

fn call_cancellation(cx: &Call) -> ServiceCancellation {
    cx.cancellation().cloned().unwrap_or_default()
}

fn map_runtime_error(error: context::RuntimeError) -> author::Error {
    let code = error.code();
    author::Error::service(code, error.into_message())
}

impl Plugin for BmuxPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Bmux>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn prompt_contribution::contract::v1::PromptContribution>();
    }
}

impl contract::v1::Bmux for BmuxPlugin {
    fn detect_context(
        &self,
        cx: &Call,
        request: contract::DetectContextRequest,
    ) -> impl Future<Output = author::Result<contract::ContextResponse>> + Send {
        let cancellation = call_cancellation(cx);
        std::future::ready(
            self.runtime
                .detect_context(
                    request.probe_server,
                    request.target.as_deref(),
                    &cancellation,
                )
                .map_err(map_runtime_error),
        )
    }

    fn list_sessions(
        &self,
        cx: &Call,
        request: contract::ListSessionsRequest,
    ) -> impl Future<Output = author::Result<contract::ListSessionsResponse>> + Send {
        let cancellation = call_cancellation(cx);
        std::future::ready(
            self.runtime
                .list_sessions(request.target.as_deref(), &cancellation)
                .map_err(map_runtime_error),
        )
    }

    fn list_tabs(
        &self,
        cx: &Call,
        request: contract::ListTabsRequest,
    ) -> impl Future<Output = author::Result<contract::ListTabsResponse>> + Send {
        let cancellation = call_cancellation(cx);
        std::future::ready(
            self.runtime
                .list_tabs(
                    request.session.as_deref(),
                    request.target.as_deref(),
                    &cancellation,
                )
                .map_err(map_runtime_error),
        )
    }

    fn list_pane_agents(
        &self,
        cx: &Call,
        request: contract::ListPaneAgentsRequest,
    ) -> impl Future<Output = author::Result<contract::ListPaneAgentsResponse>> + Send {
        let cancellation = call_cancellation(cx);
        std::future::ready(
            self.runtime
                .list_pane_agents(request.target.as_deref(), &cancellation)
                .map_err(map_runtime_error),
        )
    }
}

impl bcode_tool::contract::v2::Tool for BmuxPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(tools::list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(tools::prepare(&request).map_err(author::Error::from))
    }

    fn invoke_tool(
        &self,
        _cx: &Call,
        request: ToolInvocationRequest,
        _events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<ToolInvocationResponse>> + Send {
        std::future::ready(Ok(tools::invoke(&self.runtime, &request, &cancellation)))
    }
}

impl prompt_contribution::contract::v1::PromptContribution for BmuxPlugin {
    fn contribute(
        &self,
        cx: &Call,
        request: prompt_contribution::PromptContributionRequest,
    ) -> impl Future<Output = author::Result<prompt_contribution::PromptContributionResponse>> + Send
    {
        let result = configuration(cx).map(|config| {
            let environment = self.runtime.detect_environment();
            prompt_contribution::PromptContributionResponse {
                sections: guidance::prompt_sections(
                    &request,
                    &environment,
                    config.prompt_context_enabled(),
                ),
            }
        });
        std::future::ready(result)
    }
}

bcode_plugin_sdk::declared_plugin!(
    BmuxPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            prompt_contribution::contract::SERVICE_DESCRIPTOR,
            prompt_contribution::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = registrations.with_frontend(tui_registry);
    registrations
}

/// The terminal frontend: a status reporter in a BMUX pane, and nothing elsewhere.
#[cfg(feature = "tui")]
#[must_use]
pub fn tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    report::registry(std::env::var(report::marker_env()).ok())
}

#[cfg(test)]
mod tests;
