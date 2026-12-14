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
    /// Returns the runtime's busy, cancellation, invalid-configuration, or
    /// unavailable-capability failure. IPC implementations may also fail local
    /// connection, ownership, framing, or compatibility checks. Failure does not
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
        Error::Invalid(_) => (
            "invalid_configuration",
            "Vox local configuration is invalid",
        ),
        Error::Unsupported(_) => ("unsupported", "Vox local capability is unavailable"),
        Error::Io(_) | Error::Backend(_) => (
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
    }
}

fn status(control: Option<&dyn LocalControl>) -> Result<StatusResponse, Failure> {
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
        // Even a nominally safe runtime diagnostic is normalized at this boundary.
        bcode_vox::contracts::Status::Failed { .. } => Status::Failed {
            message: "Vox local operation failed".into(),
        },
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

/// Dispatch on a host-selected local binding, never on a request-provided locality flag.
///
/// Passing None is mandatory for daemon-side invocations. Requests that are not
/// the generated clients' frames, oversized input and unknown operations fail
/// closed.
#[must_use]
pub fn dispatch(
    request: &ServiceRequest,
    control: Option<&mut dyn LocalControl>,
) -> ServiceResponse {
    use contract::{vox_actions, vox_status};
    if request.payload.len() > MAX_REQUEST_BYTES {
        return ServiceResponse::error("request_too_large", "Vox request exceeds input limit");
    }
    if request.interface_id == bcode_command::COMMAND_INTERFACE_ID {
        return command(request, control);
    }
    if request.interface_id == vox_actions::INTERFACE_ID.as_str() {
        type Endpoint = vox_actions::client::ActionEndpoint;
        return match decode_endpoint_request::<Endpoint>(request) {
            Ok(request) => endpoint_response::<Endpoint>(
                &action(request.action, control)
                    .map(|()| ActionResponse { accepted: true })
                    .map_err(|(code, message)| vox_actions::VoxFailure {
                        code: code.into(),
                        message: message.into(),
                    }),
            ),
            Err(response) => response,
        };
    }
    if request.interface_id == vox_status::INTERFACE_ID.as_str() {
        type Endpoint = vox_status::client::StatusEndpoint;
        return match decode_endpoint_request::<Endpoint>(request) {
            Ok(()) => endpoint_response::<Endpoint>(&status(control.as_deref()).map_err(
                |(code, message)| vox_status::VoxFailure {
                    code: code.into(),
                    message: message.into(),
                },
            )),
            Err(response) => response,
        };
    }
    ServiceResponse::error("unsupported_interface", "Unsupported Vox interface")
}

fn command(request: &ServiceRequest, control: Option<&mut dyn LocalControl>) -> ServiceResponse {
    if request.operation != bcode_command::OP_INVOKE_COMMAND {
        return ServiceResponse::error(
            "unsupported_operation",
            "Unsupported Vox command operation",
        );
    }
    let Ok(value) = request.payload_json::<InvokeCommandRequest>() else {
        return ServiceResponse::error("invalid_request", "Invalid Vox command request");
    };
    if !value.args.is_empty() {
        return ServiceResponse::error("invalid_arguments", "Vox commands do not accept arguments");
    }
    let selected = match value.command_id.as_str() {
        "vox.start" => Some(Action::Start),
        "vox.stop" => Some(Action::Stop),
        "vox.toggle" => Some(Action::Toggle),
        "vox.cancel" => Some(Action::Cancel),
        "vox.status" => None,
        _ => return ServiceResponse::error("unknown_command", "Unknown Vox command"),
    };
    let message = if let Some(selected) = selected {
        if let Err((code, message)) = action(selected, control) {
            return ServiceResponse::error(code, message);
        }
        "Vox action accepted; completion is reported by local status".to_owned()
    } else {
        match status(control.as_deref()) {
            Err((code, message)) => return ServiceResponse::error(code, message),
            Ok(value) => match value.status {
                None => "Vox unavailable: no client-local frontend".into(),
                Some(Status::Idle) => "Vox idle".into(),
                Some(Status::Recording { .. }) => "Vox recording".into(),
                Some(Status::Transcribing { .. }) => "Vox transcribing".into(),
                Some(Status::Delivering { .. }) => "Vox delivering".into(),
                Some(Status::Failed { .. }) => "Vox local operation failed".into(),
            },
        }
    };
    ServiceResponse::json(&InvokeCommandResponse {
        success: true,
        message: Some(message),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: Vec::new(),
    })
    .unwrap_or_else(|_| ServiceResponse::error("encode_failed", "Vox response unavailable"))
}
