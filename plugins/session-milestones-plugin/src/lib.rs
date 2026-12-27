#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Disableable milestone policy and command plugin. Canonical reads remain host-owned.

pub mod policy;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandList, CommandOwner,
    CommandSessionRequirement, CommandSurface, CommandTextFormat, InvokeCommandRequest,
    InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bcode_plugin_sdk::milestones::{
    self, MilestonesHostRequest, contract::client, policy_contract,
};
use bcode_plugin_sdk::settled_turn::contract as observer_contract;
use bcode_plugin_sdk::{InvocationHostPort, NestedServiceError};
use bcode_tool::ToolInvocationServiceRequest;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;

const PLUGIN_ID: &str = "bcode.session-milestones";
const COMMAND_ID: &str = "session-milestones.milestones";
const UNAVAILABLE: &str = "milestone host service unavailable";

/// Native milestone policy plugin, containing no provider or persistence implementation.
#[derive(Default)]
pub struct SessionMilestonesPlugin;

impl Plugin for SessionMilestonesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_command::contract::v1::Commands>()
            .provide::<dyn observer_contract::v1::SettledTurnObserver>()
            .provide::<dyn policy_contract::v1::SessionMilestonesPolicy>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for SessionMilestonesPlugin {
    /// Contributes the `/milestones` command.
    ///
    /// # Errors
    /// Fails when the command contribution cannot be encoded.
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[command()], &[]))
    }
}

/// The `/milestones` command: reads, or explicitly generates, through the host's milestone
/// service.
impl bcode_command::contract::v1::Commands for SessionMilestonesPlugin {
    /// Not supported by this plugin; the command is contributed at activation.
    ///
    /// # Errors
    /// Always fails with `unsupported_operation`.
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported milestone operation",
        )))
    }

    /// Forwards the command to the host and appends the host's reply as plain text.
    ///
    /// # Errors
    /// Fails for another command ID, a missing session, arguments other than nothing, `list`
    /// or `generate`, an unavailable or cancelled host operation, or an invalid host response.
    async fn invoke(
        &self,
        cx: &Call,
        request: InvokeCommandRequest,
    ) -> author::Result<InvokeCommandResponse> {
        let invocation = bcode_plugin_sdk::definition::product_invocation(cx)
            .map_err(|_| author::Error::service("unavailable", UNAVAILABLE))?;
        invoke_command(&invocation.host, request).await
    }
}

/// Settled-turn observation: asks the host to evaluate eligible turns.
impl observer_contract::v1::SettledTurnObserver for SessionMilestonesPlugin {
    /// Answers with a host evaluation request, or no action for an ineligible turn.
    ///
    /// # Errors
    /// Fails with `observer_unavailable` when the call is already cancelled.
    fn observe(
        &self,
        cx: &Call,
        facts: observer_contract::SettledTurn,
    ) -> impl Future<Output = author::Result<observer_contract::ObserverResponse>> + Send {
        let cancelled = cx
            .cancellation()
            .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled);
        std::future::ready(if cancelled {
            Err(author::Error::service(
                "observer_unavailable",
                "settled observer unavailable",
            ))
        } else {
            Ok(observer_response(&facts.into()).into())
        })
    }

    /// Not supported by this plugin.
    ///
    /// # Errors
    /// Always fails with `unsupported_operation`.
    fn review(
        &self,
        _cx: &Call,
        _request: observer_contract::ReviewRequest,
    ) -> impl Future<Output = author::Result<observer_contract::ReviewResponse>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "unsupported observer operation",
        )))
    }
}

/// The milestone policy: pure queries over their requests.
impl policy_contract::v1::SessionMilestonesPolicy for SessionMilestonesPlugin {
    /// Applies [`policy::decide`] to the request.
    ///
    /// # Errors
    /// Never fails; ineligibility is reported in the decision.
    fn decide(
        &self,
        _cx: &Call,
        request: policy_contract::DecideRequest,
    ) -> impl Future<Output = author::Result<policy_contract::Decision>> + Send {
        std::future::ready(Ok(policy::decide(
            &policy::config(request.config),
            &request.facts,
        )))
    }

    /// Applies [`policy::prompt`] to the request.
    ///
    /// # Errors
    /// Fails with `invalid_context` when [`policy::prompt`] does.
    fn prompt(
        &self,
        _cx: &Call,
        request: policy_contract::PromptRequest,
    ) -> impl Future<Output = author::Result<policy_contract::MilestonePrompt>> + Send {
        std::future::ready(
            policy::prompt(&request.context.into(), request.max_input_tokens)
                .map(|(system, user)| policy_contract::MilestonePrompt { system, user })
                .map_err(|error| author::Error::service("invalid_context", error)),
        )
    }

    /// Applies [`policy::validate`] to the generated text.
    ///
    /// # Errors
    /// Fails with `invalid_output` when [`policy::validate`] rejects the text.
    fn validate(
        &self,
        _cx: &Call,
        request: policy_contract::ValidateRequest,
    ) -> impl Future<Output = author::Result<policy_contract::Generated>> + Send {
        std::future::ready(
            policy::validate(&request.text)
                .map(Into::into)
                .map_err(|error| author::Error::service("invalid_output", error)),
        )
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
    .application_call();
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

/// What the arguments of `/milestones` ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    List,
    Generate,
}

fn command_request(args: &str) -> Result<Asked, &'static str> {
    match args.trim() {
        "" | "list" => Ok(Asked::List),
        "generate" => Ok(Asked::Generate),
        _ => Err("usage: /milestones [list|generate]"),
    }
}

async fn invoke_command(
    host: &InvocationHostPort,
    request: InvokeCommandRequest,
) -> author::Result<InvokeCommandResponse> {
    let refuse = author::Error::service;
    if request.command_id != COMMAND_ID {
        return Err(refuse("unknown_command", "unknown milestone command"));
    }
    let Some(session_id) = request.context.and_then(|context| context.session()) else {
        return Err(refuse(
            "session_required",
            "milestones require an active session",
        ));
    };
    let args = request.args.get("arguments").map_or("", String::as_str);
    let asked = command_request(args).map_err(|error| refuse("invalid_arguments", error))?;
    let request = milestones::contract::MilestonesHostRequest {
        session_id: session_id.into(),
    };
    let answer = match asked {
        Asked::List => {
            host.invoke::<client::ReadEndpoint>(&client::ReadRequest { request })
                .await
        }
        Asked::Generate => {
            host.invoke::<client::GenerateEndpoint>(&client::GenerateRequest { request })
                .await
        }
    };
    let response = answer.map_err(|error| match error {
        NestedServiceError::Cancelled => refuse("cancelled", "milestone operation cancelled"),
        _ => refuse("unavailable", UNAVAILABLE),
    })?;
    Ok(InvokeCommandResponse {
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

bcode_plugin_sdk::declared_plugin!(
    SessionMilestonesPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            observer_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::settled_turn::bpdl::SERVICE_PACKAGES
        ),
        (
            policy_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::milestones::policy_bpdl::SERVICE_PACKAGES
        ),
    ],
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_never_requests_paid_generation_implicitly() {
        assert_eq!(command_request(""), Ok(Asked::List));
        assert_eq!(command_request(" list "), Ok(Asked::List));
        assert_eq!(command_request("generate"), Ok(Asked::Generate));
        assert!(command_request("force").is_err());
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
            bcode_plugin_sdk::milestones::MilestonesHostRequest::from_application_call(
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
