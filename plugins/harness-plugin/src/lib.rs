#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Entry points for external sessions and delegated Bcode children. This plugin owns no process,
//! session store or scheduler.
//! The invocation-scoped application bridge owns admission and canonical receipts.

mod call;
pub mod configuration;
mod delegation;
mod ledger;
mod native;
mod notifications;
mod queue;
mod tools;
pub use delegation::{CONTINUE_TOOL, DELEGATE_TOOL, RESULT_TOOL, SIMPLE_TOOLS};

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_harness_models::{
    HarnessConfigurationFailure, HarnessInstanceCatalog, HarnessInstanceSelection,
    HarnessNativeSetup, HarnessNativeSetupRequest, HarnessPreparedInstance, RegistrationCommit,
    RegistrationFailure, RegistrationResolution, RegistrationResolveRequest, RegistrationSnapshot,
    configuration_contract, registrations_contract,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::{
    NativeServiceContext, ServiceEventEmitter, activation, child_outcome, dispatch_notification,
};
use bcode_tool::{
    ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::OperationId;
use bmux_plugin_sdk::author::{self, Call, Declarations, Error, Plugin};
use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

/// Manifest identity of the disableable generic harness integration.
pub const PLUGIN_ID: &str = "bcode.harness";

/// Integration that stores only local native registrations; canonical history and recovery stay
/// host-owned.
///
/// Calls run side by side: a call that waits (a `harness.wait` blocking until children finish,
/// a delegation's admission round trip) never holds up another session's or the same turn's
/// other harness calls.
#[derive(Default)]
pub struct HarnessPlugin {
    /// Calls wait for the host's answers and read registrations, off the host's executor.
    runtime: RetainedRuntime,
}

impl Plugin for HarnessPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn Commands>()
            .provide::<dyn configuration_contract::v1::HarnessConfiguration>()
            .provide::<dyn registrations_contract::v1::HarnessRegistrations>()
            .provide::<dyn child_outcome::contract::v1::ChildOutcomeNotifier>()
            .provide::<dyn dispatch_notification::contract::v1::DispatchNotifier>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| Error::failed(error.to_string()))
    }
}

impl HarnessPlugin {
    /// Run `work` off the host's executor with the settings and bridge of the invocation `cx`
    /// serves.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        interface: &str,
        operation: OperationId,
        work: impl FnOnce(&NativeServiceContext) -> author::Result<T> + Send + 'static,
    ) -> author::Result<T> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            interface,
            operation.as_str(),
            ServiceEventEmitter::default(),
        )?;
        self.runtime
            .run_blocking(move || work(&context))
            .await
            .map_err(|_| Error::service("unavailable", "managed harness runtime unavailable"))?
    }
}

/// The advanced operations as palette commands, contributed when the plugin activates.
impl activation::point::Behavior for HarnessPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        let commands = call::OPERATIONS.map(command);
        std::future::ready(activation::contributions(&commands, &[]))
    }
}

fn command(operation: bcode_plugin_sdk::managed_session::CallOperation) -> CommandContribution {
    let operation = operation.as_str();
    let id = format!("harness.{operation}");
    CommandContribution {
        id: id.clone(),
        title: format!("External Session: {operation}"),
        description: Some("Use the managed-session application boundary; retain mutation identities to reconcile lost acknowledgements".into()),
        category: Some("harness".into()),
        surfaces: BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: vec![bcode_command::CommandArgumentContribution {
            name: "request_json".into(),
            kind: bcode_command::CommandArgumentKind::Json,
            required: true,
            description: Some("Bounded ManagedSessionCall; no sensitive auth material".into()),
        }],
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.into(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.into(),
            command_id: id,
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

impl bcode_tool::contract::v2::Tool for HarnessPlugin {
    async fn list_tools(&self, cx: &Call) -> author::Result<ToolList> {
        self.run(
            cx,
            bcode_tool::contract::INTERFACE_ID_STR,
            bcode_tool::contract::OP_LIST_TOOLS,
            |context| Ok(tools::list(context)),
        )
        .await
    }

    async fn prepare_tool(
        &self,
        cx: &Call,
        request: ToolPreparationRequest,
    ) -> author::Result<ToolPreparationResponse> {
        self.run(
            cx,
            bcode_tool::contract::INTERFACE_ID_STR,
            bcode_tool::contract::OP_PREPARE_TOOL,
            move |context| tools::prepare(context, &request),
        )
        .await
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        self.run(
            cx,
            bcode_tool::contract::INTERFACE_ID_STR,
            bcode_tool::contract::OP_INVOKE_TOOL,
            move |context| tools::invoke_prepared(context, request),
        )
        .await
    }
}

impl Commands for HarnessPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(Error::service(
            "unsupported_operation",
            "harness commands are contributed, not listed",
        )))
    }

    async fn invoke(
        &self,
        cx: &Call,
        request: InvokeCommandRequest,
    ) -> author::Result<InvokeCommandResponse> {
        self.run(
            cx,
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::OP_INVOKE,
            move |context| invoke_command(context, &request),
        )
        .await
    }
}

impl configuration_contract::v1::HarnessConfiguration for HarnessPlugin {
    async fn catalog(
        &self,
        cx: &Call,
    ) -> author::Result<Result<HarnessInstanceCatalog, HarnessConfigurationFailure>> {
        self.run(
            cx,
            configuration_contract::INTERFACE_ID_STR,
            configuration_contract::OP_CATALOG,
            |context| Ok(configuration::serve_catalog(context)),
        )
        .await
    }

    async fn prepare(
        &self,
        cx: &Call,
        selection: HarnessInstanceSelection,
    ) -> author::Result<Result<HarnessPreparedInstance, HarnessConfigurationFailure>> {
        self.run(
            cx,
            configuration_contract::INTERFACE_ID_STR,
            configuration_contract::OP_PREPARE,
            move |context| configuration::serve_prepare(context, selection),
        )
        .await
    }

    async fn prepare_setup(
        &self,
        cx: &Call,
        request: HarnessNativeSetupRequest,
    ) -> author::Result<Result<HarnessNativeSetup, HarnessConfigurationFailure>> {
        self.run(
            cx,
            configuration_contract::INTERFACE_ID_STR,
            configuration_contract::OP_PREPARE_SETUP,
            move |context| configuration::serve_prepare_setup(context, request),
        )
        .await
    }
}

impl registrations_contract::v1::HarnessRegistrations for HarnessPlugin {
    async fn snapshot(
        &self,
        cx: &Call,
    ) -> author::Result<Result<RegistrationSnapshot, RegistrationFailure>> {
        self.run(
            cx,
            registrations_contract::INTERFACE_ID_STR,
            registrations_contract::OP_SNAPSHOT,
            |context| Ok(configuration::registrations::serve_snapshot(context)),
        )
        .await
    }

    async fn resolve(
        &self,
        cx: &Call,
        request: RegistrationResolveRequest,
    ) -> author::Result<Result<RegistrationResolution, RegistrationFailure>> {
        self.run(
            cx,
            registrations_contract::INTERFACE_ID_STR,
            registrations_contract::OP_RESOLVE,
            move |context| configuration::registrations::serve_resolve(context, request),
        )
        .await
    }

    async fn commit(
        &self,
        cx: &Call,
        request: RegistrationCommit,
    ) -> author::Result<Result<RegistrationSnapshot, RegistrationFailure>> {
        self.run(
            cx,
            registrations_contract::INTERFACE_ID_STR,
            registrations_contract::OP_COMMIT,
            move |context| configuration::registrations::serve_commit(context, request),
        )
        .await
    }
}

impl child_outcome::contract::v1::ChildOutcomeNotifier for HarnessPlugin {
    fn compose(
        &self,
        _cx: &Call,
        request: child_outcome::ComposeRequest,
    ) -> impl Future<Output = author::Result<child_outcome::ComposeResponse>> + Send {
        std::future::ready(Ok(notifications::compose(&request)))
    }
}

impl dispatch_notification::contract::v1::DispatchNotifier for HarnessPlugin {
    fn compose(
        &self,
        _cx: &Call,
        request: dispatch_notification::ComposeRequest,
    ) -> impl Future<Output = author::Result<child_outcome::ComposeResponse>> + Send {
        std::future::ready(Ok(notifications::compose_dispatch(&request)))
    }
}

fn invoke_command(
    context: &NativeServiceContext,
    request: &InvokeCommandRequest,
) -> author::Result<InvokeCommandResponse> {
    let Some(operation) = request
        .command_id
        .strip_prefix("harness.")
        .and_then(call::operation)
    else {
        return Err(Error::service("unknown_command", "unknown harness command"));
    };
    // Command args carry no route or caller authority. The host verifies the active command
    // invocation and separately admits the operation, just as for prepared tools.
    let Some(encoded) = request
        .args
        .get("request_json")
        .filter(|text| text.len() <= call::MAX_REQUEST_BYTES)
    else {
        return Err(Error::service(
            "invalid_request",
            "supply bounded request_json with retained mutation identities",
        ));
    };
    if request.args.len() != 1 {
        return Err(Error::service(
            "invalid_request",
            "unexpected harness command arguments",
        ));
    }
    let Ok(value) = serde_json::from_str(encoded) else {
        return Err(Error::service(
            "invalid_request",
            "invalid harness request JSON",
        ));
    };
    let Ok(payload) = call::validated_payload(operation, value) else {
        return Err(Error::service(
            "invalid_request",
            "invalid managed harness request",
        ));
    };
    // Correlation is not authority; the command bridge must bind its active caller independently.
    let invocation_id = payload["harness"]["request_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    match tools::bridge(context, invocation_id, None, operation.as_str(), payload) {
        Ok(payload) => Ok(InvokeCommandResponse {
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
        Err(()) => Err(Error::service(
            "managed_session_unavailable",
            "managed session application rejected or could not reconcile this operation",
        )),
    }
}

// Identity and service declarations come from bcode-plugin.toml.
bcode_plugin_sdk::declared_plugin!(
    HarnessPlugin,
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
            configuration_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            registrations_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            child_outcome::contract::SERVICE_DESCRIPTOR,
            child_outcome::bpdl::SERVICE_PACKAGES
        ),
        (
            dispatch_notification::contract::SERVICE_DESCRIPTOR,
            child_outcome::bpdl::SERVICE_PACKAGES
        ),
    ],
);
