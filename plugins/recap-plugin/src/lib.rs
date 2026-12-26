#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Direct Rust integration for grounded visual recaps; no recap subprocess.
mod diagnostics;
mod model;
mod operations;
mod process_admission;

use bcode_command::{
    CommandAction, CommandArgumentContribution, CommandArgumentKind, CommandContribution,
    CommandExecution, CommandOwner, CommandSessionRequirement, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::activation;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ToolPolicyOperation, ToolPolicyPreparation};
use bcode_tool::{
    ToolDefinition, ToolDiscoveryPolicy, ToolInvocationRequest, ToolInvocationResponse, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

/// Plugin identity.
pub const PLUGIN_ID: &str = "bcode.recap";
/// Direct library-backed recap operations.
const OPERATIONS: [&str; 5] = ["create", "refine", "export", "inspect", "resume"];

/// User commands remain available when model-callable recap tools are disabled.
#[must_use]
pub fn commands() -> Vec<CommandContribution> {
    OPERATIONS
        .into_iter()
        .map(|operation| {
            let id = format!("recap.{operation}");
            let mut arguments = vec![CommandArgumentContribution {
                name: "id".into(),
                kind: CommandArgumentKind::String,
                required: true,
                description: Some("Stable recap identity".into()),
            }];
            for name in match operation {
                "create" => vec!["source", "focus", "transcript"],
                "refine" => vec!["focus"],
                "resume" => vec!["retry_uncertain"],
                _ => vec![],
            } {
                arguments.push(CommandArgumentContribution {
                    name: name.into(),
                    kind: CommandArgumentKind::String,
                    required: name == "source" || operation == "refine",
                    description: None,
                });
            }
            CommandContribution {
                id: id.clone(),
                title: format!("Recap: {operation}"),
                description: Some(
                    "Create or refine a visual recap; export one offline HTML file".into(),
                ),
                category: Some("recap".into()),
                surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
                slash: Some(SlashCommandContribution {
                    name: format!("recap-{operation}"),
                    aliases: BTreeSet::new(),
                }),
                arguments,
                session: CommandSessionRequirement::Optional,
                execution: CommandExecution::Normal,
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
        })
        .collect()
}
fn definitions() -> Vec<ToolDefinition> {
    OPERATIONS.into_iter().map(|operation| {
        let mut properties = json!({"id":{"type":"string","description":"Stable recap identity"}});
        let mut required = vec!["id"];
        if operation == "create" { properties["source"] = json!({"type":"string","description":"Local video within the canonical workspace, or a YouTube URL"}); properties["transcript"] = json!({"type":"string","description":"Optional workspace-confined VTT/SRT file"}); required.push("source"); }
        if matches!(operation, "create" | "refine") { properties["focus"] = json!({"type":"string"}); }
        if operation == "refine" { required.push("focus"); }
        if operation == "resume" { properties["retry_uncertain"]=json!({"type":"string","enum":["true","false"],"description":"Explicit approval to repeat unresolved provider calls"}); }
        ToolDefinition { name: format!("recap.{operation}"), description: format!("{operation} a grounded visual recap using direct Rust library execution. Create/refine require explicitly admitted model-host inference. Local files stay within the canonical workspace; recap data lives in .recap."), input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}) }
    }).collect()
}
/// Bundled or dynamically loaded recap integration.
#[derive(Default)]
pub struct RecapPlugin {
    runtime: RetainedRuntime,
}

impl RecapPlugin {
    /// Run one operation on the plugin's own runtime, awaited from the host's executor.
    async fn run(
        &self,
        context: NativeServiceContext,
        operation: String,
        invocation: String,
        args: BTreeMap<String, String>,
        root: PathBuf,
    ) -> Result<String, String> {
        let runtime = self
            .runtime
            .get()
            .map_err(|_| "recap runtime unavailable")?;
        runtime
            .execute(async move {
                operations::run(&context, &operation, &invocation, &args, &root).await
            })
            .await
            .map_err(|_| "recap runtime unavailable")?
    }
}

impl Plugin for RecapPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_command::contract::v1::Commands>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The recap commands, contributed when the plugin activates.
impl activation::point::Behavior for RecapPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&commands(), &[]))
    }
}

/// The recap commands. They are contributed at activation, so nothing lists them.
impl bcode_command::contract::v1::Commands for RecapPlugin {
    fn list(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<bcode_command::CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported recap operation",
        )))
    }

    async fn invoke(
        &self,
        cx: &Call,
        request: InvokeCommandRequest,
    ) -> author::Result<InvokeCommandResponse> {
        let Some(command_context) = request.context else {
            return Err(author::Error::service(
                "context_required",
                "recap requires canonical workspace context",
            ));
        };
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::OP_INVOKE.as_str(),
            ServiceEventEmitter::default(),
        )?;
        let names = commands()
            .into_iter()
            .find(|command| command.id == request.command_id)
            .map(|command| command.arguments)
            .unwrap_or_default()
            .into_iter()
            .map(|argument| argument.name)
            .collect::<Vec<_>>();
        let result = match operations::command_arguments(request.args, &names) {
            Ok(args) => {
                self.run(
                    context,
                    request.command_id.clone(),
                    request.command_id,
                    args,
                    command_context.working_directory(),
                )
                .await
            }
            Err(error) => Err(error),
        };
        Ok(InvokeCommandResponse {
            success: result.is_ok(),
            message: Some(result.unwrap_or_else(|error| error)),
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: Vec::new(),
        })
    }
}

/// The recap tools.
impl bcode_tool::contract::v2::Tool for RecapPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(ToolList::with_runtime_stable_discovery(
            definitions(),
            |definition| ToolDiscoveryPolicy {
                version: 1,
                read_only: definition.name == "recap.inspect",
                capabilities: Vec::new(),
            },
        )))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(&request, definitions(), prepare_operation).map_err(author::Error::from),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        let Some(root) = request
            .preparation_descriptor
            .get("root")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from)
        else {
            return Err(author::Error::service(
                "preparation_required",
                "recap tool requires authorized preparation",
            ));
        };
        let args = serde_json::from_value(request.arguments)
            .map_err(|_| author::Error::service("invalid_request", "invalid recap arguments"))?;
        let context = tool_service::invocation_context(
            cx,
            PLUGIN_ID,
            ServiceEventEmitter::from_tool_events(events),
        )?;
        let result = self
            .run(context, request.name, request.tool_call_id, args, root)
            .await;
        Ok(ToolInvocationResponse {
            is_error: result.is_err(),
            output: result.unwrap_or_else(|error| error),
            content: Vec::new(),
            full_output: None,
            result: None,
        })
    }
}

fn prepare_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<ToolPolicyPreparation, String> {
    let root = operations::preparation_root(request)?;
    let args: BTreeMap<String, String> =
        serde_json::from_value(request.invocation.arguments.clone())
            .map_err(|_| "invalid recap arguments")?;
    operations::validate(&definition.name, &args, &root)?;
    let mut facts = operations::policy_operations(&definition.name, &args, &root)?;
    let operation = if facts.len() == 1 {
        facts.remove(0)
    } else {
        ToolPolicyOperation::Compound { operations: facts }
    };
    Ok(
        ToolPolicyPreparation::new(definition.name != "recap.inspect", operation)
            .with_descriptor(json!({"root":root})),
    )
}

bcode_plugin_sdk::declared_plugin!(
    RecapPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
    ],
);

#[cfg(test)]
mod tests {
    #[test]
    fn commands_and_tools_are_portable_and_namespaced() {
        let commands = super::commands();
        assert_eq!(commands.len(), 5);
        assert!(commands.iter().all(|command| command.slash.is_some()));
        let tools = super::definitions();
        assert_eq!(tools.len(), 5);
        assert!(
            tools
                .iter()
                .all(|tool| tool.input_schema["additionalProperties"] == false)
        );
    }
}
