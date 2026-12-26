//! Questions that stay open in the background, and the `question.manage` tool.
//!
//! `question` opens its form through the host's background interactions
//! ([`bcode_plugin_sdk::background_interaction`]) and returns at once with the question's id.
//! The host keeps the form open, delivers the outcome to the session and answers what
//! `question.manage` asks. A question that must be waited for (`wait: true`), and one whose
//! host keeps no background interactions, is a blocking exchange instead.

use super::{NormalizedQuestionRequest, QUESTION_EXCHANGE_SCHEMA};
use bcode_plugin_sdk::background_interaction::{
    Interaction, NO_COMPATIBLE_CONSUMER, OpenInteractions, OpenRequest, UNSUPPORTED, Withdrawal,
    bounded_title, host_contract,
};
use bcode_plugin_sdk::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::{ToolDefinition, ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use serde::Deserialize;
use serde_json::{Value, json};

/// The tool that lists, reads and withdraws open questions.
pub const MANAGE_TOOL_NAME: &str = "question.manage";

/// What became of an attempt to leave a question open.
pub enum Opened {
    /// It is open under this identity.
    Pending(Interaction),
    /// The host keeps no background interaction for this invocation: ask and wait instead.
    Unsupported,
    /// No connected client can answer; nothing was asked.
    NoConsumer,
}

/// The title clients and notifications show: the question text, numbered when there are several.
pub fn title(request: &NormalizedQuestionRequest) -> String {
    let text = match request.questions.as_slice() {
        [question] => question.text.clone(),
        questions => questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                format!("{}. {}", index.saturating_add(1), question.text.trim())
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    bounded_title(&text)
}

/// The exchange payload: the request, with the title clients display.
pub fn payload(request: &NormalizedQuestionRequest) -> Value {
    let mut payload = serde_json::to_value(request).unwrap_or(Value::Null);
    if let Some(fields) = payload.as_object_mut() {
        fields.insert(
            bcode_tool::ToolExchangeRequest::TITLE_FIELD.to_owned(),
            Value::String(title(request)),
        );
    }
    payload
}

/// Leave `request` open, or say why it has to be asked another way.
///
/// # Errors
///
/// Returns the reason when the request cannot be encoded, the host cannot be reached, refuses
/// or cancels the question, or answers unexpectedly.
pub fn open(
    bridge: &ServiceBridge,
    invocation_id: &str,
    exchange_id: &str,
    request: &NormalizedQuestionRequest,
) -> Result<Opened, String> {
    let open = host_contract::client::OpenRequest {
        request: OpenRequest {
            id: exchange_id.to_owned(),
            schema: QUESTION_EXCHANGE_SCHEMA.to_owned(),
            schema_version: 1,
            title: title(request),
            payload: payload(request),
            required: request.questions.iter().any(|question| question.required),
        },
    };
    match call(
        bridge,
        invocation_id,
        host_contract::OP_OPEN.as_str(),
        json_value(open)?,
    )? {
        ToolInvocationServiceResolution::Responded { payload } => serde_json::from_value(payload)
            .map(Opened::Pending)
            .map_err(|error| format!("unexpected answer to an opened question: {error}")),
        ToolInvocationServiceResolution::Unsupported => Ok(Opened::Unsupported),
        ToolInvocationServiceResolution::Failed { code, .. } if code == UNSUPPORTED => {
            Ok(Opened::Unsupported)
        }
        ToolInvocationServiceResolution::Failed { code, .. } if code == NO_COMPATIBLE_CONSUMER => {
            Ok(Opened::NoConsumer)
        }
        ToolInvocationServiceResolution::Failed { message, .. } => {
            Err(format!("the question could not be asked: {message}"))
        }
        ToolInvocationServiceResolution::Cancelled => {
            Err(super::question_controller::EXCHANGE_CANCELLED.to_owned())
        }
    }
}

/// The tool result of a question left open.
pub fn pending_result(interaction: &Interaction) -> String {
    format!(
        "The question is open and pending; nobody has answered it yet.\nid: {}\n\
         Keep working on whatever does not depend on the answer, and do not guess it. You are \
         told the outcome in a message once it is answered or dismissed. Use {MANAGE_TOOL_NAME} \
         to withdraw it if the answer stops mattering.",
        interaction.id
    )
}

/// Arguments of `question.manage`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageArguments {
    #[serde(default)]
    action: ManageAction,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ManageAction {
    #[default]
    List,
    Read,
    Withdraw,
}

/// The `question.manage` definition.
pub fn manage_definition() -> ToolDefinition {
    ToolDefinition {
        name: MANAGE_TOOL_NAME.to_owned(),
        description: "Work with the questions you asked with `question` that are still open: \
            list them, read one (its state, or its outcome once it has one), or withdraw one whose \
            answer no longer matters, which closes the form everywhere. Outcomes are delivered to \
            you on their own; do not poll for them."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "read", "withdraw"],
                    "description": "list (default): the open questions of this session. read: one question. withdraw: close one without an answer."
                },
                "id": { "type": "string", "description": "read, withdraw: the id `question` returned." }
            }
        }),
    }
}

/// Run `question.manage`.
///
/// # Errors
///
/// Returns why the arguments or the request were refused.
pub fn manage(
    bridge: &ServiceBridge,
    invocation_id: &str,
    arguments: Value,
) -> Result<String, String> {
    let ManageArguments { action, id } = serde_json::from_value(arguments)
        .map_err(|error| format!("invalid {MANAGE_TOOL_NAME} arguments: {error}"))?;
    if action == ManageAction::List {
        return ask::<OpenInteractions>(
            bridge,
            invocation_id,
            host_contract::OP_LIST.as_str(),
            Value::Null,
        )
        .map(|open| describe_open(&open.interactions));
    }
    let id = id
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| format!("{MANAGE_TOOL_NAME} needs the `id` of the question"))?;
    if action == ManageAction::Read {
        let request = json_value(host_contract::client::ReadRequest { id })?;
        return ask::<Interaction>(
            bridge,
            invocation_id,
            host_contract::OP_READ.as_str(),
            request,
        )
        .map(|interaction| describe(&interaction));
    }
    let request = json_value(host_contract::client::WithdrawRequest { id })?;
    let Withdrawal {
        interaction,
        withdrawn,
    } = ask(
        bridge,
        invocation_id,
        host_contract::OP_WITHDRAW.as_str(),
        request,
    )?;
    Ok(if withdrawn {
        format!(
            "Question {} is withdrawn; its form is closed.",
            interaction.id
        )
    } else {
        format!(
            "Question {} already had an outcome, so there was nothing to withdraw.\n{}",
            interaction.id,
            describe(&interaction)
        )
    })
}

fn describe(interaction: &Interaction) -> String {
    let outcome = interaction
        .report
        .as_deref()
        .unwrap_or("Still open; nobody has answered it yet.");
    format!(
        "id: {}\nasked: {}\n{outcome}",
        interaction.id, interaction.title
    )
}

fn describe_open(interactions: &[Interaction]) -> String {
    if interactions.is_empty() {
        return "No question is open.".to_owned();
    }
    interactions
        .iter()
        .map(|interaction| format!("id: {}\nasked: {}", interaction.id, interaction.title))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn json_value(value: impl serde::Serialize) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

fn ask<T: serde::de::DeserializeOwned>(
    bridge: &ServiceBridge,
    invocation_id: &str,
    operation: &str,
    payload: Value,
) -> Result<T, String> {
    match call(bridge, invocation_id, operation, payload)? {
        ToolInvocationServiceResolution::Responded { payload } => serde_json::from_value(payload)
            .map_err(|error| format!("unexpected answer from the host: {error}")),
        ToolInvocationServiceResolution::Failed { message, .. } => Err(message),
        ToolInvocationServiceResolution::Unsupported => {
            Err("this host keeps no questions open in the background".to_owned())
        }
        ToolInvocationServiceResolution::Cancelled => Err("the call was cancelled".to_owned()),
    }
}

fn call(
    bridge: &ServiceBridge,
    invocation_id: &str,
    operation: &str,
    payload: Value,
) -> Result<ToolInvocationServiceResolution, String> {
    let request = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
        invocation_id: invocation_id.to_owned(),
        request_id: format!("background-interaction-{operation}"),
        route_id: None,
        interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
        operation: operation.to_owned(),
        payload,
    });
    match bridge.request(&request) {
        Ok(ServiceBridgeResponse::Service(resolution)) => Ok(resolution),
        Ok(_) => Err("the host returned an unexpected response".to_owned()),
        Err(error) => Err(format!("the host could not be reached: {error}")),
    }
}

#[cfg(test)]
#[path = "question_background_tests.rs"]
mod tests;
