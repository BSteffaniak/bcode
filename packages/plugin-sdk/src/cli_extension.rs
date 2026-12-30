//! A frontend component's command lines as component extensions: `cli-classify/v2` and
//! `cli-invoke/v2`, declared in `bpdl/cli-extension.bpdl`.
//!
//! Each contract is one operation, and its extension contract id is its interface id
//! ([`CLASSIFY`], [`INVOKE`]); an extension call carries the operation's checked request frame and
//! answers with its response frame.
//!
//! The library runs in the terminal's process, so its command reads and writes the process's own
//! standard streams and terminal: no output crosses the contract, only how the command ended and
//! what the program shall do next. What the program set for its whole process does cross
//! ([`crate::process_state`]), because the library has its own copy of every static.
//!
//! [`library`] is the library's side.

pub(crate) mod library;
#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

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

/// Interface identity, operation and endpoint of `cli-classify/v2`.
pub use bpdl::cli_classify as classify_contract;
/// Interface identity, operation and endpoint of `cli-invoke/v2`.
pub use bpdl::cli_invoke as invoke_contract;
/// Interface identity, operation and endpoint of `process-state/v1`.
pub use bpdl::process_state as state_contract;

use classify_contract::{GlobalOption, OsText};

/// Extension contract id of side-effect-free classification.
pub const CLASSIFY: &str = classify_contract::INTERFACE_ID_STR;
/// Extension contract id of the exactly-once invocation.
pub const INVOKE: &str = invoke_contract::INTERFACE_ID_STR;
/// Version of the two.
pub const VERSION: u32 = 2;

/// Whether `contract` is one of the command line extension contracts.
#[must_use]
pub fn is_cli_contract(contract: &str) -> bool {
    [CLASSIFY, INVOKE].contains(&contract)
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

impl From<&OsStr> for OsText {
    fn from(value: &OsStr) -> Self {
        let units = || {
            #[cfg(windows)]
            return std::os::windows::ffi::OsStrExt::encode_wide(value).collect();
            #[cfg(not(windows))]
            return std::os::unix::ffi::OsStrExt::as_bytes(value)
                .iter()
                .map(|byte| u16::from(*byte))
                .collect();
        };
        value.to_str().map_or_else(
            || Self {
                text: None,
                units: units(),
            },
            |text| Self {
                text: Some(text.to_owned()),
                units: Vec::new(),
            },
        )
    }
}

impl From<OsText> for OsString {
    fn from(value: OsText) -> Self {
        if let Some(text) = value.text {
            return text.into();
        }
        #[cfg(windows)]
        return std::os::windows::ffi::OsStringExt::from_wide(&value.units);
        #[cfg(not(windows))]
        return std::os::unix::ffi::OsStringExt::from_vec(
            value
                .units
                .into_iter()
                .map(|unit| u8::try_from(unit).unwrap_or(b'?'))
                .collect(),
        );
    }
}

pub(crate) fn path_text(path: &Path) -> OsText {
    path.as_os_str().into()
}

pub(crate) fn path(text: OsText) -> PathBuf {
    OsString::from(text).into()
}

/// The options of `root` that may also follow a plugin's command, for its library.
#[must_use]
pub fn global_options(root: &clap::Command) -> Vec<GlobalOption> {
    let text = |value: Option<&clap::builder::StyledStr>| value.map(ToString::to_string);
    let owned = |names: Option<Vec<&str>>| {
        let names = names.unwrap_or_default().into_iter();
        names.map(str::to_owned).collect::<Vec<_>>()
    };
    root.get_arguments()
        .filter(|argument| argument.is_global_set())
        .filter_map(|argument| {
            Some(GlobalOption {
                id: argument.get_id().to_string(),
                long: argument.get_long()?.to_owned(),
                short: argument.get_short(),
                aliases: owned(argument.get_all_aliases()),
                visible_aliases: owned(argument.get_visible_aliases()),
                help: text(argument.get_help()),
                long_help: text(argument.get_long_help()),
                help_heading: argument.get_help_heading().map(str::to_owned),
                takes_value: argument.get_action().takes_values(),
                value_names: argument
                    .get_value_names()
                    .unwrap_or_default()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                values: argument
                    .get_possible_values()
                    .into_iter()
                    .filter(|_| argument.get_action().takes_values())
                    .map(|value| value.get_name().to_owned())
                    .collect(),
                conflicts: root
                    .get_arg_conflicts_with(argument)
                    .into_iter()
                    .filter(|other| other.is_global_set())
                    .map(|other| other.get_id().to_string())
                    .collect(),
                hidden: argument.is_hide_set(),
                display_order: u32::try_from(argument.get_display_order()).unwrap_or(u32::MAX),
            })
        })
        .collect()
}

impl From<crate::StaticCliExecution> for invoke_contract::Execution {
    fn from(execution: crate::StaticCliExecution) -> Self {
        Self {
            permission_mode: if execution.bypasses_permissions() {
                invoke_contract::PermissionMode::Bypass
            } else {
                invoke_contract::PermissionMode::Enforce
            },
            tool_policy: if execution.disables_tools() {
                invoke_contract::ToolPolicy::Disabled
            } else {
                invoke_contract::ToolPolicy::Enabled
            },
        }
    }
}

impl From<invoke_contract::Execution> for crate::StaticCliExecution {
    fn from(execution: invoke_contract::Execution) -> Self {
        use bcode_session_models::{TurnPermissionMode, TurnToolPolicy};
        Self {
            permission_mode: match execution.permission_mode {
                invoke_contract::PermissionMode::Enforce => TurnPermissionMode::Enforce,
                invoke_contract::PermissionMode::Bypass => TurnPermissionMode::Bypass,
            },
            tool_policy: match execution.tool_policy {
                invoke_contract::ToolPolicy::Enabled => TurnToolPolicy::Enabled,
                invoke_contract::ToolPolicy::Disabled => TurnToolPolicy::Disabled,
            },
        }
    }
}

impl From<crate::StaticCliHostAction> for invoke_contract::HostAction {
    fn from(action: crate::StaticCliHostAction) -> Self {
        use crate::StaticCliHostAction as Action;
        match action {
            Action::OpenTuiSurface {
                surface_kind,
                repo_path,
                options,
            } => Self::OpenTuiSurface {
                surface_kind,
                repo_path: repo_path.as_deref().map(path_text),
                options,
            },
            Action::AttachSession { session_id } => Self::AttachSession {
                session_id: session_id.into(),
            },
            Action::OpenSessionTui { session_id } => Self::OpenSessionTui {
                session_id: session_id.into(),
            },
        }
    }
}

impl From<invoke_contract::HostAction> for crate::StaticCliHostAction {
    fn from(action: invoke_contract::HostAction) -> Self {
        use invoke_contract::HostAction as Action;
        match action {
            Action::OpenTuiSurface {
                surface_kind,
                repo_path,
                options,
            } => Self::OpenTuiSurface {
                surface_kind,
                repo_path: repo_path.map(path),
                options,
            },
            Action::AttachSession { session_id } => Self::AttachSession {
                session_id: session_id.into(),
            },
            Action::OpenSessionTui { session_id } => Self::OpenSessionTui {
                session_id: session_id.into(),
            },
        }
    }
}
