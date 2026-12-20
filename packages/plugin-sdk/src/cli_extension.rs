//! A frontend component's command line as component extensions: `cli-describe/v1`,
//! `cli-classify/v1` and `cli-invoke/v1`, declared in `bpdl/cli-extension.bpdl`.
//!
//! Each contract is one operation, and its extension contract id is its interface id
//! ([`DESCRIBE`], [`CLASSIFY`], [`INVOKE`]); an extension call carries the operation's
//! checked request frame and answers with its response frame. Command output crosses as
//! standard base64, keeping the codec's compressed byte-buffer adapter out of the SDK's
//! dependency graph. The command line domain
//! types (`bcode_command::cli`) stay hand-written: the author's parser and validation own
//! them, and the conversions here cross them to the contract records.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bcode_command::cli::{
    CliArgvRequest, CliClassification, CliDescriptor, CliHostAction, CliOutcome,
    descriptor::{CliArgumentAction, CliArgumentDescriptor},
};
use bmux_plugin_sdk::TypedServiceEndpoint;

/// The command line contracts generated from `bpdl/cli-extension.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/cli_extension.rs"));
}

/// Interface identity, operation and endpoint of `cli-classify/v1`.
pub use bpdl::cli_classify as classify_contract;
/// Interface identity, operation and endpoint of `cli-describe/v1`.
pub use bpdl::cli_describe as describe_contract;
/// Interface identity, operation and endpoint of `cli-invoke/v1`.
pub use bpdl::cli_invoke as invoke_contract;

/// Extension contract id of the inert grammar query.
pub const DESCRIBE: &str = describe_contract::INTERFACE_ID_STR;
/// Extension contract id of side-effect-free classification.
pub const CLASSIFY: &str = classify_contract::INTERFACE_ID_STR;
/// Extension contract id of the exactly-once structured invocation.
pub const INVOKE: &str = invoke_contract::INTERFACE_ID_STR;

/// Whether `contract` is one of the command line extension contracts.
#[must_use]
pub fn is_cli_contract(contract: &str) -> bool {
    [DESCRIBE, CLASSIFY, INVOKE].contains(&contract)
}

/// An extension request frame carrying `request` for `E`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn request_frame<E: TypedServiceEndpoint>(
    request: &E::Request,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<E>(request)
}

/// Read an extension request frame for `E`.
///
/// # Errors
///
/// Returns an error when `payload` is not `E`'s request frame.
pub fn decode_request_frame<E: TypedServiceEndpoint>(
    payload: &[u8],
) -> bmux_plugin_sdk::Result<E::Request>
where
    E::Request: serde::de::DeserializeOwned,
{
    crate::decode_endpoint_request_payload::<E>(payload)
}

/// An extension response frame carrying `response` for `E`.
///
/// # Errors
///
/// Returns an error when the response cannot be encoded.
pub fn response_frame<E: TypedServiceEndpoint>(
    response: &E::Response,
) -> bmux_plugin_sdk::Result<Vec<u8>>
where
    E::Response: serde::Serialize,
{
    bmux_plugin_sdk::encode_service_message(response)
        .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
}

/// Read an extension response frame for `E`.
///
/// # Errors
///
/// Returns an error when `payload` is not a response frame carrying `E`'s response.
pub fn decode_response_frame<E: TypedServiceEndpoint>(
    payload: &[u8],
) -> bmux_plugin_sdk::Result<E::Response> {
    crate::decode_endpoint_response_payload::<E>(payload)
}

fn wire_count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn count(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl From<CliArgumentAction> for describe_contract::ArgumentAction {
    fn from(action: CliArgumentAction) -> Self {
        match action {
            CliArgumentAction::Set => Self::Set,
            CliArgumentAction::Append => Self::Append,
            CliArgumentAction::SetTrue => Self::SetTrue,
            CliArgumentAction::SetFalse => Self::SetFalse,
            CliArgumentAction::Count => Self::Count,
        }
    }
}

impl From<describe_contract::ArgumentAction> for CliArgumentAction {
    fn from(action: describe_contract::ArgumentAction) -> Self {
        match action {
            describe_contract::ArgumentAction::Set => Self::Set,
            describe_contract::ArgumentAction::Append => Self::Append,
            describe_contract::ArgumentAction::SetTrue => Self::SetTrue,
            describe_contract::ArgumentAction::SetFalse => Self::SetFalse,
            describe_contract::ArgumentAction::Count => Self::Count,
        }
    }
}

impl From<CliArgumentDescriptor> for describe_contract::ArgumentDescriptor {
    fn from(argument: CliArgumentDescriptor) -> Self {
        Self {
            id: argument.id,
            long: argument.long,
            short: argument.short,
            aliases: argument.aliases,
            visible_aliases: argument.visible_aliases,
            short_aliases: argument.short_aliases,
            visible_short_aliases: argument.visible_short_aliases,
            index: argument.index.map(wire_count),
            required: argument.required,
            global: argument.global,
            hidden: argument.hidden,
            help: argument.help,
            long_help: argument.long_help,
            help_heading: argument.help_heading,
            value_names: argument.value_names,
            action: argument.action.into(),
            min_values: wire_count(argument.min_values),
            max_values: argument.max_values.map(wire_count),
            possible_values: argument.possible_values,
            default_values: argument.default_values,
            default_missing_values: argument.default_missing_values,
            value_delimiter: argument.value_delimiter,
            value_terminator: argument.value_terminator,
            trailing_var_arg: argument.trailing_var_arg,
            last: argument.last,
            allow_hyphen_values: argument.allow_hyphen_values,
            require_equals: argument.require_equals,
            value_hint: argument.value_hint,
        }
    }
}

impl From<describe_contract::ArgumentDescriptor> for CliArgumentDescriptor {
    fn from(argument: describe_contract::ArgumentDescriptor) -> Self {
        Self {
            id: argument.id,
            long: argument.long,
            short: argument.short,
            aliases: argument.aliases,
            visible_aliases: argument.visible_aliases,
            short_aliases: argument.short_aliases,
            visible_short_aliases: argument.visible_short_aliases,
            index: argument.index.map(count),
            required: argument.required,
            global: argument.global,
            hidden: argument.hidden,
            help: argument.help,
            long_help: argument.long_help,
            help_heading: argument.help_heading,
            value_names: argument.value_names,
            action: argument.action.into(),
            min_values: count(argument.min_values),
            max_values: argument.max_values.map(count),
            possible_values: argument.possible_values,
            default_values: argument.default_values,
            default_missing_values: argument.default_missing_values,
            value_delimiter: argument.value_delimiter,
            value_terminator: argument.value_terminator,
            trailing_var_arg: argument.trailing_var_arg,
            last: argument.last,
            allow_hyphen_values: argument.allow_hyphen_values,
            require_equals: argument.require_equals,
            value_hint: argument.value_hint,
        }
    }
}

impl From<CliDescriptor> for describe_contract::CommandDescriptor {
    fn from(descriptor: CliDescriptor) -> Self {
        Self {
            name: descriptor.name,
            aliases: descriptor.aliases,
            visible_aliases: descriptor.visible_aliases,
            about: descriptor.about,
            long_about: descriptor.long_about,
            hidden: descriptor.hidden,
            subcommand_required: descriptor.subcommand_required,
            arg_required_else_help: descriptor.arg_required_else_help,
            subcommand_negates_reqs: descriptor.subcommand_negates_reqs,
            args_conflicts_with_subcommands: descriptor.args_conflicts_with_subcommands,
            args_override_self: descriptor.args_override_self,
            external_subcommands: descriptor.external_subcommands,
            arguments: descriptor.arguments.into_iter().map(Into::into).collect(),
            subcommands: descriptor.subcommands.into_iter().map(Into::into).collect(),
            help: descriptor.help,
            long_help: descriptor.long_help,
        }
    }
}

impl From<describe_contract::CommandDescriptor> for CliDescriptor {
    fn from(descriptor: describe_contract::CommandDescriptor) -> Self {
        Self {
            name: descriptor.name,
            aliases: descriptor.aliases,
            visible_aliases: descriptor.visible_aliases,
            about: descriptor.about,
            long_about: descriptor.long_about,
            hidden: descriptor.hidden,
            subcommand_required: descriptor.subcommand_required,
            arg_required_else_help: descriptor.arg_required_else_help,
            subcommand_negates_reqs: descriptor.subcommand_negates_reqs,
            args_conflicts_with_subcommands: descriptor.args_conflicts_with_subcommands,
            args_override_self: descriptor.args_override_self,
            external_subcommands: descriptor.external_subcommands,
            arguments: descriptor.arguments.into_iter().map(Into::into).collect(),
            subcommands: descriptor.subcommands.into_iter().map(Into::into).collect(),
            help: descriptor.help,
            long_help: descriptor.long_help,
        }
    }
}

impl From<CliArgvRequest> for classify_contract::ArgvRequest {
    fn from(request: CliArgvRequest) -> Self {
        Self {
            arguments: request.arguments,
        }
    }
}

impl From<classify_contract::ArgvRequest> for CliArgvRequest {
    fn from(request: classify_contract::ArgvRequest) -> Self {
        Self {
            arguments: request.arguments,
        }
    }
}

impl From<CliClassification> for classify_contract::Classification {
    fn from(classification: CliClassification) -> Self {
        Self {
            requires_daemon: classification.requires_daemon,
        }
    }
}

impl From<classify_contract::Classification> for CliClassification {
    fn from(classification: classify_contract::Classification) -> Self {
        Self {
            requires_daemon: classification.requires_daemon,
        }
    }
}

impl From<CliHostAction> for invoke_contract::HostAction {
    fn from(action: CliHostAction) -> Self {
        match action {
            CliHostAction::OpenTuiSurface {
                surface_kind,
                repo_path,
                options,
            } => Self::OpenTuiSurface {
                surface_kind,
                repo_path: repo_path.map(|path| path.to_string_lossy().into_owned()),
                options,
            },
            CliHostAction::AttachSession { session_id } => Self::AttachSession {
                session_id: session_id.into(),
            },
        }
    }
}

impl From<invoke_contract::HostAction> for CliHostAction {
    fn from(action: invoke_contract::HostAction) -> Self {
        match action {
            invoke_contract::HostAction::OpenTuiSurface {
                surface_kind,
                repo_path,
                options,
            } => Self::OpenTuiSurface {
                surface_kind,
                repo_path: repo_path.map(Into::into),
                options,
            },
            invoke_contract::HostAction::AttachSession { session_id } => Self::AttachSession {
                session_id: session_id.into(),
            },
        }
    }
}

impl From<CliOutcome> for invoke_contract::Outcome {
    fn from(outcome: CliOutcome) -> Self {
        Self {
            exit_code: outcome.exit_code,
            stdout_base64: BASE64.encode(outcome.stdout),
            stderr_base64: BASE64.encode(outcome.stderr),
            host_action: outcome.host_action.map(Into::into),
        }
    }
}

impl TryFrom<invoke_contract::Outcome> for CliOutcome {
    type Error = base64::DecodeError;

    fn try_from(outcome: invoke_contract::Outcome) -> Result<Self, Self::Error> {
        Ok(Self {
            exit_code: outcome.exit_code,
            stdout: BASE64.decode(outcome.stdout_base64)?,
            stderr: BASE64.decode(outcome.stderr_base64)?,
            host_action: outcome.host_action.map(Into::into),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_classification_and_outcomes_cross_their_frames() {
        let command = clap::Command::new("example").alias("ex").subcommand(
            clap::Command::new("inspect")
                .arg(clap::Arg::new("value").required(true).index(1))
                .arg(
                    clap::Arg::new("count")
                        .long("count")
                        .short('c')
                        .num_args(0..=3),
                ),
        );
        let descriptor = CliDescriptor::extract(command).unwrap();
        let frame = response_frame::<describe_contract::client::DescribeEndpoint>(&Some(
            descriptor.clone().into(),
        ))
        .unwrap();
        let decoded = decode_response_frame::<describe_contract::client::DescribeEndpoint>(&frame)
            .unwrap()
            .map(CliDescriptor::from);
        assert_eq!(decoded, Some(descriptor));
        let argv = CliArgvRequest {
            arguments: vec!["inspect".into(), "--".into(), "-x".into()],
        };
        let frame = request_frame::<invoke_contract::client::InvokeEndpoint>(
            &invoke_contract::client::InvokeRequest {
                request: argv.clone().into(),
            },
        )
        .unwrap();
        let call = decode_request_frame::<invoke_contract::client::InvokeEndpoint>(&frame).unwrap();
        assert_eq!(CliArgvRequest::from(call.request), argv);
        assert!(
            decode_request_frame::<classify_contract::client::ClassifyEndpoint>(&frame).is_err()
        );
        let outcome = CliOutcome {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            host_action: Some(CliHostAction::AttachSession {
                session_id: bcode_session_models::SessionId::new(),
            }),
        };
        let frame =
            response_frame::<invoke_contract::client::InvokeEndpoint>(&outcome.clone().into())
                .unwrap();
        assert_eq!(
            CliOutcome::try_from(
                decode_response_frame::<invoke_contract::client::InvokeEndpoint>(&frame).unwrap()
            )
            .unwrap(),
            outcome
        );
    }
}
