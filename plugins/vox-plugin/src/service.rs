//! Versioned control service. No audio or final text crosses this service.
//!
//! The contract is declared in `bpdl/vox-control.bpdl`: `vox-actions/v1` accepts
//! actions and `vox-status/v1` reads redacted status. Requests and responses are
//! the generated clients' checked frames.

use bcode_command::{InvokeCommandRequest, InvokeCommandResponse};
use bcode_plugin_sdk::{
    ServiceRequest, ServiceResponse, decode_endpoint_request, endpoint_response,
};
use bcode_vox::contracts::Error;

/// The vox-control contract generated from `bpdl/vox-control.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod contract {
    include!(concat!(env!("OUT_DIR"), "/vox_control.rs"));
}

pub use contract::vox_actions::{Action, ActionResponse};
pub use contract::vox_status::{Status, StatusResponse};

/// Upper bound on command/control input bytes.
pub const MAX_REQUEST_BYTES: usize = 4096;

/// Minimal domain service consumed by the local frontend.
///
/// Implementations enqueue actions on the existing Vox worker; they must not
/// perform capture or recognition inline on the frontend's event loop.
pub trait LocalControl {
    /// Accept an action without automatically retrying delivery.
    ///
    /// # Errors
    /// Returns the runtime's busy, cancellation, invalid-configuration,
    /// unavailable-capability, or backend/IO failure (such as an unavailable
    /// worker). IPC implementations may also fail local connection, ownership,
    /// framing, or compatibility checks. Failure does not
    /// prove that a transported action was unexecuted; never retry automatically.
    fn action(&mut self, action: bcode_vox::contracts::Action) -> bcode_vox::Result<()>;
    /// Read the current runtime snapshot without recording or transcribing.
    ///
    /// # Errors
    /// Returns a runtime availability failure or an IPC connection, ownership,
    /// framing, or compatibility error. Reading status never starts capture.
    fn status(&self) -> bcode_vox::Result<bcode_vox::contracts::Status>;
}

/// A normalized, secret-safe failure: `(code, message)`.
pub type Failure = (&'static str, &'static str);

const UNAVAILABLE: Failure = (
    "local_frontend_required",
    "Vox requires an enabled client-local frontend; daemon microphone capture is disabled",
);

const fn runtime_failure(error: &Error) -> Failure {
    match error {
        Error::Busy => ("busy", "Vox is busy"),
        Error::Cancelled => ("cancelled", "Vox operation cancelled"),
        Error::Configuration(_) => (
            "invalid_configuration",
            "Vox local configuration is invalid",
        ),
        Error::Connection(_) => (
            "service_connection_failed",
            "The local Vox service or its runtime directory is unsafe, or it answered wrongly",
        ),
        Error::NothingToRetry => ("nothing_to_retry", "Vox has no text to retry"),
        Error::Invalid(_) => ("invalid_input", "Vox refused invalid input"),
        Error::Unsupported(_) => ("unsupported", "Vox local capability is unavailable"),
        Error::Partial(_) | Error::Io(_) | Error::Backend(_) => (
            "local_runtime_failed",
            "Vox local runtime failed; delivery may be partial, do not retry automatically",
        ),
    }
}

const fn runtime_action(action: Action) -> bcode_vox::contracts::Action {
    match action {
        Action::Start => bcode_vox::contracts::Action::Start,
        Action::Stop => bcode_vox::contracts::Action::Stop,
        Action::Toggle => bcode_vox::contracts::Action::Toggle,
        Action::Cancel => bcode_vox::contracts::Action::Cancel,
        Action::Retry => bcode_vox::contracts::Action::Retry,
    }
}

/// Read the status of the bound local runtime.
///
/// # Errors
/// Returns the runtime's normalized `(code, message)` failure.
pub fn status(control: Option<&dyn LocalControl>) -> Result<StatusResponse, Failure> {
    let Some(control) = control else {
        return Ok(StatusResponse {
            local_frontend: false,
            status: None,
        });
    };
    let status = match control.status().map_err(|error| runtime_failure(&error))? {
        bcode_vox::contracts::Status::Idle => Status::Idle,
        bcode_vox::contracts::Status::Recording { operation } => Status::Recording { operation },
        bcode_vox::contracts::Status::Transcribing { operation } => {
            Status::Transcribing { operation }
        }
        bcode_vox::contracts::Status::Delivering { operation } => Status::Delivering { operation },
        // The runtime writes these for users: no audio, transcripts or credentials.
        bcode_vox::contracts::Status::Failed { message } => Status::Failed { message },
    };
    Ok(StatusResponse {
        local_frontend: true,
        status: Some(status),
    })
}

/// Accept one action on the bound local runtime.
///
/// # Errors
/// Returns the normalized `(code, message)` failure: no bound frontend, or the
/// runtime's refusal or failure.
pub fn action(action: Action, control: Option<&mut dyn LocalControl>) -> Result<(), Failure> {
    let control = control.ok_or(UNAVAILABLE)?;
    control
        .action(runtime_action(action))
        .map_err(|error| runtime_failure(&error))
}

const REQUEST_TOO_LARGE: Failure = ("request_too_large", "Vox request exceeds input limit");

/// Dispatch a generated client's frame on the frontend's own local runtime.
///
/// Requests that are not the generated clients' frames, oversized input and
/// unknown operations fail closed.
#[must_use]
pub fn dispatch(request: &ServiceRequest, control: &mut dyn LocalControl) -> ServiceResponse {
    use contract::{vox_actions, vox_status};
    if request.payload.len() > MAX_REQUEST_BYTES {
        return ServiceResponse::error(REQUEST_TOO_LARGE.0, REQUEST_TOO_LARGE.1);
    }
    if request.interface_id == bcode_command::contract::INTERFACE_ID_STR {
        type Endpoint = bcode_command::contract::client::InvokeEndpoint;
        return match decode_endpoint_request::<Endpoint>(request) {
            Ok(call) => match command(&call.request, Some(control)) {
                Ok(response) => endpoint_response::<Endpoint>(&response),
                Err((code, message)) => ServiceResponse::error(code, message),
            },
            Err(response) => response,
        };
    }
    if request.interface_id == vox_actions::INTERFACE_ID_STR {
        type Endpoint = vox_actions::client::ActionEndpoint;
        return match decode_endpoint_request::<Endpoint>(request) {
            Ok(request) => {
                endpoint_response::<Endpoint>(&accept_action(request.action, Some(control)))
            }
            Err(response) => response,
        };
    }
    if request.interface_id == vox_status::INTERFACE_ID_STR {
        type Endpoint = vox_status::client::StatusEndpoint;
        return match decode_endpoint_request::<Endpoint>(request) {
            Ok(()) => endpoint_response::<Endpoint>(&read_status(Some(control))),
            Err(response) => response,
        };
    }
    ServiceResponse::error("unsupported_interface", "Unsupported Vox interface")
}

/// Answer `vox-actions/v1` `action`: without a bound local runtime every action is refused.
///
/// # Errors
/// Returns the contract's failure for a refused or failed action.
pub fn accept_action(
    requested: Action,
    control: Option<&mut dyn LocalControl>,
) -> Result<ActionResponse, contract::vox_actions::VoxFailure> {
    action(requested, control)
        .map(|()| ActionResponse { accepted: true })
        .map_err(|(code, message)| contract::vox_actions::VoxFailure {
            code: code.into(),
            message: message.into(),
        })
}

/// Answer `vox-status/v1` `status`.
///
/// # Errors
/// Returns the contract's failure when the bound runtime cannot be read.
pub fn read_status(
    control: Option<&dyn LocalControl>,
) -> Result<StatusResponse, contract::vox_status::VoxFailure> {
    status(control).map_err(|(code, message)| contract::vox_status::VoxFailure {
        code: code.into(),
        message: message.into(),
    })
}

/// Run one Vox command on a host-selected local binding, never on a request-provided
/// locality flag. Passing None is mandatory for daemon-side invocations.
///
/// # Errors
/// Returns the normalized `(code, message)` failure: arguments, an unknown
/// command, no bound frontend for an action (`vox.status` still succeeds), or
/// the runtime's refusal or failure.
pub fn command(
    request: &InvokeCommandRequest,
    control: Option<&mut dyn LocalControl>,
) -> Result<InvokeCommandResponse, Failure> {
    if !request.args.is_empty() {
        return Err(("invalid_arguments", "Vox commands do not accept arguments"));
    }
    let selected = match request.command_id.as_str() {
        "vox.start" => Some(Action::Start),
        "vox.stop" => Some(Action::Stop),
        "vox.toggle" => Some(Action::Toggle),
        "vox.cancel" => Some(Action::Cancel),
        "vox.status" => None,
        _ => return Err(("unknown_command", "Unknown Vox command")),
    };
    let message = if let Some(selected) = selected {
        action(selected, control)?;
        "Vox action accepted; completion is reported by local status".to_owned()
    } else {
        match status(control.as_deref())?.status {
            None => "Vox unavailable: no client-local frontend".to_owned(),
            Some(Status::Idle) => "Vox idle".to_owned(),
            Some(Status::Recording { .. }) => "Vox recording".to_owned(),
            Some(Status::Transcribing { .. }) => "Vox transcribing".to_owned(),
            Some(Status::Delivering { .. }) => "Vox delivering".to_owned(),
            Some(Status::Failed { message }) => format!("Vox failed: {message}"),
        }
    };
    Ok(InvokeCommandResponse {
        success: true,
        message: Some(message),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: Vec::new(),
    })
}

/// Refuse a command request larger than a frame may be.
///
/// # Errors
/// Returns the `request_too_large` failure when the encoded frame exceeds
/// [`MAX_REQUEST_BYTES`] or the request cannot be encoded.
pub fn check_command_size(request: &InvokeCommandRequest) -> Result<(), Failure> {
    match bcode_plugin_sdk::command_service::invoke_payload(request.clone()) {
        Ok(frame) if frame.len() <= MAX_REQUEST_BYTES => Ok(()),
        _ => Err(REQUEST_TOO_LARGE),
    }
}
