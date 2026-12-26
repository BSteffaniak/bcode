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
//!   service;
//! * [`cli_registration`]: `bcode goal` on the command line;
//! * [`runs`]: starting, following and stopping runs through the workflow service;
//! * [`continuation`]: continuing a finished run and answering a goal's clarification;
//! * [`session_progress`] and [`tool_result_triage`]: advisory services for ordinary sessions.

use bcode_command::contract::v1::Commands;
use bcode_command::{CommandList, InvokeCommandRequest, InvokeCommandResponse};
use bcode_model::judgement::application_contract::client::{
    OptionalJudgeEndpoint, OptionalJudgeRequest,
};
use bcode_model::judgement::{OptionalRequest, OptionalResponse};
use bcode_model_provider_runtime::{ProviderRuntimeError, RetainedRuntime};
use bcode_plugin_sdk::InvocationHostPort;
use bcode_plugin_sdk::activation;
use bcode_plugin_sdk::loop_advisory::progress_contract::{self, v1::ProgressMonitoring};
use bcode_plugin_sdk::loop_advisory::triage_contract::{self, v1::ToolResultTriage};
use bcode_plugin_sdk::prelude::*;
use bcode_workflow_models::contract::{
    StepKindsDescription, StepRunRequest, StepRunResponse, TemplatesDescription, step, template,
};
use bmux_plugin_sdk::OperationId;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::time::Duration;

mod cli;
pub mod commands;
pub mod continuation;
pub mod judge;
pub mod runs;
/// Typed advisory progress service for ordinary sessions.
pub mod session_progress;
pub mod templates;
#[cfg(test)]
mod test_host;
/// Typed loop-owned settled-result advisory service.
pub mod tool_result_triage;

/// The loop plugin. Its calls share no state, so they run concurrently.
#[derive(Default)]
pub struct LoopPlugin {
    /// Commands wait here for the workflow service, not on the host's executor.
    runtime: RetainedRuntime,
}

/// The product context of one call.
fn call_context(
    cx: &Call,
    interface: &str,
    operation: &OperationId,
) -> author::Result<NativeServiceContext> {
    bcode_plugin_sdk::definition::product_service_context(
        cx,
        commands::PLUGIN_ID,
        interface,
        operation.as_str(),
        ServiceEventEmitter::default(),
    )
}

/// Ask the host for an optional judgement; `None` when it gives no usable answer.
async fn optional_judgement(
    host: &InvocationHostPort,
    request: OptionalRequest,
) -> Option<OptionalResponse> {
    host.invoke::<OptionalJudgeEndpoint>(&OptionalJudgeRequest {
        request: request.into(),
    })
    .await
    .ok()?
    .try_into()
    .ok()
}

fn unavailable(_: ProviderRuntimeError) -> author::Error {
    author::Error::service("unavailable", "loop runtime unavailable")
}

impl Plugin for LoopPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ProgressMonitoring>()
            .provide::<dyn ToolResultTriage>()
            .provide::<dyn template::v1::WorkflowTemplate>()
            .provide::<dyn step::v1::WorkflowStep>()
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

/// `/loop` and `/goal`, contributed when the plugin activates.
impl activation::point::Behavior for LoopPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&commands::contributions(), &[]))
    }
}

impl Commands for LoopPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "loop commands are contributed, not listed",
        )))
    }

    async fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> author::Result<InvokeCommandResponse> {
        self.runtime
            .get()
            .map_err(unavailable)?
            .execute(async move { commands::respond(&request).await })
            .await
            .map_err(unavailable)
    }
}

impl ProgressMonitoring for LoopPlugin {
    async fn observe(
        &self,
        cx: &Call,
        request: progress_contract::ProgressRequest,
    ) -> author::Result<progress_contract::ProgressResponse> {
        let context = call_context(
            cx,
            progress_contract::INTERFACE_ID_STR,
            &progress_contract::OP_OBSERVE,
        )?;
        session_progress::respond(&context, &request).await
    }
}

impl ToolResultTriage for LoopPlugin {
    async fn triage(
        &self,
        cx: &Call,
        request: triage_contract::TriageRequest,
    ) -> author::Result<triage_contract::TriageResponse> {
        let context = call_context(
            cx,
            triage_contract::INTERFACE_ID_STR,
            &triage_contract::OP_TRIAGE,
        )?;
        tool_result_triage::respond(&context, &request).await
    }
}

impl template::v1::WorkflowTemplate for LoopPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<TemplatesDescription>> + Send {
        std::future::ready(Ok(templates::description()))
    }
}

impl step::v1::WorkflowStep for LoopPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<StepKindsDescription>> + Send {
        std::future::ready(Ok(judge::description()))
    }

    async fn run(&self, cx: &Call, request: StepRunRequest) -> author::Result<StepRunResponse> {
        let context = call_context(cx, step::INTERFACE_ID_STR, &step::OP_RUN)?;
        Ok(judge::run(&request, &context.host).await)
    }

    /// `loop.judge` starts nothing a later call could abort.
    fn abort(
        &self,
        _cx: &Call,
        _request: step::StepAbortRequest,
    ) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported loop step operation",
        )))
    }
}

/// The plugin-owned `bcode goal` command.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

/// The plugin's command line.
fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    LoopPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            progress_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::loop_advisory::bpdl::SERVICE_PACKAGES
        ),
        (
            triage_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::loop_advisory::bpdl::SERVICE_PACKAGES
        ),
        (
            template::SERVICE_DESCRIPTOR,
            bcode_workflow_models::bpdl::SERVICE_PACKAGES
        ),
        (
            step::SERVICE_DESCRIPTOR,
            bcode_workflow_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);
