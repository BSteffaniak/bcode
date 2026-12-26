//! `session-derivation/v1` as the host answers it to an admitted command, within the
//! command's own session.

use std::time::Duration;

use bcode_plugin_sdk::session_derivation::contract::{self, client};
use bcode_plugin_sdk::session_derivation::wire;
use bcode_plugin_sdk::{NestedCall, ServiceCancellation, ServiceOutcome, TypedServiceEndpoint};
use bcode_session::{SessionError, SessionManager};
use bcode_session_models::{SessionDerivationOperationId, SessionId};

/// One decoded call.
enum DerivationCall {
    Snapshot(contract::SnapshotRequest),
    Prompts(contract::PromptsRequest),
    Prompt(contract::PromptRequest),
    PromptPosition(contract::PromptRequest),
    Derive(Box<contract::DeriveRequest>),
    Status(contract::OperationRequest),
    Cancel(contract::OperationRequest),
}

impl DerivationCall {
    /// `None` when `call` names no operation of the service or is not its request.
    fn read(call: &NestedCall) -> Option<Self> {
        if let Some(call) = call.read::<client::SnapshotEndpoint>() {
            return Some(Self::Snapshot(call.request));
        }
        if let Some(call) = call.read::<client::PromptsEndpoint>() {
            return Some(Self::Prompts(call.request));
        }
        if let Some(call) = call.read::<client::PromptEndpoint>() {
            return Some(Self::Prompt(call.request));
        }
        if let Some(call) = call.read::<client::PromptPositionEndpoint>() {
            return Some(Self::PromptPosition(call.request));
        }
        if let Some(call) = call.read::<client::DeriveEndpoint>() {
            return Some(Self::Derive(Box::new(call.request)));
        }
        if let Some(call) = call.read::<client::StatusEndpoint>() {
            return Some(Self::Status(call.request));
        }
        call.read::<client::CancelEndpoint>()
            .map(|call| Self::Cancel(call.request))
    }

    /// Whether the call stays within the command's session; operations are addressed by
    /// their unguessable identity.
    fn targets_session(&self, session_id: SessionId) -> bool {
        let target = match self {
            Self::Snapshot(request) => request.session_id,
            Self::Prompts(request) => request.session_id,
            Self::Prompt(request) | Self::PromptPosition(request) => request.session_id,
            Self::Derive(request) => request.source.session_id,
            Self::Status(_) | Self::Cancel(_) => return true,
        };
        SessionId::from(target) == session_id
    }
}

/// Answer `call` of a command bound to `session`. A cancelled derivation is told to stop and
/// its end awaited.
pub async fn answer(
    sessions: &SessionManager,
    session: Option<SessionId>,
    call: &NestedCall,
    cancellation: &ServiceCancellation,
) -> ServiceOutcome {
    let Some(session) = session else {
        return ServiceOutcome::failed(
            "session_context_required",
            "session derivation requires canonical command session context",
        );
    };
    let Some(call) = DerivationCall::read(call) else {
        return ServiceOutcome::failed(
            "invalid_session_derivation_request",
            format!("invalid session derivation request {}", call.operation),
        );
    };
    if !call.targets_session(session) {
        return ServiceOutcome::failed(
            "session_scope_mismatch",
            "session derivation request does not match authorized command session",
        );
    }
    if cancellation.is_cancelled() {
        return ServiceOutcome::Cancelled;
    }
    serve(sessions, call, cancellation)
        .await
        .unwrap_or_else(|message| ServiceOutcome::failed("session_derivation_failed", message))
}

async fn serve(
    sessions: &SessionManager,
    call: DerivationCall,
    cancellation: &ServiceCancellation,
) -> Result<ServiceOutcome, String> {
    fn outcome<E: TypedServiceEndpoint>(
        response: Result<E::Response, impl std::fmt::Display>,
    ) -> Result<ServiceOutcome, String>
    where
        E::Response: serde::Serialize,
    {
        response
            .map(|response| ServiceOutcome::answer::<E>(&response))
            .map_err(|error| error.to_string())
    }
    match call {
        DerivationCall::Snapshot(request) => {
            let snapshot = sessions
                .session_derivation_snapshot(SessionId::from(request.session_id))
                .await
                .map_err(|error| error.to_string())?;
            outcome::<client::SnapshotEndpoint>(contract::SourceSnapshot::try_from(snapshot))
        }
        DerivationCall::Prompts(request) => {
            let (session_id, query) = wire::prompt_query(&request);
            outcome::<client::PromptsEndpoint>(
                sessions
                    .session_derivation_prompt_candidates(session_id, query)
                    .await
                    .map(contract::PromptPage::from),
            )
        }
        DerivationCall::Prompt(request) => outcome::<client::PromptEndpoint>(
            sessions
                .session_derivation_prompt(
                    SessionId::from(request.session_id),
                    request.generation,
                    request.sequence,
                )
                .await,
        ),
        DerivationCall::PromptPosition(request) => outcome::<client::PromptPositionEndpoint>(
            sessions
                .session_derivation_prompt_position(
                    SessionId::from(request.session_id),
                    request.generation,
                    request.sequence,
                )
                .await
                .map(contract::PromptPosition::from),
        ),
        DerivationCall::Derive(request) => outcome::<client::DeriveEndpoint>(
            derive(sessions, (*request).into(), cancellation)
                .await
                .map(contract::TerminalOutcome::from),
        ),
        DerivationCall::Status(request) => outcome::<client::StatusEndpoint>(
            sessions
                .session_derivation_status(SessionDerivationOperationId(
                    request.operation_id.into(),
                ))
                .await
                .map(contract::OperationSnapshot::from),
        ),
        DerivationCall::Cancel(request) => {
            outcome::<client::CancelEndpoint>(Ok::<_, SessionError>(
                sessions
                    .cancel_session_derivation(SessionDerivationOperationId(
                        request.operation_id.into(),
                    ))
                    .await,
            ))
        }
    }
}

async fn derive(
    sessions: &SessionManager,
    request: bcode_session_models::SessionDerivationRequest,
    cancellation: &ServiceCancellation,
) -> Result<bcode_session_models::SessionDerivationTerminalOutcome, SessionError> {
    let operation_id = request.operation_id;
    let mut derive = Box::pin(sessions.derive_session(request));
    loop {
        tokio::select! {
            result = &mut derive => return result,
            () = tokio::time::sleep(Duration::from_millis(10)) => {
                if cancellation.is_cancelled() {
                    let _accepted = sessions.cancel_session_derivation(operation_id).await;
                }
            }
        }
    }
}
