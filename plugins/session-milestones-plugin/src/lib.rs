#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Disableable milestone policy and command plugin. Canonical reads remain host-owned.

pub mod policy;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandOwner,
    CommandSessionRequirement, CommandSurface, CommandTextFormat, InvokeCommandResponse,
    SlashCommandContribution,
};
use bcode_plugin_sdk::milestones::{self, MilestonesHostRequest, MilestonesHostResponse};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::collections::BTreeSet;

const PLUGIN_ID: &str = "bcode.session-milestones";
const COMMAND_ID: &str = "session-milestones.milestones";

/// Native milestone policy plugin, containing no provider or persistence implementation.
#[derive(Default)]
pub struct SessionMilestonesPlugin;

impl RustPlugin for SessionMilestonesPlugin {
    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        registrar
            .register(&command())
            .map_err(|error| PluginError::failed(error.to_string()))
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id
            == bcode_plugin_sdk::settled_turn::contract::INTERFACE_ID_STR
        {
            return invoke_observer(&context);
        }
        if context.request.interface_id
            == bcode_plugin_sdk::milestones::policy_contract::INTERFACE_ID_STR
        {
            return invoke_policy(&context);
        }
        if !command_service::is_command_request(&context.request)
            || context.request.operation != bcode_command::contract::OP_INVOKE.as_str()
        {
            return ServiceResponse::error(
                "unsupported_operation",
                "unsupported milestone operation",
            );
        }
        invoke_command(&context)
    }
}

fn command() -> CommandContribution {
    CommandContribution {
        id: COMMAND_ID.into(),
        title: "Session Milestones".into(),
        description: Some(
            "Read milestones; use /milestones generate for explicitly configured paid generation"
                .into(),
        ),
        category: Some("session".into()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: "milestones".into(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: CommandSessionRequirement::Required,
        execution: CommandExecution::Immediate,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.into(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.into(),
            command_id: COMMAND_ID.into(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

fn observer_response(
    facts: &bcode_plugin_sdk::settled_turn::SettledTurn,
) -> bcode_plugin_sdk::settled_turn::ObserverResponse {
    use bcode_plugin_sdk::settled_turn::ObserverResponse;
    if facts.cancellation_requested
        || facts.continuity == bcode_plugin_sdk::settled_turn::ExecutionContinuity::Recovery
        || facts.outcome != bcode_session_models::ModelTurnOutcome::Completed
        || facts.priority != bcode_session_models::TurnPriority::Interactive
        || facts.has_origin
        || facts.correlated
    {
        return ObserverResponse::NoAction;
    }
    let (operation, payload) = MilestonesHostRequest::EvaluateSettled {
        session_id: facts.session_id,
    }
    .bridge_call();
    ObserverResponse::Application {
        request: ToolInvocationServiceRequest {
            invocation_id: "settled-turn".into(),
            request_id: format!("settled-{}-{}", facts.session_id, facts.trigger_sequence),
            route_id: None,
            interface_id: milestones::contract::INTERFACE_ID_STR.into(),
            operation,
            payload,
        },
    }
}

fn invoke_observer(context: &NativeServiceContext) -> ServiceResponse {
    if context.request.operation != bcode_plugin_sdk::settled_turn::contract::OP_OBSERVE.as_str()
        || context.cancellation.is_cancelled()
    {
        return ServiceResponse::error("observer_unavailable", "settled observer unavailable");
    }
    match bcode_plugin_sdk::settled_turn::ObserverCall::decode(&context.request) {
        Ok(bcode_plugin_sdk::settled_turn::ObserverCall::Observe(facts)) => {
            bcode_plugin_sdk::settled_turn::observe_response(observer_response(&facts))
        }
        Ok(bcode_plugin_sdk::settled_turn::ObserverCall::Review(_)) => {
            ServiceResponse::error("unsupported_operation", "unsupported observer operation")
        }
        Err(response) => response,
    }
}

fn invoke_policy(context: &NativeServiceContext) -> ServiceResponse {
    use bcode_plugin_sdk::milestones::policy_contract::{self as contract, client};
    let request = &context.request;
    let operation = request.operation.as_str();
    if operation == contract::OP_DECIDE.as_str() {
        return answer::<client::DecideEndpoint>(request, |call| {
            Ok(policy::decide(
                &policy::config(call.request.config),
                &call.request.facts,
            ))
        });
    }
    if operation == contract::OP_PROMPT.as_str() {
        return answer::<client::PromptEndpoint>(request, |call| {
            policy::prompt(&call.request.context.into(), call.request.max_input_tokens)
                .map(|(system, user)| contract::MilestonePrompt { system, user })
                .map_err(|error| ServiceResponse::error("invalid_context", error))
        });
    }
    if operation == contract::OP_VALIDATE.as_str() {
        return answer::<client::ValidateEndpoint>(request, |call| {
            policy::validate(&call.request.text)
                .map(Into::into)
                .map_err(|error| ServiceResponse::error("invalid_output", error))
        });
    }
    ServiceResponse::error(
        "unsupported_operation",
        "unsupported milestone policy operation",
    )
}

/// Answer one policy call with its checked response frame.
fn answer<E>(
    request: &bcode_plugin_sdk::ServiceRequest,
    respond: impl FnOnce(E::Request) -> Result<E::Response, ServiceResponse>,
) -> ServiceResponse
where
    E: bcode_plugin_sdk::TypedServiceEndpoint,
    E::Request: serde::de::DeserializeOwned,
    E::Response: serde::Serialize,
{
    match bcode_plugin_sdk::decode_endpoint_request::<E>(request).and_then(respond) {
        Ok(response) => bcode_plugin_sdk::endpoint_response::<E>(&response),
        Err(error) => error,
    }
}

fn command_request(
    session_id: bcode_session_models::SessionId,
    args: &str,
) -> Result<MilestonesHostRequest, &'static str> {
    match args.trim() {
        "" | "list" => Ok(MilestonesHostRequest::Read { session_id }),
        "generate" => Ok(MilestonesHostRequest::Generate { session_id }),
        _ => Err("usage: /milestones [list|generate]"),
    }
}

fn invoke_command(context: &NativeServiceContext) -> ServiceResponse {
    let Ok(request) = command_service::decode_invoke(&context.request) else {
        return ServiceResponse::error("invalid_request", "invalid milestone command");
    };
    if request.command_id != COMMAND_ID {
        return ServiceResponse::error("unknown_command", "unknown milestone command");
    }
    let Some(session_id) = request.context.and_then(|context| context.session()) else {
        return ServiceResponse::error("session_required", "milestones require an active session");
    };
    let args = request
        .args
        .get("arguments")
        .map_or("", String::as_str)
        .trim();
    let host_request = match command_request(session_id, args) {
        Ok(request) => request,
        Err(error) => return ServiceResponse::error("invalid_arguments", error),
    };
    let (operation, payload) = host_request.bridge_call();
    let response = context.bridge.request(&ServiceBridgeRequest::InvokeService(
        ToolInvocationServiceRequest {
            invocation_id: COMMAND_ID.into(),
            request_id: format!("{COMMAND_ID}-{session_id}"),
            route_id: None,
            interface_id: milestones::contract::INTERFACE_ID_STR.into(),
            operation,
            payload,
        },
    ));
    let response: MilestonesHostResponse = match response {
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload,
        })) => match serde_json::from_value(payload) {
            Ok(response) => response,
            Err(_) => {
                return ServiceResponse::error(
                    "invalid_response",
                    "invalid milestone host response",
                );
            }
        },
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Cancelled)) => {
            return ServiceResponse::error("cancelled", "milestone operation cancelled");
        }
        _ => return ServiceResponse::error("unavailable", "milestone host service unavailable"),
    };
    command_service::respond(&InvokeCommandResponse {
        success: response.success,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::AppendText {
            text: response.text,
            format: CommandTextFormat::PlainText,
        }],
    })
}

bcode_plugin_sdk::define_plugin!(
    SessionMilestonesPlugin,
    metadata = bcode_plugin_sdk::definition::PluginMetadata {
        plugin_id: "bcode.session-milestones".into(),
        version: "0.0.1".into(),
        roles: vec![bcode_plugin_sdk::definition::ComponentRole::Backend],
        required_capabilities: Vec::new(),
        contracts: vec![bcode_plugin_sdk::definition::ContractDescriptor {
            interface_id: bcode_plugin_sdk::definition::PRODUCT_SERVICE_INTERFACE.into(),
            major: 1,
            minor: 0,
        }],
        manifest_toml: Some(include_str!("../bcode-plugin.toml").into()),
    },
    registrations = bcode_plugin_sdk::definition::ProductRegistrations::default()
        .with_service_contract(bcode_plugin_sdk::settled_turn::service_contract())
        .with_service_contract(bcode_plugin_sdk::milestones::policy_service_contract()),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_never_requests_paid_generation_implicitly() {
        let session_id = bcode_session_models::SessionId::new();
        assert!(matches!(
            command_request(session_id, ""),
            Ok(MilestonesHostRequest::Read { .. })
        ));
        assert!(matches!(
            command_request(session_id, "list"),
            Ok(MilestonesHostRequest::Read { .. })
        ));
        assert!(matches!(
            command_request(session_id, "generate"),
            Ok(MilestonesHostRequest::Generate { .. })
        ));
        assert!(command_request(session_id, "force").is_err());
    }

    #[test]
    fn milestone_command_is_session_scoped_and_plugin_owned() {
        let command = command();
        assert_eq!(command.slash.unwrap().name, "milestones");
        assert_eq!(command.session, CommandSessionRequirement::Required);
        assert_eq!(
            command.owner,
            CommandOwner::Plugin {
                plugin_id: PLUGIN_ID.into()
            }
        );
    }
}

#[cfg(test)]
mod observer_tests {
    use super::observer_response;
    use bcode_plugin_sdk::settled_turn::{ObserverResponse, SettledTurn};
    use bcode_session_models::{ModelTurnOutcome, SessionId, TurnPriority};
    #[test]
    fn applicability_is_plugin_owned_and_automatic_is_not_explicit() {
        let facts = SettledTurn {
            session_id: SessionId::new(),
            turn_id: "turn".into(),
            trigger_sequence: 2,
            outcome: ModelTurnOutcome::Completed,
            priority: TurnPriority::Interactive,
            has_origin: false,
            correlated: false,
            continuity: bcode_plugin_sdk::settled_turn::ExecutionContinuity::Fresh,
            cancellation_requested: false,
        };
        let ObserverResponse::Application { request } = observer_response(&facts) else {
            panic!("eligible turn");
        };
        assert_eq!(
            bcode_plugin_sdk::milestones::MilestonesHostRequest::from_bridge_call(
                &request.operation,
                request.payload
            ),
            Some(
                bcode_plugin_sdk::milestones::MilestonesHostRequest::EvaluateSettled {
                    session_id: facts.session_id
                }
            )
        );
        for excluded in [
            SettledTurn {
                cancellation_requested: true,
                ..facts.clone()
            },
            SettledTurn {
                continuity: bcode_plugin_sdk::settled_turn::ExecutionContinuity::Recovery,
                ..facts.clone()
            },
            SettledTurn {
                has_origin: true,
                ..facts.clone()
            },
            SettledTurn {
                correlated: true,
                ..facts.clone()
            },
            SettledTurn {
                priority: TurnPriority::Background,
                ..facts.clone()
            },
            SettledTurn {
                outcome: ModelTurnOutcome::Cancelled,
                ..facts.clone()
            },
            SettledTurn {
                outcome: ModelTurnOutcome::Error,
                ..facts
            },
        ] {
            assert!(matches!(
                observer_response(&excluded),
                ObserverResponse::NoAction
            ));
        }
    }
}
