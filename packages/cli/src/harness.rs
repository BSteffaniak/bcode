//! CLI application adapter. Native programs and credentials are never command-line arguments.
mod configured;
pub mod sign_ins;

use crate::CliError;
use bcode_plugin_sdk::TypedServiceEndpoint;
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, ManagedSessionCall, contract::client as endpoint,
};
use clap::Subcommand;
use std::{fs::File, io::Read as _, path::PathBuf};

/// Managed external-session commands. All output is renderer-neutral JSON.
#[derive(Debug, Subcommand)]
pub enum HarnessCommand {
    /// List configured enabled instances; discovery does not prove authentication readiness.
    #[command(alias = "catalog")]
    List,
    /// Show the sign-ins of an agent, subscriptions and API credit, and set which one is used and
    /// what follows when one is at its limit.
    SignIns {
        #[command(flatten)]
        options: Box<sign_ins::SignInsOptions>,
    },
    /// Open an explicitly selected configured instance; prepared transport is not confirmation.
    Open {
        #[command(flatten)]
        options: configured::OpenOptions,
    },
    /// Explicitly resume one gracefully released existing managed native session.
    /// Never resends previous input or adopts the latest unrelated native conversation.
    Recover {
        session_id: bcode_session_models::SessionId,
        #[arg(long)]
        instance: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        generation: u64,
        /// Fresh retained recovery identity; repeat only to inspect, never to force replay.
        #[arg(long)]
        recovery_id: String,
    },
    /// Discover exact execution models through caller-bound managed application admission.
    Models {
        #[arg(long)]
        request: PathBuf,
    },
    /// Create a session for an exact discovered model/route/account selection without fallback.
    StartSelected {
        #[arg(long)]
        request: PathBuf,
    },
    /// Create/open native transport. Prepared is not native creation success; retain its
    /// exact target for first submission and wait for `BindingConfirmed` observations.
    Start {
        #[arg(long)]
        request: PathBuf,
    },
    /// Inspect a managed session through its canonical binding.
    #[command(alias = "inspect")]
    Status {
        #[arg(long)]
        request: PathBuf,
    },
    /// Submit next-turn input or explicit capability-gated steering; never guesses placement.
    #[command(alias = "followup")]
    Send {
        #[arg(long)]
        request: PathBuf,
    },
    /// Answer one exact question/approval/assistance interaction.
    Respond {
        #[arg(long)]
        request: PathBuf,
    },
    /// Request interruption. Acknowledgement does not prove settlement.
    #[command(alias = "interrupt")]
    Cancel {
        #[arg(long)]
        request: PathBuf,
    },
    /// Change one mid-session native setting (model or permission mode). Acknowledgement does
    /// not prove native effect; an ambiguous outcome is never replayed.
    Configure {
        #[arg(long)]
        request: PathBuf,
    },
    /// Read a bounded live observation page.
    Observe {
        #[arg(long)]
        request: PathBuf,
    },
    /// Reconcile retained IDs after lost acknowledgement without repeating a mutation.
    Reconcile {
        #[arg(long)]
        request: PathBuf,
    },
    /// Close native transport without assuming native work settled.
    Close {
        #[arg(long)]
        request: PathBuf,
    },
    /// Read bounded canonical history even when the plugin is disabled/offline.
    ///
    /// Each page holds up to `--limit` observations across stored events. Pass the returned
    /// `next_after` as `--after` to continue; an empty page may still advance the cursor, and
    /// history is caught up only when the returned `next_after` equals `--after`.
    History {
        session_id: bcode_session_models::SessionId,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u16).range(1..=128))]
        limit: u16,
    },
    /// Dedicated transient authentication. Files may contain sensitive callbacks; never pass credentials as flags.
    Auth {
        #[command(subcommand)]
        command: HarnessAuthCommand,
    },
}
#[derive(Debug, Subcommand)]
pub enum HarnessAuthCommand {
    /// Execute an admitted native login in this client terminal, never daemon stdio.
    Handoff {
        #[arg(long)]
        request: PathBuf,
        #[arg(long, required = true)]
        execute: bool,
    },
    Acknowledge {
        #[arg(long)]
        request: PathBuf,
    },
    Begin {
        #[arg(long)]
        request: PathBuf,
    },
    Status {
        #[arg(long)]
        request: PathBuf,
    },
    Continue {
        #[arg(long)]
        request: PathBuf,
    },
    Cancel {
        #[arg(long)]
        request: PathBuf,
    },
}

fn read_request(path: &PathBuf) -> Result<String, CliError> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take((bcode_harness_models::MAX_HARNESS_WIRE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(CliError::InvalidArguments(
            "managed request exceeds 1 MiB".into(),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| CliError::InvalidArguments("managed request must be UTF-8 JSON".into()))
}

fn recovery_request(
    session_id: bcode_session_models::SessionId,
    instance_id: String,
    expected_generation: u64,
    recovery_id: String,
) -> Result<managed::ManagedSessionRecoveryRequest, CliError> {
    let recovery = managed::ManagedSessionRecoveryRequest {
        session_id: session_id.into(),
        instance_id,
        expected_generation,
        recovery_id,
    };
    recovery
        .validate()
        .map_err(|message| CliError::InvalidArguments(message.into()))?;
    Ok(recovery)
}

/// Decode a request file as the contract record `T`.
fn read_record<T: serde::de::DeserializeOwned>(
    path: &PathBuf,
    what: &'static str,
) -> Result<T, CliError> {
    serde_json::from_str(&read_request(path)?)
        .map_err(|_| CliError::InvalidArguments(format!("invalid managed {what} request")))
}

/// Decode a `ManagedSessionCall` file and validate it for `operation`.
fn read_call(path: &PathBuf, operation: CallOperation) -> Result<ManagedSessionCall, CliError> {
    let call: ManagedSessionCall = read_record(path, "session")?;
    call.validate(operation)
        .map_err(|message| CliError::InvalidArguments(message.into()))?;
    Ok(call)
}

pub async fn execute(command: HarnessCommand) -> Result<(), CliError> {
    let call = |operation, request: PathBuf| async move {
        let call = read_call(&request, operation)?;
        let frame = operation.request_frame(&call).map_err(|_| {
            CliError::InvalidArguments("managed session request exceeds bound".into())
        })?;
        service_call::<endpoint::StartEndpoint>(operation.as_str(), frame).await
    };
    match command {
        HarnessCommand::List => configured::list().await,
        HarnessCommand::SignIns { options } => Box::pin(sign_ins::execute(*options)).await,
        HarnessCommand::Open { options } => configured::open(options).await,
        HarnessCommand::Recover {
            session_id,
            instance,
            generation,
            recovery_id,
        } => {
            let request = recovery_request(session_id, instance, generation, recovery_id)?;
            typed_service_call::<endpoint::RecoverEndpoint>(&endpoint::RecoverRequest { request })
                .await
        }
        HarnessCommand::Models { request } => execute_models(&request).await,
        HarnessCommand::StartSelected { request } => execute_selected_start(&request).await,
        HarnessCommand::Start { request } => call(CallOperation::Start, request).await,
        HarnessCommand::Status { request } => call(CallOperation::Inspect, request).await,
        HarnessCommand::Send { request } => call(CallOperation::Followup, request).await,
        HarnessCommand::Respond { request } => call(CallOperation::Respond, request).await,
        HarnessCommand::Cancel { request } => call(CallOperation::Interrupt, request).await,
        HarnessCommand::Configure { request } => call(CallOperation::Configure, request).await,
        HarnessCommand::Observe { request } => call(CallOperation::Observe, request).await,
        HarnessCommand::Reconcile { request } => call(CallOperation::Reconcile, request).await,
        HarnessCommand::Close { request } => call(CallOperation::Close, request).await,
        HarnessCommand::History {
            session_id,
            after,
            limit,
        } => {
            let request = managed::ManagedSessionHistoryRequest {
                session_id: session_id.into(),
                after,
                limit,
            };
            request
                .validate()
                .map_err(|message| CliError::InvalidArguments(message.into()))?;
            typed_service_call::<endpoint::HistoryEndpoint>(&endpoint::HistoryRequest { request })
                .await
        }
        HarnessCommand::Auth { command } => execute_auth(command).await,
    }
}

/// Authentication on the dedicated sensitive connection. Request files carry the contract's
/// auth records; sensitive interactions are never printed to stdout and have no command.
async fn execute_auth(command: HarnessAuthCommand) -> Result<(), CliError> {
    let invalid = |message: &str| CliError::InvalidArguments(message.into());
    match command {
        HarnessAuthCommand::Handoff {
            request,
            execute: true,
        } => execute_handoff(&request).await,
        HarnessAuthCommand::Handoff { .. } => {
            Err(invalid("native login requires explicit --execute"))
        }
        HarnessAuthCommand::Acknowledge { request } => {
            let request: managed::ManagedAuthFlowRequest = read_record(&request, "auth")?;
            request.validate().map_err(invalid)?;
            auth_call::<endpoint::AuthAcknowledgeEndpoint>(&endpoint::AuthAcknowledgeRequest {
                request,
            })
            .await
        }
        HarnessAuthCommand::Begin { request } => {
            let request: managed::ManagedAuthRequest = read_record(&request, "auth")?;
            request.validate().map_err(invalid)?;
            auth_call::<endpoint::AuthBeginEndpoint>(&endpoint::AuthBeginRequest { request }).await
        }
        HarnessAuthCommand::Status { request } => {
            let text = read_request(&request)?;
            // A live flow's status names its handle; readiness inspection names none.
            if let Ok(request) = serde_json::from_str::<managed::ManagedAuthFlowRequest>(&text) {
                request.validate().map_err(invalid)?;
                return auth_call::<endpoint::AuthFlowStatusEndpoint>(
                    &endpoint::AuthFlowStatusRequest { request },
                )
                .await;
            }
            let request: managed::ManagedAuthRequest =
                serde_json::from_str(&text).map_err(|_| invalid("invalid managed auth request"))?;
            request.validate().map_err(invalid)?;
            auth_call::<endpoint::AuthStatusEndpoint>(&endpoint::AuthStatusRequest { request })
                .await
        }
        HarnessAuthCommand::Continue { request } => {
            let request: managed::ManagedAuthContinueRequest = read_record(&request, "auth")?;
            request.validate().map_err(invalid)?;
            auth_call::<endpoint::AuthContinueEndpoint>(&endpoint::AuthContinueRequest { request })
                .await
        }
        HarnessAuthCommand::Cancel { request } => {
            let request: managed::ManagedAuthFlowRequest = read_record(&request, "auth")?;
            request.validate().map_err(invalid)?;
            auth_call::<endpoint::AuthCancelEndpoint>(&endpoint::AuthCancelRequest { request })
                .await
        }
    }
}

/// Send `frame` to managed-session `operation` and print the decoded `E` response.
///
/// This interface is reserved by the daemon dispatcher, not resolved by plugin discovery.
/// Reuse the existing public client handshake/config/state-root routing, with no raw socket.
async fn service_call<E: TypedServiceEndpoint>(
    operation: &str,
    frame: Vec<u8>,
) -> Result<(), CliError>
where
    E::Response: serde::Serialize + serde::de::DeserializeOwned,
{
    let response = crate::daemon_start::managed_client()
        .call_plugin_service(managed::INTERFACE_ID_STR.into(), operation.into(), frame)
        .await?;
    if response.error.is_some() {
        return Err(CliError::InvalidArguments(
            "managed session response unavailable".into(),
        ));
    }
    let response = managed::decode_response_frame::<E>(&response.payload)
        .map_err(|_| CliError::InvalidArguments("invalid managed session response".into()))?;
    print_execution_response(&response)
}

async fn typed_service_call<E: TypedServiceEndpoint>(request: &E::Request) -> Result<(), CliError>
where
    E::Request: serde::Serialize,
    E::Response: serde::Serialize + serde::de::DeserializeOwned,
{
    let frame = managed::request_frame::<E>(request)
        .map_err(|_| CliError::InvalidArguments("managed session request exceeds bound".into()))?;
    service_call::<E>(E::OPERATION.as_str(), frame).await
}

async fn auth_call<E: TypedServiceEndpoint>(request: &E::Request) -> Result<(), CliError>
where
    E::Request: serde::Serialize,
    E::Response: serde::Serialize + serde::de::DeserializeOwned,
{
    let response = crate::daemon_start::managed_client()
        .authentication_call::<E>(request)
        .await?;
    print_execution_response(&response)
}

async fn execute_models(path: &PathBuf) -> Result<(), CliError> {
    let input: managed::ManagedExecutionCatalogRequest = serde_json::from_str(&read_request(path)?)
        .map_err(|_| CliError::InvalidArguments("invalid execution catalog request".into()))?;
    input
        .validate()
        .map_err(|_| CliError::InvalidArguments("invalid execution catalog request".into()))?;
    let response = crate::daemon_start::managed_client()
        .discover_execution_catalog(input)
        .await
        .map_err(|_| {
            CliError::InvalidArguments(
                "execution catalog unavailable; no execution or fallback was attempted".into(),
            )
        })?;
    print_execution_response(&response)
}

async fn execute_selected_start(path: &PathBuf) -> Result<(), CliError> {
    let input: managed::ManagedSelectedStartRequest = serde_json::from_str(&read_request(path)?)
        .map_err(|_| CliError::InvalidArguments("invalid selected start request".into()))?;
    input
        .validate()
        .map_err(|_| CliError::InvalidArguments("invalid selected start request".into()))?;
    let response = crate::daemon_start::managed_client()
        .start_selected_session(input).await
        .map_err(|_| CliError::InvalidArguments("selected start unavailable or uncertain; inspect canonical session history before any further creation attempt. No replay or fallback was attempted".into()))?;
    print_execution_response(&response)
}

fn print_execution_response(response: &impl serde::Serialize) -> Result<(), CliError> {
    let payload = serde_json::to_vec(response)
        .map_err(|_| CliError::InvalidArguments("invalid execution application response".into()))?;
    if payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return Err(CliError::InvalidArguments(
            "execution application response exceeds bounds; inspect session status without replay"
                .into(),
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|_| CliError::InvalidArguments("invalid managed session response".into()))?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[cfg(not(unix))]
async fn execute_handoff(_path: &PathBuf) -> Result<(), CliError> {
    Err(CliError::InvalidArguments(
        "native terminal handoff is unsupported on this platform".into(),
    ))
}

#[cfg(unix)]
async fn execute_handoff(path: &PathBuf) -> Result<(), CliError> {
    use std::io::IsTerminal as _;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::InvalidArguments(
            "native login requires an interactive client terminal".into(),
        ));
    }
    let input: managed::ManagedTerminalPrepareRequest = serde_json::from_str(&read_request(path)?)
        .map_err(|_| CliError::InvalidArguments("invalid native handoff preparation".into()))?;
    // Reached only after the explicit --execute consent gate. Keep the caller sealed and
    // bound to canonical session/instance evidence; unrelated model auth is not materialized.
    let mut flow = crate::daemon_start::managed_client()
        .session_auth_flow(input.session_id.into(), &input.instance_id)
        .await?;
    let (exit_success, snapshot) = flow.terminal_handoff(input.interface_id).await?;
    println!("{}", serde_json::to_string_pretty(&snapshot)?);
    if !exit_success {
        return Err(CliError::InvalidArguments(
            "native login exited unsuccessfully; auth was reinspected without replay".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(subcommand)]
        command: HarnessCommand,
    }
    #[test]
    fn recovery_request_preserves_exact_identity_and_rejects_invalid_generation() {
        let session = bcode_session_models::SessionId::new();
        let decoded = super::recovery_request(
            session,
            "selected-instance".into(),
            7,
            "retained-recovery".into(),
        )
        .unwrap();
        assert_eq!(decoded.session_id, session.into());
        assert_eq!(decoded.instance_id, "selected-instance");
        assert_eq!(decoded.expected_generation, 7);
        assert_eq!(decoded.recovery_id, "retained-recovery");
        assert!(
            super::recovery_request(
                session,
                "selected-instance".into(),
                0,
                "retained-recovery".into()
            )
            .is_err()
        );
    }

    #[test]
    fn execution_commands_accept_only_explicit_request_files() {
        for command in ["models", "start-selected"] {
            assert!(Args::try_parse_from(["harness", command]).is_err());
            assert!(Args::try_parse_from(["harness", command, "--model", "unselected"]).is_err());
        }
        assert!(matches!(
            Args::try_parse_from(["harness", "models", "--request", "catalog.json"]).unwrap().command,
            HarnessCommand::Models { request } if request == std::path::Path::new("catalog.json")
        ));
        assert!(matches!(
            Args::try_parse_from(["harness", "start-selected", "--request", "selected.json"]).unwrap().command,
            HarnessCommand::StartSelected { request } if request == std::path::Path::new("selected.json")
        ));
    }

    #[test]
    fn commands_require_files_not_inline_credentials() {
        assert!(
            Args::try_parse_from([
                "harness",
                "auth",
                "handoff",
                "--request",
                "handoff.json",
                "--execute"
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from(["harness", "auth", "handoff", "--request", "handoff.json"])
                .is_err()
        );
        assert!(
            Args::try_parse_from(["harness", "auth", "continue", "--request", "callback.json"])
                .is_ok()
        );
        assert!(
            Args::try_parse_from(["harness", "auth", "continue", "--token", "secret"]).is_err()
        );
        assert!(Args::try_parse_from(["harness", "send", "--request", "input.json"]).is_ok());
        assert!(
            Args::try_parse_from([
                "harness",
                "history",
                "062eb7ca-1970-4e5c-9f2e-43121a388b11",
                "--limit",
                "129"
            ])
            .is_err()
        );
    }
}
