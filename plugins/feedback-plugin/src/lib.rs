#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback plugin: owns the feedback store inside the daemon.
//!
//! * `feedback/v1` serves typed store operations to clients such as `bcode feedback`
//!   and `bcode-feedback`, acting as [`bcode_feedback_models::Actor::User`], except that triage,
//!   agent notes, resolving and report settling act as [`bcode_feedback_models::Actor::Agent`].
//! * `tool/v2` gives every session `feedback.*` tools acting as [`bcode_feedback_models::Actor::Agent`],
//!   except that items from `feedback.record` count as the person's. Tool output redacts
//!   sensitive facet values.
//!
//! * While active in the daemon, a dispatcher delivers queued triage requests to the
//!   intake session ([`bcode_feedback_client::worker`]), so items whose submitting
//!   application closed, or that were queued during an outage, are triaged once the daemon
//!   (or a restarted one) can deliver them.
//! * `host-failure-observer/v1` files host-observed failures as detector reports.
//! * `prompt-contribution/v1` tells agents when to use `feedback.report`.
//!
//! The store opens lazily on first use, so a damaged or newer feedback database fails only
//! feedback operations and never the daemon.

mod detectors;
mod policy;
mod reporting;
mod search;
mod service;
mod tools;
mod worker;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bcode_feedback::{FeedbackStore, FeedbackStoreError};
use bcode_feedback_models::contract;
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::prompt_contribution::contract::{self as guidance, v1::PromptContribution};
use bcode_plugin_sdk::prompt_contribution::{
    PromptContributionRequest, PromptContributionResponse,
};
use bcode_plugin_sdk::{host_failure, prompt_contribution};
use bcode_tool::{
    ToolEvent, ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use clap::{CommandFactory as _, FromArgMatches as _};
use host_failure::contract::{self as failures, v1::HostFailureObserver};

pub use bcode_feedback_models::FEEDBACK_PLUGIN_ID as PLUGIN_ID;

/// Daemon-side owner of the feedback store.
#[derive(Default)]
pub struct FeedbackPlugin {
    /// Store work runs here, off the host's executor, next to the triage dispatcher.
    runtime: RetainedRuntime,
    feedback: Arc<Feedback>,
}

/// The feedback store, opened on first use.
#[derive(Default)]
struct Feedback {
    /// An explicit state location instead of the process default.
    state_dir: Option<PathBuf>,
    store: Mutex<Option<FeedbackStore>>,
    /// What was last logged as wrong with the configured report policy.
    logged_problems: Mutex<Vec<String>>,
}

/// The open store, held for one operation: operations take turns.
struct OpenStore<'a>(MutexGuard<'a, Option<FeedbackStore>>);

impl std::ops::Deref for OpenStore<'_> {
    type Target = FeedbackStore;

    fn deref(&self) -> &FeedbackStore {
        self.0
            .as_ref()
            .expect("the store is opened before it is held")
    }
}

impl Feedback {
    fn store(&self) -> Result<OpenStore<'_>, FeedbackStoreError> {
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        if store.is_none() {
            let state_dir = self
                .state_dir
                .clone()
                .unwrap_or_else(bcode_config::default_state_dir);
            *store = Some(FeedbackStore::open_in_state_dir(&state_dir)?);
        }
        Ok(OpenStore(store))
    }

    /// The configured report policy. What is wrong with it is logged once, and again whenever
    /// that changes.
    fn policy(&self, context: &NativeServiceContext) -> policy::ConfiguredPolicy {
        let configured = policy::report_policy(context);
        let mut logged = self
            .logged_problems
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *logged != configured.problems {
            for problem in &configured.problems {
                tracing::warn!(%problem, "feedback: invalid report policy value");
            }
            logged.clone_from(&configured.problems);
        }
        drop(logged);
        configured
    }

    /// File a host-observed failure as a detector report, unless detectors are off. Never an
    /// error for the host: failures are logged.
    fn observe_failure(&self, context: &NativeServiceContext, failure: &host_failure::HostFailure) {
        if policy::switched_off(context, bcode_feedback_models::DETECTORS_CONFIG_KEY) {
            return;
        }
        let policy = self.policy(context).policy;
        let now = now_ms();
        match self.store() {
            Ok(store) => {
                if let Err(error) = detectors::observe(&store, failure, &policy, now) {
                    tracing::warn!(%error, "feedback: detector report not filed");
                }
            }
            Err(error) => tracing::warn!(%error, "feedback: detector report not filed"),
        }
    }
}

impl FeedbackPlugin {
    /// Run `work`, which reads and writes the store, with the call's product context.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        interface: &str,
        operation: bmux_plugin_sdk::OperationId,
        work: impl FnOnce(&Feedback, &NativeServiceContext) -> T + Send + 'static,
    ) -> author::Result<T> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            interface,
            operation.as_str(),
            ServiceEventEmitter::default(),
        )?;
        let feedback = Arc::clone(&self.feedback);
        self.runtime
            .run_blocking(move || work(&feedback, &context))
            .await
            .map_err(|_| author::Error::service("unavailable", "feedback runtime unavailable"))
    }
}

impl Plugin for FeedbackPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Feedback>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn HostFailureObserver>()
            .provide::<dyn PromptContribution>();
    }

    /// Start the triage dispatcher. Activation runs only for the daemon-side component.
    ///
    /// Without a dispatcher feedback still records; queued items wait for one.
    fn activate(
        &self,
        _cx: &mut author::Activation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        match worker::start(&self.runtime) {
            Ok(()) => tracing::debug!("feedback: triage and report dispatcher started"),
            Err(error) => tracing::warn!(%error, "feedback: triage dispatcher not started"),
        }
        std::future::ready(Ok(()))
    }

    /// End the dispatcher and wait for store work that is under way.
    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The `feedback.*` model tools, offered and run under the plugin configuration.
impl bcode_tool::contract::v2::Tool for FeedbackPlugin {
    fn list_tools(&self, cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(
            tool_service::invocation_context(cx, PLUGIN_ID, ServiceEventEmitter::default())
                .map(|context| tools::list(&context)),
        )
    }

    fn prepare_tool(
        &self,
        cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(
            tool_service::invocation_context(cx, PLUGIN_ID, ServiceEventEmitter::default())
                .and_then(|context| tools::prepare(&context, &request)),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: TypedServiceEventSink<ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        self.run(
            cx,
            bcode_tool::contract::INTERFACE_ID_STR,
            bcode_tool::contract::OP_INVOKE_TOOL,
            move |feedback, context| tools::invoke(feedback, context, &request),
        )
        .await
    }
}

/// Files host-observed failures as detector reports.
impl HostFailureObserver for FeedbackPlugin {
    async fn observe(&self, cx: &Call, failure: host_failure::HostFailure) -> author::Result<()> {
        self.run(
            cx,
            failures::INTERFACE_ID_STR,
            failures::OP_OBSERVE,
            move |feedback, context| feedback.observe_failure(context, &failure),
        )
        .await
    }
}

/// Guidance for `feedback.report` in the system prompt of turns that offer it, unless
/// configuration turns agent reports off.
impl PromptContribution for FeedbackPlugin {
    fn contribute(
        &self,
        cx: &Call,
        request: PromptContributionRequest,
    ) -> impl Future<Output = author::Result<PromptContributionResponse>> + Send {
        std::future::ready(
            bcode_plugin_sdk::definition::product_service_context(
                cx,
                PLUGIN_ID,
                guidance::INTERFACE_ID_STR,
                guidance::OP_CONTRIBUTE.as_str(),
                ServiceEventEmitter::default(),
            )
            .map(|context| PromptContributionResponse {
                sections: guidance_sections(&context, &request),
            }),
        )
    }
}

fn guidance_sections(
    context: &NativeServiceContext,
    request: &PromptContributionRequest,
) -> Vec<prompt_contribution::PromptSection> {
    reporting::prompt_sections(
        request,
        !policy::switched_off(context, bcode_feedback_models::AGENT_REPORTS_CONFIG_KEY),
    )
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `bcode feedback`: the shared feedback command line, run against the daemon.
///
/// `fix` and `investigate` admit agent turns under the launch's execution mode and open the
/// session they start in the TUI, unless they run headless (`--headless`, `--json` or without
/// a terminal).
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    bcode_plugin_sdk::StaticCliRegistration {
        requires_daemon: |_| true,
        command: bcode_feedback_cli::FeedbackCli::command,
        invoke: |matches| invoke_cli(matches, bcode_plugin_sdk::StaticCliExecution::default()),
        invoke_with_execution: Some(invoke_cli),
    }
}

fn invoke_cli(
    matches: clap::ArgMatches,
    execution: bcode_plugin_sdk::StaticCliExecution,
) -> bcode_plugin_sdk::StaticCliFuture {
    Box::pin(async move {
        let cli = bcode_feedback_cli::FeedbackCli::from_arg_matches(&matches)
            .map_err(|error| error.to_string())?;
        if (execution.bypasses_permissions() || execution.disables_tools())
            && !cli.command.admits_turns()
        {
            return Err(
                "execution-mode flags apply only to `feedback fix` and `feedback investigate`"
                    .to_owned(),
            );
        }
        let client = command_client(
            &cli.command,
            bcode_client::BcodeClient::default_endpoint,
            bcode_client::BcodeClient::default_endpoint_without_runtime_context,
        );
        let outcome = bcode_feedback_cli::run_with_execution(
            cli,
            &client,
            bcode_feedback_cli::Execution {
                permission_mode: execution.permission_mode,
                tools: execution.tool_policy,
            },
        )
        .await?;
        Ok(bcode_plugin_sdk::StaticCliOutcome {
            host_action: outcome.open_session.map(|session_id| {
                bcode_plugin_sdk::StaticCliHostAction::OpenSessionTui { session_id }
            }),
            ..bcode_plugin_sdk::StaticCliOutcome::default()
        })
    })
}

/// The daemon client for one command: with the caller's resolved runtime context only when
/// the command may submit model work, so reading and curating feedback never depends on the
/// caller's provider authentication.
fn command_client(
    command: &bcode_feedback_cli::FeedbackCommand,
    with_runtime_context: impl FnOnce() -> bcode_client::BcodeClient,
    without_runtime_context: impl FnOnce() -> bcode_client::BcodeClient,
) -> bcode_client::BcodeClient {
    if command.submits_model_work() {
        with_runtime_context()
    } else {
        without_runtime_context()
    }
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
    FeedbackPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_feedback_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            failures::SERVICE_DESCRIPTOR,
            host_failure::bpdl::SERVICE_PACKAGES
        ),
        (
            guidance::SERVICE_DESCRIPTOR,
            prompt_contribution::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod tests;
