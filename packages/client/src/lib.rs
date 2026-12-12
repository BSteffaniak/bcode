#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Programmatic client API for Bcode.

mod managed_bootstrap;
pub use managed_bootstrap::{
    ManagedSessionAuthFlow, ManagedSessionClient, ManagedSessionCommandHandle,
    ManagedSessionConnection,
};
mod generation;
mod installed;
pub use bcode_daemon_lifecycle::installed_bcode_executable;
pub use installed::{InstalledBcode, InstalledBcodeError, InstalledDaemonStart};
pub mod harness;
mod session_observation;
/// Public local HTTP/SSE X-ray observation client.
pub mod xray;
pub use session_observation::ClientSessionObservation;

use bcode_agent_profile::{AgentInfo, PolicyStatusResponse};
use bcode_daemon_lifecycle::{
    DaemonStartError, EnsureDaemonOptions, ensure_daemon_running_with_budget,
};
mod contextual;
use bcode_ipc::{
    ClientRuntimeContext, CodecError, EnvelopeKind, ErrorResponse, Event, IpcEndpoint,
    LocalIpcStream, PluginServiceResponse, PluginServiceSummary, Request, Response,
    ResponsePayload, ServerStopMode, SessionBulkMigrationOperationStatus,
    SessionBulkMigrationStartRequest, SessionCompatibilityInventoryRequest,
    SessionCompatibilityInventoryResponse, WorktreeCreateOperationStatus, WorktreeCreateRequest,
    WorktreeCreateResponse, WorktreeListRequest, WorktreeListResponse, WorktreeRemoveRequest,
    WorktreeRemoveResponse, current_working_directory, decode_event, decode_response,
    default_endpoint, recv_envelope, request_envelope, send_envelope,
};
use bcode_plugin_sdk::PluginContributions;
use bcode_ralph_models::{
    RalphApproveRequest, RalphCancelRequest, RalphCancelResponse, RalphLifecycleRequest,
    RalphListIterationsRequest, RalphListIterationsResponse, RalphListRunsRequest,
    RalphListRunsResponse, RalphResumeRequest, RalphResumeResponse, RalphRunRequest,
    RalphRunResponse, RalphRunStatusRequest, RalphRunStatusResponse, RalphStatusRequest,
    RalphStatusResponse,
};
use bcode_session_import::ImportWarning as SessionImportWarning;
use bcode_session_models::{
    ClientId, ProjectionWindowRequest, SessionDerivationPromptPage, SessionDerivationPromptQuery,
    SessionDerivationRequest, SessionDerivationSourceSnapshot, SessionDerivationTerminalOutcome,
    SessionEvent, SessionEventKind, SessionHistoryAroundQuery, SessionHistoryPage,
    SessionHistoryQuery, SessionHistoryWindow, SessionId, SessionInputHistoryEntry,
    SessionInspectionPage, SessionInspectionQuery, SessionSummary, WorkId,
};
use bcode_session_models::{PendingToolExchangeSummary, PermissionSummary};
use bcode_skill_models::{SkillId, SkillList, SkillManifest};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

const DEFAULT_CLIENT_IPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CLIENT_DAEMON_START_TIMEOUT: Duration = Duration::from_secs(30);
const LONG_POLL_TRANSPORT_GRACE: Duration = Duration::from_secs(5);

pub use bcode_ipc::SessionProgressSnapshot;
pub use bcode_session_models::SessionArtifactRange;

fn decode_session_progress_response(
    payload: ResponsePayload,
    session_id: SessionId,
) -> Result<SessionProgressSnapshot, ClientError> {
    match payload {
        ResponsePayload::SessionProgressSnapshot { snapshot }
            if snapshot.version == bcode_workflow_view_models::SESSION_PROGRESS_VERSION
                && snapshot.session_id == session_id.to_string() =>
        {
            Ok(snapshot)
        }
        ResponsePayload::SessionProgressSnapshot { .. } => Err(ClientError::Protocol(
            "unsupported or mismatched session progress snapshot".to_owned(),
        )),
        _ => Err(ClientError::UnexpectedResponse),
    }
}

fn validate_artifact_range_response(
    range: &SessionArtifactRange,
    artifact_id: &str,
    reference_key: &str,
    offset: u64,
    length: u32,
) -> Result<(), ClientError> {
    if range.artifact_id != artifact_id
        || range.reference_key != reference_key
        || range.offset != offset
        || offset > range.total_bytes
        || range.bytes.len() as u64 > u64::from(length)
        || range.bytes.len() as u64
            > u64::from(bcode_session_models::MAX_SESSION_ARTIFACT_RANGE_BYTES)
        || (length > 0 && range.bytes.is_empty() && offset < range.total_bytes)
        || (!range.bytes.is_empty()
            && offset
                .checked_add(range.bytes.len() as u64)
                .is_none_or(|end| end > range.total_bytes))
    {
        return Err(ClientError::Protocol(
            "artifact range response does not match the requested range".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod artifact_range_tests {
    use super::SessionArtifactRange;

    #[test]
    fn range_metadata_supports_eof_and_replacement_detection() {
        let range = SessionArtifactRange {
            artifact_id: "artifact".to_owned(),
            reference_key: "recording".to_owned(),
            content_type: Some("application/octet-stream".to_owned()),
            offset: 8,
            total_bytes: 10,
            reference_bytes: Some(10),
            reference_revision: 42,
            finalized: true,
            finalized_event_seq: Some(42),
            availability: Some("complete".to_owned()),
            complete: Some(true),
            checksum_sha256: Some("abc".to_owned()),
            bytes: b"89".to_vec(),
        };
        super::validate_artifact_range_response(&range, "artifact", "recording", 8, 2)
            .expect("valid range");
        for (id, key, offset, length) in [
            ("other", "recording", 8, 2),
            ("artifact", "other", 8, 2),
            ("artifact", "recording", 7, 2),
            ("artifact", "recording", 8, 1),
        ] {
            assert!(
                super::validate_artifact_range_response(&range, id, key, offset, length).is_err()
            );
        }
        let mut invalid = range.clone();
        invalid.total_bytes = 9;
        assert!(
            super::validate_artifact_range_response(&invalid, "artifact", "recording", 8, 2)
                .is_err()
        );
        invalid.offset = u64::MAX;
        invalid.total_bytes = u64::MAX;
        assert!(
            super::validate_artifact_range_response(&invalid, "artifact", "recording", u64::MAX, 2)
                .is_err()
        );
        invalid.bytes.clear();
        invalid.offset = 8;
        assert!(
            super::validate_artifact_range_response(&invalid, "artifact", "recording", 8, 2)
                .is_err()
        );
        invalid.offset = u64::MAX;
        super::validate_artifact_range_response(&invalid, "artifact", "recording", u64::MAX, 2)
            .expect("empty EOF range");
        assert_eq!(range.next_offset(), 10);
        assert!(range.is_eof());
        assert_eq!(range.finalized_event_seq, Some(42));
        assert_eq!(range.checksum_sha256.as_deref(), Some("abc"));
    }
}

/// Domain-owned history result retained here for source compatibility.
pub use bcode_session_models::RuntimeWorkSpan;

const fn runtime_work_span_without_start(work_id: WorkId) -> RuntimeWorkSpan {
    RuntimeWorkSpan {
        work_id,
        parent_work_id: None,
        label: String::new(),
        status: None,
        started_at_ms: None,
        finished_at_ms: None,
        cancelled: false,
        message: None,
    }
}

fn runtime_work_spans(events: Vec<SessionEvent>) -> Vec<RuntimeWorkSpan> {
    let mut spans = BTreeMap::<WorkId, RuntimeWorkSpan>::new();
    for event in events {
        let (SessionEventKind::RuntimeWorkStarted { work_id, .. }
        | SessionEventKind::RuntimeWorkCancelRequested { work_id, .. }
        | SessionEventKind::RuntimeWorkProgress { work_id, .. }
        | SessionEventKind::RuntimeWorkFinished { work_id, .. }) = &event.kind
        else {
            continue;
        };
        if spans
            .get(work_id)
            .and_then(|span| span.status)
            .is_some_and(bcode_session_models::RuntimeWorkStatus::is_terminal)
        {
            continue;
        }
        match event.kind {
            SessionEventKind::RuntimeWorkStarted {
                work_id,
                label,
                parent_work_id,
                started_at_ms,
                ..
            } => {
                spans.insert(
                    work_id.clone(),
                    RuntimeWorkSpan {
                        work_id,
                        parent_work_id,
                        label,
                        status: None,
                        started_at_ms,
                        finished_at_ms: None,
                        cancelled: false,
                        message: None,
                    },
                );
            }
            SessionEventKind::RuntimeWorkCancelRequested { work_id, .. } => {
                spans
                    .entry(work_id.clone())
                    .or_insert_with(|| runtime_work_span_without_start(work_id))
                    .cancelled = true;
            }
            SessionEventKind::RuntimeWorkProgress {
                work_id, message, ..
            } => {
                spans
                    .entry(work_id.clone())
                    .or_insert_with(|| runtime_work_span_without_start(work_id))
                    .message = Some(message);
            }
            SessionEventKind::RuntimeWorkFinished {
                work_id,
                status,
                finished_at_ms,
                message,
            } => {
                let span = spans
                    .entry(work_id.clone())
                    .or_insert_with(|| runtime_work_span_without_start(work_id));
                span.status = Some(status);
                span.finished_at_ms = finished_at_ms;
                if message.is_some() {
                    span.message = message;
                }
            }
            _ => {}
        }
    }
    spans.into_values().collect()
}

#[cfg(test)]
mod runtime_work_history_tests {
    use super::*;
    use bcode_session_models::RuntimeWorkStatus;

    fn event(kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: SessionId::new(),
            provenance: None,
            kind,
        }
    }

    #[test]
    fn span_domain_contract_preserves_json_and_unknown_duration() {
        let wire = serde_json::json!({
            "work_id": "partial", "parent_work_id": null, "label": "",
            "status": "cancelled", "started_at_ms": null, "finished_at_ms": 50,
            "cancelled": false, "message": "finished λ",
        });
        let domain: bcode_session_models::RuntimeWorkSpan =
            serde_json::from_value(wire.clone()).unwrap();
        let compatible: RuntimeWorkSpan = domain;
        assert_eq!(serde_json::to_value(&compatible).unwrap(), wire);
        assert_eq!(compatible.duration_ms(), None);
        let mut reversed = compatible;
        reversed.started_at_ms = Some(60);
        assert_eq!(reversed.duration_ms(), Some(0));
        reversed.finished_at_ms = None;
        assert_eq!(reversed.duration_ms(), None);
    }

    fn started(work_id: &WorkId, label: &str, started_at_ms: u64) -> SessionEventKind {
        SessionEventKind::RuntimeWorkStarted {
            work_id: work_id.clone(),
            kind: bcode_session_models::RuntimeWorkKind::Tool,
            label: label.into(),
            tool_call_id: None,
            plugin_id: None,
            service_interface: None,
            operation: None,
            parent_work_id: Some(WorkId::new("parent")),
            started_at_ms: Some(started_at_ms),
            cancellable: true,
        }
    }

    #[test]
    fn complete_history_preserves_start_metadata_and_finish_message() {
        let work_id = WorkId::new("complete");
        let spans = runtime_work_spans(vec![
            event(started(&work_id, "inspect", 10)),
            event(SessionEventKind::RuntimeWorkProgress {
                work_id: work_id.clone(),
                message: "running".into(),
                progress_at_ms: None,
                completed_units: None,
                total_units: None,
            }),
            event(SessionEventKind::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status: RuntimeWorkStatus::Completed,
                finished_at_ms: Some(40),
                message: Some("done".into()),
            }),
        ]);
        assert_eq!(
            spans,
            vec![RuntimeWorkSpan {
                work_id,
                parent_work_id: Some(WorkId::new("parent")),
                label: "inspect".into(),
                status: Some(RuntimeWorkStatus::Completed),
                started_at_ms: Some(10),
                finished_at_ms: Some(40),
                cancelled: false,
                message: Some("done".into()),
            }]
        );
        assert_eq!(spans[0].duration_ms(), Some(30));
    }

    #[test]
    fn terminal_history_cannot_be_reopened_or_overwritten() {
        let work_id = WorkId::new("terminal");
        for status in [
            RuntimeWorkStatus::Completed,
            RuntimeWorkStatus::Failed,
            RuntimeWorkStatus::TimedOut,
            RuntimeWorkStatus::Cancelled,
        ] {
            let terminal = event(SessionEventKind::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status,
                finished_at_ms: Some(40),
                message: Some("authoritative".into()),
            });
            let expected = runtime_work_spans(vec![terminal.clone()]);
            let events = vec![
                terminal.clone(),
                terminal,
                event(started(&work_id, "stale start", 50)),
                event(SessionEventKind::RuntimeWorkProgress {
                    work_id: work_id.clone(),
                    message: "stale progress".into(),
                    progress_at_ms: None,
                    completed_units: None,
                    total_units: None,
                }),
                event(SessionEventKind::RuntimeWorkCancelRequested {
                    work_id: work_id.clone(),
                    requested_at_ms: None,
                    client_id: None,
                }),
                event(SessionEventKind::RuntimeWorkFinished {
                    work_id: work_id.clone(),
                    status: RuntimeWorkStatus::Suspended,
                    finished_at_ms: Some(90),
                    message: Some("stale finish".into()),
                }),
            ];
            assert_eq!(runtime_work_spans(events), expected);
        }
    }

    #[test]
    fn resumed_work_resets_the_previous_partial_attempt() {
        let work_id = WorkId::new("resumed");
        let mut events = vec![
            event(SessionEventKind::RuntimeWorkCancelRequested {
                work_id: work_id.clone(),
                requested_at_ms: None,
                client_id: None,
            }),
            event(SessionEventKind::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status: RuntimeWorkStatus::Suspended,
                finished_at_ms: Some(20),
                message: Some("suspended".into()),
            }),
            event(started(&work_id, "resumed attempt", 30)),
        ];
        let spans = runtime_work_spans(events.clone());
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "resumed attempt");
        assert_eq!(spans[0].started_at_ms, Some(30));
        assert_eq!(spans[0].finished_at_ms, None);
        assert_eq!(spans[0].status, None);
        assert_eq!(spans[0].message, None);
        assert!(!spans[0].cancelled);
        events.push(event(SessionEventKind::RuntimeWorkFinished {
            work_id,
            status: RuntimeWorkStatus::Completed,
            finished_at_ms: Some(50),
            message: None,
        }));
        let spans = runtime_work_spans(events);
        assert_eq!(spans[0].status, Some(RuntimeWorkStatus::Completed));
        assert_eq!(spans[0].duration_ms(), Some(20));
        assert_eq!(spans[0].message, None);
        assert!(!spans[0].cancelled);
    }

    #[test]
    fn bounded_history_retains_each_lifecycle_event_without_a_start() {
        let work_id = WorkId::new("partial");
        let kinds = [
            SessionEventKind::RuntimeWorkCancelRequested {
                work_id: work_id.clone(),
                requested_at_ms: Some(20),
                client_id: None,
            },
            SessionEventKind::RuntimeWorkProgress {
                work_id: work_id.clone(),
                message: "progress".into(),
                progress_at_ms: Some(30),
                completed_units: None,
                total_units: None,
            },
            SessionEventKind::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status: RuntimeWorkStatus::Failed,
                finished_at_ms: Some(40),
                message: None,
            },
        ];
        for kind in &kinds {
            let spans = runtime_work_spans(vec![event(kind.clone())]);
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].work_id, work_id);
            assert_eq!(spans[0].label, "");
            assert_eq!(spans[0].parent_work_id, None);
            assert_eq!(spans[0].started_at_ms, None);
            assert_eq!(spans[0].duration_ms(), None);
        }
        let spans = runtime_work_spans(kinds.into_iter().map(event).collect());
        assert_eq!(spans.len(), 1);
        assert!(spans[0].cancelled);
        assert_eq!(spans[0].message.as_deref(), Some("progress"));
        assert_eq!(spans[0].status, Some(RuntimeWorkStatus::Failed));
        assert_eq!(spans[0].finished_at_ms, Some(40));
        assert_eq!(spans[0].duration_ms(), None);
    }
}

/// Errors returned by the Bcode client.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("IPC transport error: {0}")]
    Transport(#[from] bcode_ipc::IpcTransportError),
    #[error("IPC codec error: {0}")]
    Codec(#[from] CodecError),
    #[error("daemon start error: {0}")]
    DaemonStart(#[from] DaemonStartError),
    #[error("server returned error {code}: {message}")]
    Server { code: String, message: String },
    #[error("daemon connection and handshake timed out after {timeout:?}")]
    ConnectTimeout { timeout: Duration },
    #[error("daemon startup timed out after {timeout:?}")]
    DaemonStartupTimeout { timeout: Duration },
    #[error("client request timed out after {timeout:?}")]
    RequestTimeout { timeout: Duration },
    #[error("incompatible daemon: {message}")]
    IncompatibleDaemon { message: String },
    #[error("client protocol error: {0}")]
    Protocol(String),
    #[error("worktree creation failed ({code}): {message}")]
    WorktreeCreate {
        code: String,
        message: String,
        created_path: Option<std::path::PathBuf>,
    },
    #[error("unexpected response payload")]
    UnexpectedResponse,
    #[error("unexpected IPC envelope kind")]
    UnexpectedEnvelope,
    /// The daemon stopped (it said so). Nothing was lost: it starts again for real work.
    #[error("daemon stopped ({reason:?})")]
    DaemonStopped {
        reason: bcode_ipc::DaemonShutdownReason,
    },
}

/// Application failure code for [`ClientError::DaemonStopped`]: the daemon stopped for
/// idleness or on request. Not an error to show; wait for [`BcodeClient::daemon_live`].
pub const DAEMON_STOPPED_CODE: &str = "daemon_stopped";

fn session_application_failure(
    error: ClientError,
) -> bcode_session_models::SessionApplicationFailure {
    match error {
        ClientError::Server { code, message } => {
            bcode_session_models::SessionApplicationFailure { code, message }
        }
        ClientError::DaemonStopped { .. } => bcode_session_models::SessionApplicationFailure {
            code: DAEMON_STOPPED_CODE.into(),
            message: "The daemon stopped while idle; it starts again for real work.".into(),
        },
        _ => bcode_session_models::SessionApplicationFailure {
            code: "session_transport_unavailable".into(),
            message: "Session operation could not complete through the application connection"
                .into(),
        },
    }
}

fn model_application_failure(
    error: ClientError,
) -> bcode_model_catalog::application::ModelApplicationFailure {
    let error = session_application_failure(error);
    bcode_model_catalog::application::ModelApplicationFailure {
        code: error.code,
        message: error.message,
    }
}

impl bcode_command::application::CommandApplication for BcodeClient {
    async fn list_commands(
        &self,
        plugin_id: String,
    ) -> Result<bcode_command::CommandList, bcode_command::application::CommandApplicationFailure>
    {
        match self
            .send_request(Request::ListApplicationCommands { plugin_id })
            .await
        {
            Ok(ResponsePayload::ApplicationCommandList { commands }) => Ok(commands),
            result => Err(command_application_failure(
                result.err().unwrap_or(ClientError::UnexpectedResponse),
            )),
        }
    }
    async fn invoke_command(
        &self,
        request: bcode_command::application::CommandInvocationRequest,
    ) -> bcode_command::application::CommandInvocationResult {
        let invocation_id = request.invocation_id.clone();
        match Box::pin(command_control::invoke(self, request)).await {
            Ok(result) if result.invocation_id == invocation_id => result,
            _ => bcode_command::application::CommandInvocationResult {
                invocation_id,
                outcome: bcode_command::application::CommandInvocationOutcome::Unknown(
                    bcode_command::application::CommandApplicationFailure {
                        code: "command_outcome_unknown".into(),
                        message: "No trustworthy command result arrived; effects may have committed. Do not retry automatically.".into(),
                    },
                ),
            },
        }
    }

    async fn cancel_command(
        &self,
        invocation_id: String,
    ) -> Result<
        bcode_command::application::CommandCancellationAcknowledgment,
        bcode_command::application::CommandApplicationFailure,
    > {
        let accepted = command_control::cancel(self, &invocation_id)
            .await
            .map_err(command_application_failure)?;
        Ok(
            bcode_command::application::CommandCancellationAcknowledgment {
                invocation_id,
                accepted,
            },
        )
    }
}

fn command_application_failure(
    error: ClientError,
) -> bcode_command::application::CommandApplicationFailure {
    let error = session_application_failure(error);
    bcode_command::application::CommandApplicationFailure {
        code: error.code,
        message: error.message,
    }
}

impl bcode_provider_auth_models::application::AuthPoolApplication for BcodeClient {
    async fn auth_pool_list(
        &self,
    ) -> Result<
        Vec<bcode_provider_auth_models::AuthPoolSummary>,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        Self::auth_pool_list(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn auth_pool_preference(
        &self,
        pool: String,
    ) -> Result<
        bcode_provider_auth_models::application::AuthPoolPreference,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        let pools =
            <Self as bcode_provider_auth_models::application::AuthPoolApplication>::auth_pool_list(
                self,
            )
            .await?;
        let summary = pools
            .into_iter()
            .find(|summary| summary.pool == pool)
            .ok_or_else(
                || bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: "auth_pool_not_found".into(),
                    message: "auth pool is unavailable".into(),
                },
            )?;
        Ok(
            bcode_provider_auth_models::application::AuthPoolPreference {
                pool,
                profile: summary.preferred_profile,
            },
        )
    }
    async fn apply_auth_pool_preference(
        &self,
        request: bcode_provider_auth_models::SetAuthPoolPreferenceRequest,
    ) -> Result<(), bcode_provider_auth_models::application::AuthPoolApplicationFailure> {
        Self::apply_auth_pool_preference(self, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl bcode_provider_auth_models::external::ExternalAuthApplication for BcodeClient {
    async fn discover_external_auth(
        &self,
    ) -> Result<
        Vec<bcode_provider_auth_models::external::ExternalAuthCandidate>,
        bcode_provider_auth_models::external::ExternalAuthError,
    > {
        use bcode_provider_auth_models::external::ExternalAuthError;
        match self.send_request(Request::DiscoverExternalAuth).await {
            Ok(ResponsePayload::ExternalAuthDiscovered { candidates }) => Ok(candidates),
            Ok(ResponsePayload::ExternalAuthFailed { error }) => Err(error),
            _ => Err(ExternalAuthError::StateUnavailable),
        }
    }

    async fn approve_external_auth(
        &self,
        candidate: bcode_provider_auth_models::external::ExternalAuthCandidate,
    ) -> Result<
        bcode_provider_auth_models::external::ExternalAuthGrant,
        bcode_provider_auth_models::external::ExternalAuthError,
    > {
        use bcode_provider_auth_models::external::ExternalAuthError;
        match self
            .send_request(Request::ApproveExternalAuth { candidate })
            .await
        {
            Ok(ResponsePayload::ExternalAuthApproved { grant }) => Ok(grant),
            Ok(ResponsePayload::ExternalAuthFailed { error }) => Err(error),
            _ => Err(ExternalAuthError::StateUnavailable),
        }
    }

    async fn list_external_auth(
        &self,
    ) -> Result<
        Vec<bcode_provider_auth_models::external::ExternalAuthGrant>,
        bcode_provider_auth_models::external::ExternalAuthError,
    > {
        use bcode_provider_auth_models::external::ExternalAuthError;
        match self.send_request(Request::ListExternalAuth).await {
            Ok(ResponsePayload::ExternalAuthListed { grants }) => Ok(grants),
            Ok(ResponsePayload::ExternalAuthFailed { error }) => Err(error),
            _ => Err(ExternalAuthError::StateUnavailable),
        }
    }

    async fn revoke_external_auth(
        &self,
        binding_id: String,
    ) -> Result<bool, bcode_provider_auth_models::external::ExternalAuthError> {
        use bcode_provider_auth_models::external::ExternalAuthError;
        match self
            .send_request(Request::RevokeExternalAuth { binding_id })
            .await
        {
            Ok(ResponsePayload::ExternalAuthRevoked { removed }) => Ok(removed),
            Ok(ResponsePayload::ExternalAuthFailed { error }) => Err(error),
            _ => Err(ExternalAuthError::StateUnavailable),
        }
    }

    async fn external_auth_status(
        &self,
    ) -> Result<
        Vec<bcode_provider_auth_models::external::ExternalAuthConnection>,
        bcode_provider_auth_models::external::ExternalAuthError,
    > {
        use bcode_provider_auth_models::external::ExternalAuthError;
        match self.send_request(Request::ExternalAuthStatus).await {
            Ok(ResponsePayload::ExternalAuthStatus { connections }) => Ok(connections),
            Ok(ResponsePayload::ExternalAuthFailed { error }) => Err(error),
            _ => Err(ExternalAuthError::StateUnavailable),
        }
    }
}

impl bcode_provider_auth_models::application::AccountLifecycleApplication
    for AccountLifecycleClient
{
    async fn account_lifecycle_catalog(
        &self,
    ) -> Result<
        bcode_provider_auth_models::application::AccountLifecycleCatalog,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        Self::account_lifecycle_catalog(self)
            .await
            .map_err(account_lifecycle_client_failure)
    }

    async fn preview_account_lifecycle(
        &self,
        request: bcode_provider_auth_models::account_lifecycle::AccountLifecycleRequest,
        revoke: bool,
    ) -> Result<
        bcode_provider_auth_models::application::AccountLifecyclePlan,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        Self::preview_account_lifecycle(self, request, revoke)
            .await
            .map_err(account_lifecycle_client_failure)
    }

    async fn execute_account_lifecycle(
        &self,
        plan_id: String,
    ) -> Result<
        bcode_provider_auth_models::application::AccountLifecycleExecution,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        Self::execute_account_lifecycle(self, plan_id)
            .await
            .map_err(account_lifecycle_client_failure)
    }
}

fn account_lifecycle_client_failure(
    error: ClientError,
) -> bcode_provider_auth_models::application::AuthPoolApplicationFailure {
    let (code, message) = match error {
        ClientError::Server { code, message } => (code, message),
        _ => (
            "account_lifecycle_transport_failed".into(),
            "account lifecycle response unavailable".into(),
        ),
    };
    bcode_provider_auth_models::application::AuthPoolApplicationFailure { code, message }
}

impl bcode_provider_auth_models::application::AccountRoutingApplication for BcodeClient {
    async fn account_routing(
        &self,
        session_id: String,
    ) -> Result<
        bcode_provider_auth_models::AccountRouting,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        let session_id = session_id.parse().map_err(|_| {
            bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                code: "invalid_session".into(),
                message: "invalid session ID".into(),
            }
        })?;
        Self::account_routing(self, session_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn set_account_routing(
        &self,
        session_id: String,
        request: bcode_provider_auth_models::SetAccountRoutingRequest,
    ) -> Result<
        bcode_provider_auth_models::AccountRouting,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        let session_id = session_id.parse().map_err(|_| {
            bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                code: "invalid_session".into(),
                message: "invalid session ID".into(),
            }
        })?;
        Self::set_account_routing(self, session_id, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn set_account_pause(
        &self,
        session_id: String,
        request: bcode_provider_auth_models::SetAccountPauseRequest,
    ) -> Result<
        bcode_provider_auth_models::AccountRouting,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        let session_id = session_id.parse().map_err(|_| {
            bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                code: "invalid_session".into(),
                message: "invalid session ID".into(),
            }
        })?;
        Self::set_account_pause(self, session_id, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn rename_account(
        &self,
        session_id: String,
        request: bcode_provider_auth_models::RenameAccountRequest,
    ) -> Result<
        bcode_provider_auth_models::AccountRouting,
        bcode_provider_auth_models::application::AuthPoolApplicationFailure,
    > {
        let session_id = session_id.parse().map_err(|_| {
            bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                code: "invalid_session".into(),
                message: "invalid session ID".into(),
            }
        })?;
        Self::rename_account(self, session_id, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_provider_auth_models::application::AuthPoolApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl bcode_daemon_lifecycle::application::RuntimeApplication for BcodeClient {
    async fn runtime_status(
        &self,
    ) -> Result<
        bcode_daemon_lifecycle::application::RuntimeStatus,
        bcode_daemon_lifecycle::application::RuntimeApplicationFailure,
    > {
        match self.send_request(Request::RuntimeStatus).await {
            Ok(ResponsePayload::RuntimeStatus {
                connected_client_count,
                selected_provider_plugin_id,
                selected_model_id,
                idle_shutdown_blocker,
                workflow_unavailable_reason,
            }) => Ok(bcode_daemon_lifecycle::application::RuntimeStatus {
                connected_client_count,
                selected_provider_plugin_id,
                selected_model_id,
                idle_shutdown_blocker,
                workflow_unavailable_reason,
            }),
            result => {
                let error = session_application_failure(
                    result.err().unwrap_or(ClientError::UnexpectedResponse),
                );
                Err(
                    bcode_daemon_lifecycle::application::RuntimeApplicationFailure {
                        code: error.code,
                        message: error.message,
                    },
                )
            }
        }
    }
    async fn request_runtime_shutdown(
        &self,
        mode: bcode_daemon_lifecycle::application::RuntimeShutdownMode,
    ) -> Result<
        bcode_daemon_lifecycle::application::RuntimeShutdownAccepted,
        bcode_daemon_lifecycle::application::RuntimeApplicationFailure,
    > {
        let result = match mode {
            bcode_daemon_lifecycle::application::RuntimeShutdownMode::Force => {
                Self::server_stop(self).await
            }
            bcode_daemon_lifecycle::application::RuntimeShutdownMode::IfIdle => {
                Self::server_stop_if_idle(self).await
            }
        };
        result
            .map(|()| bcode_daemon_lifecycle::application::RuntimeShutdownAccepted { mode })
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_daemon_lifecycle::application::RuntimeApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl bcode_workflow_view_models::application::SessionProgressApplication for BcodeClient {
    async fn session_progress(
        &self,
        session_id: SessionId,
    ) -> Result<
        bcode_workflow_view_models::SessionProgressSnapshot,
        bcode_workflow_view_models::application::SessionProgressApplicationFailure,
    > {
        Self::session_progress(self, session_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_workflow_view_models::application::SessionProgressApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

/// An admitted compaction on one non-reconnecting IPC connection.
/// Dropping this value releases observation, not canonical provider execution.
pub struct ClientSessionCompactionOperation {
    connection: ClientConnection,
    request_id: u64,
}

impl bcode_session_models::SessionCompactionOperation for ClientSessionCompactionOperation {
    async fn complete(
        mut self,
    ) -> Result<
        bcode_session_models::SessionCompactionResult,
        bcode_session_models::SessionApplicationFailure,
    > {
        loop {
            let envelope = recv_envelope(&mut self.connection.stream)
                .await
                .map_err(ClientError::from)
                .map_err(session_application_failure)?;
            if envelope.kind != EnvelopeKind::Response || envelope.request_id != self.request_id {
                continue;
            }
            let response = decode_response(&envelope.payload)
                .map_err(ClientError::from)
                .map_err(session_application_failure)?;
            return match response {
                Response::Ok(ResponsePayload::SessionCompacted { message, compacted }) => {
                    Ok(if compacted {
                        bcode_session_models::SessionCompactionResult::Compacted(message)
                    } else {
                        bcode_session_models::SessionCompactionResult::Noop(message)
                    })
                }
                Response::Err(error) => Err(session_application_failure(error.into())),
                Response::Ok(_) => {
                    Err(session_application_failure(ClientError::UnexpectedResponse))
                }
            };
        }
    }
}

impl bcode_session_models::SessionApplication for BcodeClient {
    type CompactionOperation = ClientSessionCompactionOperation;

    async fn open_activity_watch(
        &self,
        scope: bcode_session_models::SessionActivityWatchScope,
    ) -> Result<
        bcode_session_models::SessionActivityWatchHandle,
        bcode_session_models::SessionApplicationFailure,
    > {
        self.open_activity_watch_connection(scope).await
    }

    async fn pull_activity_watch(
        &self,
        handle: bcode_session_models::SessionActivityWatchHandle,
    ) -> Result<
        bcode_session_models::SessionActivityWatchDelivery,
        bcode_session_models::SessionApplicationFailure,
    > {
        self.pull_activity_watch_connection(handle).await
    }

    async fn close_activity_watch(
        &self,
        handle: bcode_session_models::SessionActivityWatchHandle,
    ) -> Result<bool, bcode_session_models::SessionApplicationFailure> {
        self.close_activity_watch_connection(handle).await
    }

    async fn begin_session_compaction(
        &self,
        session_id: SessionId,
    ) -> Result<Self::CompactionOperation, bcode_session_models::SessionApplicationFailure> {
        let mut connection = self
            .connect("bcode-compaction")
            .await
            .map_err(session_application_failure)?;
        let request_id = connection.next_request_id;
        connection.next_request_id += 1;
        let envelope = request_envelope(request_id, &Request::CompactSession { session_id })
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        send_envelope(&mut connection.stream, &envelope)
            .await
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        let deadline = tokio::time::Instant::now() + connection.request_timeout;
        loop {
            let envelope = tokio::time::timeout_at(deadline, recv_envelope(&mut connection.stream))
                .await
                .map_err(|_| {
                    session_application_failure(ClientError::RequestTimeout {
                        timeout: connection.request_timeout,
                    })
                })?
                .map_err(ClientError::from)
                .map_err(session_application_failure)?;
            if envelope.kind != EnvelopeKind::Response || envelope.request_id != request_id {
                continue;
            }
            match decode_response(&envelope.payload)
                .map_err(ClientError::from)
                .map_err(session_application_failure)?
            {
                Response::Ok(ResponsePayload::SessionCompactionAccepted) => {
                    return Ok(ClientSessionCompactionOperation {
                        connection,
                        request_id,
                    });
                }
                Response::Err(error) => return Err(session_application_failure(error.into())),
                Response::Ok(_) => {
                    return Err(session_application_failure(ClientError::UnexpectedResponse));
                }
            }
        }
    }
    async fn begin_session_summary_rebuild(
        &self,
        request: bcode_session_models::SessionSummaryRebuildRequest,
    ) -> Result<Self::CompactionOperation, bcode_session_models::SessionApplicationFailure> {
        let mut connection = self
            .connect("bcode-summary-rebuild")
            .await
            .map_err(session_application_failure)?;
        let request_id = connection.next_request_id;
        connection.next_request_id += 1;
        let envelope = request_envelope(request_id, &Request::RebuildSessionSummary { request })
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        send_envelope(&mut connection.stream, &envelope)
            .await
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        let deadline = tokio::time::Instant::now() + connection.request_timeout;
        loop {
            let envelope = tokio::time::timeout_at(deadline, recv_envelope(&mut connection.stream))
                .await
                .map_err(|_| {
                    session_application_failure(ClientError::RequestTimeout {
                        timeout: connection.request_timeout,
                    })
                })?
                .map_err(ClientError::from)
                .map_err(session_application_failure)?;
            if envelope.kind != EnvelopeKind::Response || envelope.request_id != request_id {
                continue;
            }
            match decode_response(&envelope.payload)
                .map_err(ClientError::from)
                .map_err(session_application_failure)?
            {
                Response::Ok(ResponsePayload::SessionCompactionAccepted) => {
                    return Ok(ClientSessionCompactionOperation {
                        connection,
                        request_id,
                    });
                }
                Response::Err(error) => return Err(session_application_failure(error.into())),
                Response::Ok(_) => {
                    return Err(session_application_failure(ClientError::UnexpectedResponse));
                }
            }
        }
    }

    async fn session_catalog_snapshot(
        &self,
        working_directory: PathBuf,
    ) -> Result<
        bcode_session_models::SessionCatalogSnapshot,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::list_sessions_in_working_directory(self, working_directory)
            .await
            .map_err(session_application_failure)
    }
    async fn refresh_session_catalog(
        &self,
        working_directory: PathBuf,
        sources: Option<Vec<String>>,
    ) -> Result<
        bcode_session_models::SessionCatalogSnapshot,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::refresh_session_catalog_in_working_directory(self, working_directory, sources)
            .await
            .map_err(session_application_failure)
    }
    async fn export_session_history(
        &self,
        session_id: SessionId,
    ) -> Result<
        Vec<bcode_session_models::SessionEvent>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_history(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn spawn_session(
        &self,
        request: bcode_session_models::SessionSpawnRequest,
    ) -> bcode_session_models::SessionSpawnResult {
        Self::spawn_session(self, request).await.unwrap_or_else(|error| {
 let error = session_application_failure(error);
 bcode_session_models::SessionSpawnResult { session: None, admission: None, failure: Some(bcode_session_models::SessionSpawnFailure { stage: bcode_session_models::SessionSpawnStage::Preparation, code: error.code, message: "spawn response unavailable; effects are unknown, inspect canonical state before retrying".into() }) }
})
    }
    async fn reprice_session(
        &self,
        session_id: SessionId,
        range: bcode_session_models::SessionCostRange,
        catalog: bcode_model_catalog_models::CatalogDocument,
    ) -> Result<
        bcode_session_models::SessionRepriceReport,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::reprice_session(self, session_id, range, catalog)
            .await
            .map_err(session_application_failure)
    }
    async fn session_categorization(
        &self,
        session_id: SessionId,
    ) -> Result<
        Option<bcode_session_models::SessionCategorization>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_categorization(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn usage_catalog_page(
        &self,
        after: Option<SessionId>,
    ) -> Result<Vec<SessionId>, bcode_session_models::SessionApplicationFailure> {
        Self::usage_catalog(self, after)
            .await
            .map_err(session_application_failure)
    }
    async fn collect_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<
        bcode_session_models::SessionUsagePage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::collect_usage(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn prepare_context_generation(
        &self,
        request: bcode_session_models::PrepareContextGeneration,
    ) -> Result<
        bcode_session_models::PreparedContextGeneration,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::prepare_context_generation(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn session_trace_blob_range(
        &self,
        request: bcode_session_models::ReadSessionTraceBlobRequest,
    ) -> Result<
        bcode_session_models::SessionTraceBlobRange,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_trace_blob_range(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn session_projection_history_page(
        &self,
        session_id: SessionId,
        request: bcode_session_models::ProjectionWindowRequest,
    ) -> Result<
        bcode_session_models::ProjectionHistoryPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_projection_history_page(self, session_id, request)
            .await
            .map_err(session_application_failure)
    }
    async fn submit_prompt(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        text: String,
        placement: bcode_session_models::SubmissionPlacement,
        require_active_turn: bool,
        admission: bcode_session_models::TurnAdmissionMetadata,
    ) -> Result<
        bcode_session_models::SubmissionReceipt,
        bcode_session_models::SessionApplicationFailure,
    > {
        match self
            .send_request(Request::SubmitPrompt {
                session_id,
                submission_id,
                text,
                placement,
                require_active_turn,
                admission,
            })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::SubmissionAccepted { receipt } => Ok(receipt),
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }
    async fn pending_submissions(
        &self,
        session_id: SessionId,
        after: Option<u64>,
        limit: u32,
    ) -> Result<
        bcode_session_models::PendingSubmissionsPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::pending_submissions(self, session_id, after, limit)
            .await
            .map_err(session_application_failure)
    }
    async fn get_submission(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
    ) -> Result<
        Option<bcode_session_models::SubmissionRecord>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::get_submission(self, session_id, submission_id)
            .await
            .map_err(session_application_failure)
    }
    async fn generate_session_milestone(
        &self,
        session_id: SessionId,
    ) -> Result<
        bcode_session_models::SessionMilestoneGenerationOutcome,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::generate_session_milestone(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn send_message(
        &self,
        session_id: SessionId,
        text: String,
        placement: bcode_session_models::PromptPlacement,
        execution: bcode_session_models::TurnExecutionOptions,
    ) -> Result<
        bcode_session_models::MessageAcceptance,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::send_user_message_with_execution(self, session_id, text, placement, execution)
            .await
            .map_err(session_application_failure)
    }
    async fn create_child_session(
        &self,
        request: bcode_session_models::SessionChildCreateRequest,
    ) -> Result<SessionSummary, bcode_session_models::SessionApplicationFailure> {
        Self::create_child_session(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn append_presentation_note(
        &self,
        request: bcode_session_models::application::SessionPresentationNoteRequest,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        let format = match request.format {
            bcode_session_models::application::SessionPresentationNoteFormat::PlainText => {
                bcode_command::CommandTextFormat::PlainText
            }
            bcode_session_models::application::SessionPresentationNoteFormat::Markdown => {
                bcode_command::CommandTextFormat::Markdown
            }
            bcode_session_models::application::SessionPresentationNoteFormat::Json => {
                bcode_command::CommandTextFormat::Json
            }
        };
        Self::append_presentation_note(
            self,
            request.session_id,
            request.source_id,
            request.note_id,
            request.text,
            format,
        )
        .await
        .map_err(session_application_failure)
    }
    async fn compact_session(
        &self,
        session_id: SessionId,
    ) -> Result<
        bcode_session_models::SessionCompactionResult,
        bcode_session_models::SessionApplicationFailure,
    > {
        match self
            .send_request(Request::CompactSession { session_id })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::SessionCompacted { message, compacted } => Ok(if compacted {
                bcode_session_models::SessionCompactionResult::Compacted(message)
            } else {
                bcode_session_models::SessionCompactionResult::Noop(message)
            }),
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }
    async fn query_child_sessions(
        &self,
        query: bcode_session_models::SessionChildQuery,
    ) -> Result<
        bcode_session_models::SessionChildPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::query_child_sessions(self, query)
            .await
            .map_err(session_application_failure)
    }
    async fn session_milestones(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionMilestoneQuery,
    ) -> Result<
        bcode_session_models::SessionMilestonePage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_milestones(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn session_artifact_range(
        &self,
        session_id: SessionId,
        artifact_id: String,
        reference_key: String,
        offset: u64,
        length: u32,
    ) -> Result<
        bcode_session_models::SessionArtifactRange,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_artifact_range(self, session_id, artifact_id, reference_key, offset, length)
            .await
            .map_err(session_application_failure)
    }
    async fn session_working_document(
        &self,
        request: bcode_session_models::SessionWorkingDocumentRequest,
    ) -> Result<
        Option<bcode_session_models::SessionWorkingDocument>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_working_document(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn session_admission(
        &self,
        session_id: SessionId,
        apply: bool,
    ) -> Result<
        bcode_session_models::StorageAdmissionReport,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_admission(self, session_id, apply)
            .await
            .map_err(session_application_failure)
    }
    async fn compress_session_page(
        &self,
        request: bcode_session_models::StorageCompressionRequest,
    ) -> Result<
        bcode_session_models::StorageCompressionResult,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::compress_session_page(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn invoke_skill(
        &self,
        session_id: SessionId,
        skill_id: bcode_skill_models::SkillId,
        arguments: String,
        display_text: String,
        execution: bcode_session_models::TurnExecutionOptions,
    ) -> Result<
        bcode_session_models::MessageAcceptance,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::invoke_skill_with_execution(
            self,
            session_id,
            skill_id,
            arguments,
            display_text,
            execution,
        )
        .await
        .map_err(session_application_failure)
    }
    async fn session_catalog_page(
        &self,
        scope: bcode_session_models::SessionDiscoveryScope,
        query: bcode_session_models::SessionCatalogQuery,
        cursor: Option<bcode_session_models::SessionCatalogCursor>,
        limit: usize,
    ) -> Result<
        bcode_session_models::SessionCatalogPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::list_sessions_page_with_scope(self, scope, query, cursor, limit)
            .await
            .map_err(session_application_failure)
    }
    async fn session_summary(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, bcode_session_models::SessionApplicationFailure> {
        Self::session_summary(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn delete_session(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, bcode_session_models::SessionApplicationFailure> {
        Self::delete_session(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn session_history_page(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionHistoryQuery,
    ) -> Result<
        bcode_session_models::SessionHistoryPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_history_page(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn session_history_around(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionHistoryAroundQuery,
    ) -> Result<
        bcode_session_models::SessionHistoryWindow,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_history_around(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn session_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<
        bcode_session_models::SessionUsagePage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_usage(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn session_storage_usage(
        &self,
        session_id: SessionId,
        entry_budget: u32,
    ) -> Result<
        bcode_session_models::SessionStorageUsage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_storage_usage(self, session_id, entry_budget)
            .await
            .map_err(session_application_failure)
    }
    async fn composer_draft(
        &self,
        scope: bcode_session_models::ComposerDraftScope,
    ) -> Result<Option<String>, bcode_session_models::SessionApplicationFailure> {
        Self::composer_draft(self, scope)
            .await
            .map_err(session_application_failure)
    }
    async fn set_composer_draft(
        &self,
        scope: bcode_session_models::ComposerDraftScope,
        text: String,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::set_composer_draft(self, scope, text)
            .await
            .map_err(session_application_failure)
    }
    async fn set_session_reasoning(
        &self,
        session_id: SessionId,
        effort: Option<String>,
        summary: Option<String>,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::set_session_reasoning(self, session_id, effort, summary)
            .await
            .map_err(session_application_failure)
    }
    async fn activate_skill(
        &self,
        session_id: SessionId,
        skill_id: bcode_skill_models::SkillId,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::activate_skill(self, session_id, skill_id)
            .await
            .map_err(session_application_failure)
    }
    async fn deactivate_skill(
        &self,
        session_id: SessionId,
        skill_id: bcode_skill_models::SkillId,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::deactivate_skill(self, session_id, skill_id)
            .await
            .map_err(session_application_failure)
    }
    async fn active_skills(
        &self,
        session_id: SessionId,
    ) -> Result<
        Vec<bcode_skill_models::SkillContextResponse>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::active_skills(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn session_derivation_snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<
        bcode_session_models::SessionDerivationSourceSnapshot,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_derivation_snapshot(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn session_derivation_prompts(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionDerivationPromptQuery,
    ) -> Result<
        bcode_session_models::SessionDerivationPromptPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_derivation_prompts(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn derive_session(
        &self,
        request: bcode_session_models::SessionDerivationRequest,
    ) -> Result<
        bcode_session_models::SessionDerivationTerminalOutcome,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::derive_session(self, request)
            .await
            .map_err(session_application_failure)
    }
    async fn session_derivation_status(
        &self,
        operation_id: bcode_session_models::SessionDerivationOperationId,
    ) -> Result<
        bcode_session_models::SessionDerivationOperationSnapshot,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_derivation_status(self, operation_id)
            .await
            .map_err(session_application_failure)
    }
    async fn cancel_session_derivation(
        &self,
        operation_id: bcode_session_models::SessionDerivationOperationId,
    ) -> Result<bool, bcode_session_models::SessionApplicationFailure> {
        Self::cancel_session_derivation(self, operation_id)
            .await
            .map_err(session_application_failure)
    }
    async fn session_activity(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionActivityQuery,
    ) -> Result<
        bcode_session_models::SessionActivityPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_activity(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn create_session(
        &self,
        request: bcode_session_models::CreateSessionRequest,
    ) -> Result<SessionSummary, bcode_session_models::SessionApplicationFailure> {
        if !request.working_directory.is_absolute() {
            return Err(bcode_session_models::SessionApplicationFailure {
                code: "session_working_directory_must_be_absolute".into(),
                message: "session working directory must be absolute".into(),
            });
        }
        Self::create_session_in_working_directory(self, request.name, request.working_directory)
            .await
            .map_err(session_application_failure)
    }
    async fn inspect_compaction(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionCompactionInspectionQuery,
    ) -> Result<
        bcode_session_models::SessionCompactionInspectionPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        self.session_compaction_inspection(session_id, query)
            .await
            .map_err(session_application_failure)
    }

    async fn inspect_session(
        &self,
        session_id: SessionId,
        query: SessionInspectionQuery,
    ) -> Result<SessionInspectionPage, bcode_session_models::SessionApplicationFailure> {
        Self::session_inspection(self, session_id, query)
            .await
            .map_err(session_application_failure)
    }
    async fn rename_session(
        &self,
        session_id: SessionId,
        name: Option<String>,
    ) -> Result<SessionSummary, bcode_session_models::SessionApplicationFailure> {
        Self::rename_session(self, session_id, name)
            .await
            .map_err(session_application_failure)
    }
    async fn change_session_working_directory(
        &self,
        session_id: SessionId,
        working_directory: std::path::PathBuf,
    ) -> Result<
        bcode_session_models::SessionWorkingDirectoryChange,
        bcode_session_models::SessionApplicationFailure,
    > {
        if !working_directory.is_absolute() {
            return Err(bcode_session_models::SessionApplicationFailure {
                code: "session_working_directory_must_be_absolute".into(),
                message: "session working directory must be absolute".into(),
            });
        }
        match self
            .send_request(Request::ChangeSessionWorkingDirectory {
                session_id,
                working_directory,
            })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::SessionWorkingDirectoryChanged { session, changed } => {
                Ok(bcode_session_models::SessionWorkingDirectoryChange { session, changed })
            }
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }
    async fn submit_turn(
        &self,
        session_id: SessionId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
    ) -> Result<bcode_session_models::TurnAdmission, bcode_session_models::SessionApplicationFailure>
    {
        Self::submit_turn(self, session_id, text, admission)
            .await
            .map_err(session_application_failure)
    }
    async fn set_session_model_with_account(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        account_reference: String,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::set_session_model_with_account(
            self,
            session_id,
            provider_plugin_id,
            model_id,
            account_reference,
        )
        .await
        .map_err(session_application_failure)
    }

    async fn set_session_model(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        external_auth_binding: Option<String>,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::set_session_model_with_connection(
            self,
            session_id,
            provider_plugin_id,
            model_id,
            external_auth_binding,
        )
        .await
        .map_err(session_application_failure)
    }
    async fn session_permission_mode(
        &self,
        session_id: SessionId,
    ) -> Result<
        bcode_session_models::TurnPermissionMode,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::session_permission_mode(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn set_session_permission_mode(
        &self,
        session_id: SessionId,
        mode: bcode_session_models::TurnPermissionMode,
    ) -> Result<
        bcode_session_models::TurnPermissionMode,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::set_session_permission_mode(self, session_id, mode)
            .await
            .map_err(session_application_failure)
    }
    async fn set_session_agent(
        &self,
        session_id: SessionId,
        agent_id: String,
    ) -> Result<(), bcode_session_models::SessionApplicationFailure> {
        Self::set_session_agent(self, session_id, agent_id)
            .await
            .map_err(session_application_failure)
    }
    async fn cancel_session_turn(
        &self,
        session_id: SessionId,
        clear_queue: bool,
        expected_turn_id: Option<String>,
    ) -> Result<bool, bcode_session_models::SessionApplicationFailure> {
        match self
            .send_request(Request::CancelSessionTurn {
                session_id,
                clear_queue,
                expected_turn_id,
            })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::TurnCancellationRequested { cancelled } => Ok(cancelled),
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }
}

impl bcode_workflow::WorkflowRunApplication for BcodeClient {
    async fn start_workflow_template(
        &self,
        request: bcode_workflow::WorkflowTemplateStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, Self::Error> {
        Self::start_workflow_template(self, request).await
    }

    async fn repair_workflow_attempt(
        &self,
        dispatch_identity: String,
        resolution: bcode_workflow::RepairResolution,
    ) -> Result<bcode_workflow::RepairResult, Self::Error> {
        Self::repair_workflow_attempt(self, dispatch_identity, resolution).await
    }
    async fn doctor_workflow_run(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowDoctorReport, Self::Error> {
        Self::doctor_workflow_run(self, run_id, limit).await
    }
    async fn reconcile_orphaned_workflow_runs(
        &self,
        apply: bool,
        limit: usize,
    ) -> Result<bcode_workflow::OrphanedWorkflowRunReport, Self::Error> {
        Self::reconcile_orphaned_workflow_runs(self, apply, limit).await
    }

    async fn list_all_workflow_mutation_approvals(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowMutationApprovalInspection>, Self::Error> {
        Self::list_all_workflow_mutation_approvals(self, limit).await
    }
    async fn list_workflow_mutation_approvals(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowMutationApprovalInspection>, Self::Error> {
        Self::list_workflow_mutation_approvals(self, run_id, limit).await
    }
    async fn resolve_workflow_mutation_approval(
        &self,
        approval_id: String,
        decision: bcode_workflow::WorkflowMutationApprovalDecision,
    ) -> Result<bcode_workflow::WorkflowMutationApprovalResolution, Self::Error> {
        Self::resolve_workflow_mutation_approval(self, approval_id, decision).await
    }
    async fn workflow_attempt_history(
        &self,
        run_id: String,
        cursor: Option<bcode_workflow::AttemptCursor>,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::AttemptSummary>, Self::Error> {
        Self::workflow_attempt_history(self, run_id, cursor, limit).await
    }
    async fn workflow_committed_history(
        &self,
        query: bcode_workflow::WorkflowCommittedHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowCommittedHistoryPage, Self::Error> {
        Self::workflow_committed_history(self, query).await
    }

    async fn workflow_lifecycle_history(
        &self,
        query: bcode_workflow::WorkflowLifecycleHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowLifecycleHistoryPage, Self::Error> {
        Self::workflow_lifecycle_history(self, query).await
    }

    async fn workflow_inventory(
        &self,
        query: bcode_workflow::WorkflowInventoryQuery,
    ) -> Result<bcode_workflow::WorkflowInventoryPage, Self::Error> {
        Self::workflow_inventory(self, query).await
    }

    async fn workflow_semantic_history(
        &self,
        query: bcode_workflow::WorkflowSemanticHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowSemanticHistoryPage, Self::Error> {
        Self::workflow_semantic_history(self, query).await
    }

    async fn workflow_observations(
        &self,
        run_id: String,
        after_sequence: Option<u64>,
        through_sequence: Option<u64>,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowObservationPage, Self::Error> {
        Self::workflow_observations(self, run_id, after_sequence, through_sequence, limit).await
    }
    async fn workflow_event_history(
        &self,
        run_id: String,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowHistoryEvent>, Self::Error> {
        Self::workflow_event_history(self, run_id, after_sequence, limit).await
    }
    async fn retry_workflow_node(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        failed_attempt: u32,
    ) -> Result<bcode_workflow::WorkflowNodeRetryResult, Self::Error> {
        Self::retry_workflow_node(self, run_id, node_id, activation_id, failed_attempt).await
    }
    async fn list_workflow_waits(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WaitingActivation>, Self::Error> {
        Self::list_workflow_waits(self, run_id, limit).await
    }
    async fn provide_workflow_input(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        value: serde_json::Value,
    ) -> Result<bcode_workflow::WaitingResolutionResult, Self::Error> {
        Self::provide_workflow_input(self, run_id, node_id, activation_id, value).await
    }
    async fn resolve_workflow_approval(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        approved: bool,
    ) -> Result<bcode_workflow::WaitingResolutionResult, Self::Error> {
        Self::resolve_workflow_approval(self, run_id, node_id, activation_id, approved).await
    }
    async fn workflow_continuation_source(
        &self,
        run_id: String,
    ) -> Result<bcode_workflow::WorkflowContinuationSource, Self::Error> {
        Self::workflow_continuation_source(self, run_id).await
    }
    async fn continue_workflow(
        &self,
        request: bcode_workflow::WorkflowContinuationRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, Self::Error> {
        Self::continue_workflow(self, request).await
    }
    async fn request_workflow_replacement(
        &self,
        request: bcode_workflow::WorkflowReplacementRequest,
    ) -> Result<bcode_workflow::WorkflowReplacementResponse, Self::Error> {
        Self::request_workflow_replacement(self, request).await
    }
    async fn start_workflow_run(
        &self,
        request: bcode_workflow::WorkflowRunStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, Self::Error> {
        Self::start_workflow_run(self, request).await
    }
    async fn start_workflow(
        &self,
        request: bcode_workflow::WorkflowStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, Self::Error> {
        Self::start_workflow(self, request).await
    }
    async fn workflow_live_event_catch_up(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<bcode_workflow_view_models::WorkflowLiveEventPage, Self::Error> {
        match self
            .send_request(Request::WorkflowLiveEventCatchUp {
                after_sequence,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowLiveEventCatchUp { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
    async fn associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
    ) -> Result<Option<bcode_workflow::WorkflowRunSummary>, Self::Error> {
        Self::associated_workflow_run(self, key).await
    }
    async fn inspect_associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
        limit: usize,
    ) -> Result<Option<bcode_workflow::WorkflowRunInspection>, Self::Error> {
        Self::inspect_associated_workflow_run(self, key, limit).await
    }
    async fn control_workflow_run(
        &self,
        run_id: String,
        action: bcode_workflow::WorkflowRunControlAction,
    ) -> Result<(Option<bcode_workflow::WorkflowRunSummary>, bool), Self::Error> {
        Self::control_workflow_run(self, run_id, action).await
    }
    async fn control_associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
        action: bcode_workflow::WorkflowRunControlAction,
    ) -> Result<(Option<bcode_workflow::WorkflowRunSummary>, bool), Self::Error> {
        Self::control_associated_workflow_run(self, key, action).await
    }
    async fn inspect_workflow_run_graph(
        &self,
        request: bcode_workflow::WorkflowRunGraphPageRequest,
    ) -> Result<bcode_workflow::WorkflowRunGraphInspection, Self::Error> {
        Self::inspect_workflow_run_graph(self, request).await
    }
    async fn list_workflow_runs(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowRunSummary>, Self::Error> {
        Self::list_workflow_runs(self, limit).await
    }

    async fn workflow_run_outputs(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowOutputInspection>, Self::Error> {
        Self::workflow_run_outputs(self, run_id, limit).await
    }
    async fn workflow_run_status(
        &self,
        run_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowRunSummary>, Self::Error> {
        Self::workflow_run_status(self, run_id).await
    }
    async fn pause_workflow_run(&self, run_id: String) -> Result<bool, Self::Error> {
        Self::pause_workflow_run(self, run_id).await
    }

    async fn resume_workflow_run(&self, run_id: String) -> Result<bool, Self::Error> {
        Self::resume_workflow_run(self, run_id).await
    }
    async fn cancel_workflow_run(&self, run_id: String) -> Result<bool, Self::Error> {
        Self::cancel_workflow_run(self, run_id).await
    }
    async fn inspect_workflow_run(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowRunInspection, Self::Error> {
        Self::inspect_workflow_run(self, run_id, limit).await
    }
    type Error = ClientError;

    async fn start_authored_workflow(
        &self,
        request: bcode_workflow::StartAuthoredWorkflowRequest,
    ) -> Result<bcode_workflow::AuthoredWorkflowRunStartResponse, Self::Error> {
        Self::start_authored_workflow(self, request).await
    }
}

impl bcode_workflow::WorkflowAuthoringApplication for BcodeClient {
    async fn instantiate_workflow_template(
        &self,
        request: bcode_workflow::WorkflowTemplateInstantiationRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        Self::Error,
    > {
        Self::instantiate_workflow_template(self, request).await
    }

    async fn inspect_workflow_definition(
        &self,
        definition_id: String,
        version: u32,
    ) -> Result<Option<bcode_workflow::WorkflowDefinitionInspection>, Self::Error> {
        let stored =
            Self::describe_workflow_definition(self, definition_id.clone(), version).await?;
        if stored
            .as_ref()
            .is_some_and(|value| value.definition_id != definition_id || value.version != version)
        {
            let failure = bcode_workflow::WorkflowAuthoringFailure::StateUnavailable;
            return Err(ClientError::Server {
                code: failure.code().to_string(),
                message: failure.to_string(),
            });
        }
        stored
            .map(bcode_workflow::WorkflowDefinitionInspection::try_from)
            .transpose()
            .map_err(|failure| ClientError::Server {
                code: failure.code().to_string(),
                message: failure.to_string(),
            })
    }

    async fn register_workflow_definition(
        &self,
        request: bcode_workflow::WorkflowDefinitionRegistrationRequest,
    ) -> Result<bcode_workflow::StoredWorkflowDefinition, Self::Error> {
        Self::register_workflow_definition(self, request).await
    }

    async fn list_workflow_definitions(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::StoredWorkflowDefinition>, Self::Error> {
        Self::list_workflow_definitions(self, limit).await
    }
    async fn describe_workflow_definition(
        &self,
        definition_id: String,
        version: u32,
    ) -> Result<Option<bcode_workflow::StoredWorkflowDefinition>, Self::Error> {
        Self::describe_workflow_definition(self, definition_id, version).await
    }

    async fn publish_workflow_package(
        &self,
        request: bcode_workflow::PublishWorkflowPackageRequest,
    ) -> Result<bcode_workflow::WorkflowPackageMutationResult, Self::Error> {
        Self::publish_workflow_package(self, request).await
    }
    async fn apply_workflow_package(
        &self,
        request: bcode_workflow::ApplyWorkflowPackageRequest,
    ) -> Result<bcode_workflow::WorkflowPackageMutationResult, Self::Error> {
        Self::apply_workflow_package(self, request).await
    }
    async fn inspect_workflow_templates(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowTemplateInspection>, Self::Error> {
        match self
            .send_request(Request::InspectWorkflowTemplates { limit })
            .await?
        {
            ResponsePayload::WorkflowTemplateInspections { templates } => Ok(templates),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
    async fn inspect_workflow_template(
        &self,
        owner_plugin_id: String,
        template_id: String,
        template_version: u32,
    ) -> Result<Option<bcode_workflow::WorkflowTemplateInspection>, Self::Error> {
        match self
            .send_request(Request::InspectWorkflowTemplate {
                owner_plugin_id,
                template_id,
                template_version,
            })
            .await?
        {
            ResponsePayload::WorkflowTemplateInspection { template } => {
                Ok(template.map(|template| *template))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
    async fn workflow_package_publication(
        &self,
        package_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowPackagePublicationReceipt>, Self::Error> {
        Self::workflow_package_publication(self, package_id).await
    }
    async fn cancel_workflow_discovery(&self, token: String) -> Result<bool, Self::Error> {
        match self
            .send_request(Request::CancelWorkflowDiscovery { token })
            .await?
        {
            ResponsePayload::WorkflowDiscoveryCancelled { released } => Ok(released),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
    async fn workflow_launch_catalog(
        &self,
        request: bcode_workflow::WorkflowLaunchCatalogRequest,
    ) -> Result<bcode_workflow::WorkflowLaunchCatalogPage, Self::Error> {
        Self::workflow_launch_catalog(self, request).await
    }
    async fn workflow_launch_detail(
        &self,
        request: bcode_workflow::WorkflowLaunchDetailRequest,
    ) -> Result<bcode_workflow::WorkflowLaunchDetail, Self::Error> {
        Self::workflow_launch_detail(self, request).await
    }
    async fn validate_workflow_authoring_with_control(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        control: bcode_workflow::WorkflowComputationControl,
    ) -> Result<bcode_workflow::WorkflowValidationReport, Self::Error> {
        Self::validate_workflow_authoring_with_control(self, document, control).await
    }
    async fn preview_workflow_compilation_with_control(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        configuration: Option<serde_json::Value>,
        control: bcode_workflow::WorkflowComputationControl,
    ) -> Result<bcode_workflow::WorkflowCompilationPreview, Self::Error> {
        Self::preview_workflow_compilation_with_control(self, document, configuration, control)
            .await
    }
    async fn validate_workflow_package(
        &self,
        request: bcode_workflow::WorkflowPackageComputationRequest,
    ) -> Result<bcode_workflow::WorkflowPackageValidationResult, Self::Error> {
        Self::validate_workflow_package(self, request).await
    }
    async fn preview_workflow_package(
        &self,
        request: bcode_workflow::WorkflowPackagePreviewRequest,
    ) -> Result<bcode_workflow::WorkflowPackagePreview, Self::Error> {
        Self::preview_workflow_package(self, request).await
    }
    async fn validate_workflow_source(
        &self,
        request: bcode_workflow::WorkflowSourceComputationRequest,
    ) -> Result<bcode_workflow::WorkflowSourceValidationResult, Self::Error> {
        Self::validate_workflow_source(self, request).await
    }
    async fn preview_workflow_source(
        &self,
        request: bcode_workflow::WorkflowSourcePreviewRequest,
    ) -> Result<bcode_workflow::WorkflowSourcePreviewResult, Self::Error> {
        Self::preview_workflow_source(self, request).await
    }
    async fn workflow_revision_requirement_inspection(
        &self,
        workflow_id: String,
        revision: u64,
    ) -> Result<Option<bcode_workflow::WorkflowRevisionRequirementInspection>, Self::Error> {
        Self::workflow_revision_requirement_inspection(self, workflow_id, revision).await
    }
    async fn workflow_authoring_catalog(
        &self,
    ) -> Result<bcode_workflow::WorkflowAuthoringCatalogSnapshot, Self::Error> {
        Self::workflow_authoring_catalog(self).await
    }
    async fn list_workflow_presets(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowPresetSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        Self::Error,
    > {
        Self::list_workflow_presets(self, workflow_id, cursor, limit).await
    }
    async fn workflow_preset(
        &self,
        workflow_id: String,
        preset_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowPresetSnapshot>, Self::Error> {
        Self::workflow_preset(self, workflow_id, preset_id).await
    }
    async fn list_workflow_revisions(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowRevisionListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowRevisionSnapshot,
            bcode_workflow::WorkflowRevisionListCursor,
        >,
        Self::Error,
    > {
        Self::list_workflow_revisions(self, workflow_id, cursor, limit).await
    }
    async fn workflow_revision(
        &self,
        workflow_id: String,
        revision: u64,
    ) -> Result<Option<bcode_workflow::WorkflowRevisionSnapshot>, Self::Error> {
        Self::workflow_revision(self, workflow_id, revision).await
    }
    async fn list_workflow_drafts(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowDraftSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        Self::Error,
    > {
        Self::list_workflow_drafts(self, workflow_id, cursor, limit).await
    }
    async fn workflow_draft(
        &self,
        workflow_id: String,
        draft_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowDraftSnapshot>, Self::Error> {
        Self::workflow_draft(self, workflow_id, draft_id).await
    }
    async fn list_authored_workflows(
        &self,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        Self::Error,
    > {
        Self::list_authored_workflows(self, cursor, limit).await
    }
    async fn authored_workflow(
        &self,
        workflow_id: String,
    ) -> Result<Option<bcode_workflow::AuthoredWorkflowSnapshot>, Self::Error> {
        Self::authored_workflow(self, workflow_id).await
    }
    async fn inspect_authored_workflow(
        &self,
        workflow_id: String,
        limit: usize,
    ) -> Result<Option<bcode_workflow::AuthoredWorkflowInspection>, Self::Error> {
        Self::inspect_authored_workflow(self, workflow_id, limit).await
    }
    async fn import_workflow_draft(
        &self,
        request: bcode_workflow::ImportWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftImportResult, Self::Error> {
        Self::import_workflow_draft(self, request).await
    }
    async fn import_workflow_revision(
        &self,
        request: bcode_workflow::ImportWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowRevisionImportResult, Self::Error> {
        Self::import_workflow_revision(self, request).await
    }
    async fn import_workflow(
        &self,
        request: bcode_workflow::ImportWorkflowRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        Self::Error,
    > {
        Self::import_workflow(self, request).await
    }
    async fn preview_workflow_import(
        &self,
        request: bcode_workflow::PreviewWorkflowImportRequest,
    ) -> Result<bcode_workflow::WorkflowImportPreview, Self::Error> {
        Self::preview_workflow_import(self, request).await
    }
    async fn export_workflow_revision(
        &self,
        request: bcode_workflow::ExportWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowExportBundle, Self::Error> {
        Self::export_workflow_revision(self, request).await
    }
    async fn create_workflow_preset(
        &self,
        request: bcode_workflow::CreateWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowPresetSnapshot, Self::Error> {
        Self::create_workflow_preset(self, request).await
    }
    async fn update_workflow_preset(
        &self,
        request: bcode_workflow::UpdateWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowPresetUpdateResult, Self::Error> {
        Self::update_workflow_preset(self, request).await
    }
    async fn delete_workflow_preset(
        &self,
        request: bcode_workflow::DeleteWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, Self::Error> {
        Self::delete_workflow_preset(self, request).await
    }
    async fn fork_workflow_draft(
        &self,
        request: bcode_workflow::ForkWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftSnapshot, Self::Error> {
        Self::fork_workflow_draft(self, request).await
    }
    async fn apply_workflow_source(
        &self,
        request: bcode_workflow::ApplyWorkflowSourceRequest,
    ) -> Result<bcode_workflow::WorkflowSourceApplyResult, Self::Error> {
        Self::apply_workflow_source(
            self,
            request.source_format,
            request.source,
            request.draft_id,
        )
        .await
    }

    async fn set_authored_workflow_archived(
        &self,
        request: bcode_workflow::SetAuthoredWorkflowArchivedRequest,
    ) -> Result<bcode_workflow::AuthoredWorkflowSnapshot, Self::Error> {
        Self::set_authored_workflow_archived(self, request).await
    }

    async fn cancel_workflow_computation(&self, operation_id: String) -> Result<bool, Self::Error> {
        Self::cancel_workflow_computation(self, operation_id).await
    }

    async fn create_authored_workflow(
        &self,
        request: bcode_workflow::CreateAuthoredWorkflowRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        Self::Error,
    > {
        Self::create_authored_workflow(self, request).await
    }

    async fn publish_and_start_workflow(
        &self,
        request: bcode_workflow::PublishAndStartWorkflowRequest,
    ) -> Result<bcode_workflow::WorkflowPublishAndStartResult, Self::Error> {
        Self::publish_and_start_workflow(self, request).await
    }
    async fn publish_workflow_draft(
        &self,
        request: bcode_workflow::PublishWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowPublicationResult, Self::Error> {
        Self::publish_workflow_draft(self, request).await
    }
    type Error = ClientError;

    async fn apply_workflow_draft_edits(
        &self,
        request: bcode_workflow::ApplyWorkflowDraftEditsRequest,
    ) -> Result<bcode_workflow::WorkflowDraftEditResult, Self::Error> {
        Self::apply_workflow_draft_edits(self, request).await
    }

    async fn update_workflow_draft(
        &self,
        request: bcode_workflow::UpdateWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftUpdateResult, Self::Error> {
        Self::update_workflow_draft(self, request).await
    }

    async fn activate_workflow_revision(
        &self,
        request: bcode_workflow::ActivateWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, Self::Error> {
        Self::activate_workflow_revision(self, request).await
    }

    async fn discard_workflow_draft(
        &self,
        request: bcode_workflow::DiscardWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, Self::Error> {
        Self::discard_workflow_draft(self, request).await
    }
}

impl ClientError {
    /// Return the domain-owned auth-pool failure for a recognized server code.
    /// Transport failures and unknown future codes remain unclassified.
    // Repository policy avoids redundant must_use on Option-returning functions.
    #[allow(clippy::must_use_candidate)]
    pub fn auth_pool_error(&self) -> Option<bcode_provider_auth_models::AuthPoolOperationError> {
        match self {
            Self::Server { code, .. } => {
                bcode_provider_auth_models::AuthPoolOperationError::from_code(code)
            }
            _ => None,
        }
    }

    /// Return true when an optional domain is unavailable while unrelated daemon capabilities
    /// remain usable.
    #[must_use]
    pub fn is_optional_domain_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Server { code, .. } if code == "workflow_capability_unavailable"
        )
    }

    /// Return true when the error means the local daemon transport is unavailable.
    #[must_use]
    pub fn is_daemon_unavailable(&self) -> bool {
        match self {
            Self::Transport(bcode_ipc::IpcTransportError::Io(error)) => matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ),
            Self::Codec(CodecError::Io(error)) => matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ),
            Self::DaemonStartupTimeout { .. } | Self::DaemonStart(_) => true,
            Self::ConnectTimeout { .. }
            | Self::RequestTimeout { .. }
            | Self::Transport(_)
            | Self::Codec(_)
            | Self::Server { .. }
            | Self::WorktreeCreate { .. }
            | Self::IncompatibleDaemon { .. }
            | Self::Protocol(_)
            | Self::UnexpectedResponse
            | Self::UnexpectedEnvelope
            | Self::DaemonStopped { .. } => false,
        }
    }

    /// Whether the daemon said it stopped. A caller watching in the background waits for
    /// [`BcodeClient::daemon_live`] instead of reconnecting, which would start it again.
    #[must_use]
    pub const fn is_daemon_stopped(&self) -> bool {
        matches!(self, Self::DaemonStopped { .. })
    }
}

/// Receiver and task for cancellable client-side observation of detached session preparation.
pub struct SessionOpenProgressObserver {
    /// Progress snapshots in operation revision order.
    pub receiver:
        tokio::sync::mpsc::UnboundedReceiver<bcode_session_models::SessionOpenOperationSnapshot>,
    /// Client observation task. Dropping the receiver ends this task but not server migration.
    pub task: tokio::task::JoinHandle<Result<(), ClientError>>,
}

/// Full compatibility session catalog response; use the page API for bounded discovery.
pub type SessionList = bcode_session_models::SessionCatalogSnapshot;

/// History returned when attaching to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedSessionHistory {
    /// Bounded current lifecycle records for submissions referenced by this window.
    pub submissions: Vec<bcode_session_models::SubmissionRecord>,
    pub session: SessionSummary,
    pub history: Vec<SessionEvent>,
    pub input_history: Vec<SessionInputHistoryEntry>,
    pub usage_summary: bcode_session_models::SessionUsageSummary,
    pub import_warnings: Vec<SessionImportWarning>,
    pub draft: Option<String>,
    pub runtime_selection: bcode_session_models::SessionRuntimeSelection,
    /// Projection-window metadata when the attach used a semantic projection request.
    pub projection_window: Option<bcode_session_models::ProjectionWindow>,
}

const CLIENT_RUNTIME_ENV_VARS: &[&str] = &[
    "BCODE_OPENAI_API_KEY",
    "OPENAI_API_KEY",
    "BCODE_OPENAI_AUTH_MODE",
    "BCODE_OPENAI_AUTH_PROFILE",
    "BCODE_OPENAI_AUTH_VAULT",
    "BCODE_OPENAI_BASE_URL",
    "OPENAI_BASE_URL",
    "BCODE_OPENAI_MODEL",
    "OPENAI_MODEL",
    "BCODE_OPENAI_MODELS",
    "OPENAI_MODELS",
    "BCODE_OPENAI_DIALECT",
    "OPENAI_DIALECT",
    "BCODE_OPENAI_CODEX_ACCESS_TOKEN",
    "BCODE_OPENAI_CODEX_REFRESH_TOKEN",
    "BCODE_OPENAI_CODEX_ID_TOKEN",
    "BCODE_OPENAI_CODEX_EXPIRES_AT",
    "BCODE_OPENAI_CODEX_ACCOUNT_ID",
    "BCODE_XAI_AUTH_MODE",
    "BCODE_XAI_AUTH_PROFILE",
    "BCODE_XAI_AUTH_VAULT",
    "BCODE_XAI_API_KEY",
    "XAI_API_KEY",
    "BCODE_XAI_BASE_URL",
    "XAI_BASE_URL",
    "BCODE_XAI_MODEL",
    "XAI_MODEL",
    "BCODE_XAI_MODELS",
    "XAI_MODELS",
    "BCODE_BEDROCK_MODEL",
    "BEDROCK_MODEL",
    "BCODE_BEDROCK_MODELS",
    "BEDROCK_MODELS",
    "BCODE_BEDROCK_REGION",
    "BEDROCK_REGION",
    "BCODE_BEDROCK_AWS_PROFILE",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "BCODE_BEDROCK_ENDPOINT_URL",
    "BEDROCK_ENDPOINT_URL",
    "AWS_ENDPOINT_URL_BEDROCK",
    "BCODE_BEDROCK_TRANSPORT",
    "BCODE_BEDROCK_MANTLE_BASE_URL",
    "BCODE_BEDROCK_MANTLE_AUTH_HEADER",
    "BCODE_BEDROCK_FORCE_HTTP1",
    "AWS_BEDROCK_FORCE_HTTP1",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
];

fn resolve_caller_path(path: Option<std::path::PathBuf>) -> std::path::PathBuf {
    resolve_path_from(path, &current_working_directory())
}

fn resolve_path_from(
    path: Option<std::path::PathBuf>,
    caller_cwd: &std::path::Path,
) -> std::path::PathBuf {
    let path = path.map_or_else(
        || caller_cwd.to_path_buf(),
        |path| {
            if path.is_absolute() {
                path
            } else {
                caller_cwd.join(path)
            }
        },
    );
    path.canonicalize().unwrap_or(path)
}

// A remembered environment account is materialized into normalized authentication by
// the auth domain. Do not also transmit other process credentials that could select a
// different account or cause provider-specific routing to infer a different service.
fn caller_provider_environment(
    selected_environment: Option<&str>,
    mut read: impl FnMut(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    if selected_environment.is_some() {
        // The normalized selected context already contains its credential and routing
        // settings. Process overrides from other accounts must not alter either.
        return BTreeMap::new();
    }
    CLIENT_RUNTIME_ENV_VARS
        .iter()
        .filter_map(|name| {
            read(name)
                .filter(|value| !value.trim().is_empty())
                .map(|value| ((*name).to_owned(), value))
        })
        .collect()
}

#[cfg(test)]
mod startup_environment_tests {
    use super::caller_provider_environment;

    #[test]
    fn selected_account_never_reads_or_transmits_other_process_accounts() {
        let env = caller_provider_environment(Some("OPENROUTER_API_KEY"), |_| {
            panic!("selected normalized authentication must not inspect process overrides")
        });
        assert!(env.is_empty());
    }

    #[test]
    fn explicit_configuration_retains_existing_process_environment_behavior() {
        let env = caller_provider_environment(None, |name| match name {
            "OPENAI_API_KEY" => Some("fake-test-key".to_owned()),
            "BCODE_OPENAI_BASE_URL" => Some("https://example.invalid/v1".to_owned()),
            "AWS_SESSION_TOKEN" => Some(" ".to_owned()),
            _ => None,
        });
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("fake-test-key")
        );
        assert_eq!(
            env.get("BCODE_OPENAI_BASE_URL").map(String::as_str),
            Some("https://example.invalid/v1")
        );
        assert!(!env.contains_key("AWS_SESSION_TOKEN"));
    }
}

fn load_current_client_config()
-> Result<(bcode_config::BcodeConfig, bcode_config::ConfigLaunchContext), ClientError> {
    bcode_config::recovery::load_current_config_with_recovery_context().map_err(|_| {
        ClientError::Protocol(
            "Client configuration could not be loaded; daemon defaults were not substituted."
                .to_owned(),
        )
    })
}

fn current_runtime_context() -> Result<ClientRuntimeContext, ClientError> {
    let working_directory = current_working_directory();
    let (config, launch) = load_current_client_config()?;
    let mut context = configured_runtime_context(&config, working_directory)?;
    context.config_launch = Some(Box::new(launch));
    Ok(context)
}

fn configured_runtime_context(
    config: &bcode_config::BcodeConfig,
    working_directory: PathBuf,
) -> Result<ClientRuntimeContext, ClientError> {
    configured_runtime_context_with_auth(config, working_directory, |config, selection| {
        bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution { config, selection },
        ).map_err(|_| ClientError::Protocol(
            "Authentication selection could not be verified. Inspect the selected account, pool membership, and authentication metadata before connecting. No substitute account was selected.".to_owned(),
        ))
    })
}

fn configured_runtime_context_with_auth(
    config: &bcode_config::BcodeConfig,
    working_directory: PathBuf,
    materialize: impl FnOnce(
        &bcode_config::BcodeConfig,
        bcode_config::ResolvedModelSelection,
    ) -> Result<bcode_model::ProviderRequestContext, ClientError>,
) -> Result<ClientRuntimeContext, ClientError> {
    let effective_config_toml =
        Some(bcode_config::encode_effective_config(config).map_err(|_| {
            ClientError::Protocol(
                "Client configuration could not be encoded; daemon defaults were not substituted."
                    .to_owned(),
            )
        })?);
    let resolved = config.resolved_model_selection();
    if resolved.external_auth_binding.is_some() {
        // Transport the selected recipe only. The serving daemon validates its fresh
        // registry/destination and consent before acquiring anything at dispatch.
        let provider_context = bcode_provider_auth::external_auth::recipe(&resolved);
        return Ok(runtime_context_from_selection(
            working_directory,
            effective_config_toml,
            resolved,
            provider_context,
            BTreeMap::new(),
            None,
        ));
    }
    let selected_environment = bcode_provider_auth::startup::selected_environment_for_selection(
        config,
        &resolved,
    )
    .map_err(|_| ClientError::Protocol(
        "The remembered environment connection is inconsistent; reconnect that account. No substitute account was selected.".to_owned(),
    ))?;
    let env = caller_provider_environment(
        selected_environment
            .as_ref()
            .map(|source| source.name.as_str()),
        |name| std::env::var(name).ok(),
    );
    let provider_context = materialize(config, resolved.clone())?;
    let mut context = runtime_context_from_selection(
        working_directory,
        effective_config_toml,
        resolved,
        provider_context,
        env,
        None,
    );
    // A resolved object does not prove that this process's file layers produced it.
    context.config_launch = None;
    Ok(context)
}

fn runtime_context_from_selection(
    working_directory: std::path::PathBuf,
    effective_config_toml: Option<String>,
    resolved: bcode_config::ResolvedModelSelection,
    mut provider_context: bcode_model::ProviderRequestContext,
    process_env: BTreeMap<String, String>,
    launch: Option<bcode_config::ConfigLaunchContext>,
) -> ClientRuntimeContext {
    // Process environment retains its existing precedence, but do not mix credentials
    // from unselected pool candidates into the selected account's environment.
    provider_context.env.extend(process_env.clone());
    let env_keys = provider_context
        .env
        .keys()
        .cloned()
        .map(|key| (key, true))
        .collect();
    ClientRuntimeContext {
        config_launch: launch.map(Box::new),
        working_directory: Some(working_directory),
        effective_config_toml: effective_config_toml.map(Box::new),
        selected_provider_plugin_id: resolved.provider_plugin_id,
        selected_model_id: resolved.model_id,
        requested_model_id: resolved.selected_model_id,
        provider_context,
        process_env,
        interaction_adapters: Vec::new(),
        interaction_controller_versions: std::collections::BTreeSet::new(),
        env_keys,
    }
}

#[cfg(test)]
mod runtime_context_auth_tests {
    use super::*;

    #[test]
    fn external_client_selection_transports_recipe_without_materialization() {
        let mut config = bcode_config::BcodeConfig::default();
        config.model.provider_plugin_id = Some("synthetic.provider".into());
        config.model.model_id = Some("synthetic-model".into());
        config.model.external_auth_binding = Some("ab".repeat(32));
        config
            .model
            .settings
            .insert("dialect".into(), "synthetic".into());
        config
            .model
            .settings
            .insert("base_url".into(), "https://example.invalid/v1".into());
        let context = configured_runtime_context_with_auth(
            &config,
            PathBuf::from("/synthetic-workspace"),
            |_, _| panic!("external selections must not acquire client-side credentials"),
        )
        .unwrap();
        assert_eq!(context.provider_context.settings, config.model.settings);
        assert_eq!(
            context.provider_context.external_auth_binding,
            config.model.external_auth_binding
        );
        assert_eq!(
            context.selected_provider_plugin_id.as_deref(),
            Some("synthetic.provider")
        );
        assert_eq!(
            context.selected_model_id.as_deref(),
            Some("synthetic-model")
        );
        assert!(context.provider_context.auth.is_none());
        assert_eq!(context.provider_context.auth_candidates, []);
        assert!(context.provider_context.env.is_empty());
        assert!(context.process_env.is_empty());
        assert!(context.env_keys.is_empty());
        // The public constructor also succeeds without any registered declaration,
        // consent store, source file, or credential present on this client.
        let actual =
            configured_runtime_context(&config, PathBuf::from("/synthetic-workspace")).unwrap();
        assert_eq!(actual.provider_context, context.provider_context);
    }

    #[test]
    fn provider_validation_decode_preserves_negative_result_and_redacts_errors() {
        let result = decode_provider_validation(&PluginServiceResponse {
            payload: br#"{"valid":false}"#.to_vec(),
            error: None,
        })
        .unwrap();
        assert!(!result.valid);
        for response in [
            PluginServiceResponse {
                payload: b"secret-token-invalid-json".to_vec(),
                error: None,
            },
            PluginServiceResponse {
                payload: Vec::new(),
                error: Some(bcode_ipc::PluginServiceError {
                    code: "secret-token".to_owned(),
                    message: "secret-token".to_owned(),
                }),
            },
        ] {
            let error = decode_provider_validation(&response).unwrap_err();
            assert!(!error.to_string().contains("secret-token"));
        }
    }

    #[test]
    fn single_account_selection_does_not_infer_a_pool_from_chatgpt_scheme() {
        let mut config = bcode_config::BcodeConfig::default();
        config.model.auth_profile = Some("custom-account".to_owned());
        config.auth.profiles.insert(
            "custom-account".to_owned(),
            bcode_config::AuthProfileConfig {
                backend: "env".to_owned(),
                scheme: Some("chatgpt".to_owned()),
                settings: BTreeMap::from([("provider".to_owned(), "openai".to_owned())]),
                ..Default::default()
            },
        );
        let context = bcode_provider_auth::resolve_provider_request_context_with_resolver(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection: config.resolved_model_selection(),
            },
            &bcode_config::RuntimeAuthSubscriptions::default(),
            |_, _| bcode_provider_auth::ResolvedProviderAuth::default(),
        );
        assert_eq!(context.auth_profile.as_deref(), Some("custom-account"));
        assert!(context.auth_pool.is_none());
        assert_eq!(
            context.auth_candidates,
            [] as [bcode_model::ProviderAuthCandidate; 0]
        );
    }

    #[tokio::test]
    async fn invalid_runtime_context_blocks_connection_before_transport() {
        let mut client = BcodeClient::new(default_endpoint());
        client.runtime_context_error = Some("Configuration unavailable".to_owned());
        assert!(
            matches!(client.connect("test").await, Err(ClientError::Protocol(message)) if message == "Configuration unavailable")
        );
        let explicit = client.with_runtime_context(Some(ClientRuntimeContext::default()));
        assert!(explicit.runtime_context_error.is_none());
    }

    #[test]
    fn selected_account_and_credentials_survive_client_adaptation_together() {
        let auth = bcode_model::ProviderAuthContext {
            profile: Some("preferred-account".to_owned()),
            credentials: BTreeMap::from([(
                "token".to_owned(),
                bcode_model::ProviderAuthCredential {
                    value: "preferred-token".to_owned(),
                    source: None,
                },
            )]),
            ..Default::default()
        };
        let provider_context = bcode_model::ProviderRequestContext {
            auth_profile: Some("preferred-account".to_owned()),
            auth: Some(auth.clone()),
            env: BTreeMap::from([("SELECTED".to_owned(), "selected-value".to_owned())]),
            auth_candidates: vec![bcode_model::ProviderAuthCandidate {
                profile: Some("other-account".to_owned()),
                auth: bcode_model::ProviderAuthContext::default(),
                env: BTreeMap::from([("OTHER_TOKEN".to_owned(), "other-value".to_owned())]),
            }],
            ..Default::default()
        };
        let process_env = BTreeMap::from([("SHELL_SETTING".to_owned(), "shell-value".to_owned())]);
        let context = runtime_context_from_selection(
            ".".into(),
            None,
            bcode_config::ResolvedModelSelection {
                auth_profile: Some("original-primary".to_owned()),
                ..Default::default()
            },
            provider_context,
            process_env.clone(),
            None,
        );
        assert_eq!(
            context.provider_context.auth_profile.as_deref(),
            Some("preferred-account")
        );
        assert_eq!(context.provider_context.auth, Some(auth));
        assert!(!context.provider_context.env.contains_key("OTHER_TOKEN"));
        assert!(!context.env_keys.contains_key("OTHER_TOKEN"));
        assert_eq!(context.process_env, process_env);
        assert!(!context.process_env.contains_key("SELECTED"));
    }

    #[test]
    fn explicit_shell_values_keep_precedence_without_changing_account_identity() {
        let context = runtime_context_from_selection(
            ".".into(),
            None,
            bcode_config::ResolvedModelSelection::default(),
            bcode_model::ProviderRequestContext {
                auth_profile: Some("account".to_owned()),
                env: BTreeMap::from([("SETTING".to_owned(), "profile-value".to_owned())]),
                ..Default::default()
            },
            BTreeMap::from([("SETTING".to_owned(), "shell-value".to_owned())]),
            None,
        );
        assert_eq!(context.provider_context.env["SETTING"], "shell-value");
        assert_eq!(
            context.provider_context.auth_profile.as_deref(),
            Some("account")
        );
    }
}

fn decode_provider_validation(
    response: &PluginServiceResponse,
) -> Result<bcode_model::ValidateConfigResponse, ClientError> {
    if response.error.is_some() {
        return Err(ClientError::Protocol(
            "Provider configuration validation failed.".to_owned(),
        ));
    }
    serde_json::from_slice(&response.payload).map_err(|_| {
        ClientError::Protocol(
            "Provider returned an incompatible configuration validation response.".to_owned(),
        )
    })
}

impl From<ErrorResponse> for ClientError {
    fn from(value: ErrorResponse) -> Self {
        Self::Server {
            code: value.code,
            message: value.message,
        }
    }
}

/// Compatibility export for the session-owned message acceptance result.
pub use bcode_session_models::{
    MessageAcceptance, SessionCatalogCursor, SessionCatalogPage, SessionCatalogQuery,
    SessionDiscoveryScope,
};

const fn decode_message_acceptance(
    response: &ResponsePayload,
) -> Result<MessageAcceptance, ClientError> {
    match response {
        ResponsePayload::MessageAccepted {
            queued,
            queue_position,
        } => Ok(MessageAcceptance {
            queued: *queued,
            queue_position: *queue_position,
            disposition: bcode_session_models::MessageAcceptanceDisposition::StartedTurn,
        }),
        ResponsePayload::MessageAcceptedWithDisposition {
            queued,
            queue_position,
            disposition,
        } => Ok(MessageAcceptance {
            queued: *queued,
            queue_position: *queue_position,
            disposition: *disposition,
        }),
        ResponsePayload::MessageSent => Ok(MessageAcceptance::sent()),
        _ => Err(ClientError::UnexpectedResponse),
    }
}

fn normalize_discovery_scope(
    scope: SessionDiscoveryScope,
) -> Result<SessionDiscoveryScope, ClientError> {
    match scope {
        SessionDiscoveryScope::WorkingDirectory(path) => std::path::absolute(path)
            .map(SessionDiscoveryScope::WorkingDirectory)
            .map_err(|_| ClientError::Protocol("cannot resolve catalog working directory".into())),
        SessionDiscoveryScope::AllWorkingDirectories => Ok(scope),
    }
}

fn decode_scoped_session_list(response: ResponsePayload) -> Result<SessionList, ClientError> {
    match response {
        ResponsePayload::SessionList {
            sessions,
            catalog_status,
            catalog_sources,
            catalog_revision,
        } => Ok(SessionList {
            sessions,
            catalog_status,
            catalog_sources,
            catalog_revision,
        }),
        _ => Err(ClientError::UnexpectedResponse),
    }
}

mod account_lifecycle;
mod activity_watch;
/// Tools that run in this application's process and are offered to daemon sessions.
pub mod client_tools;
pub mod lifecycle;
mod presence;
mod request_lanes;
pub mod session_feed;

pub use account_lifecycle::AccountLifecycleClient;
pub use presence::DaemonPresence;

/// Client configured for a local Bcode server endpoint.
#[derive(Debug, Clone)]
pub struct BcodeClient {
    explicit_daemon_target: Option<bcode_daemon_lifecycle::DaemonTarget>,
    expected_state_location: Option<bcode_config::StateLocationId>,
    lifecycle_state_location: Option<bcode_config::StateLocation>,
    lifecycle_scope_id: Option<String>,
    endpoint: IpcEndpoint,
    runtime_context: Option<ClientRuntimeContext>,
    runtime_context_error: Option<String>,
    daemon_availability: DaemonAvailability,
    connect_timeout: Duration,
    startup_timeout: Duration,
    startup_gate: Arc<tokio::sync::Mutex<()>>,
    request_lanes: Arc<request_lanes::RequestLanes>,
    activity_watches: Arc<activity_watch::ActivityWatches>,
    command_invocations: command_control::Controls,
    contextual_invocations: contextual::Controls,
    request_timeout: Duration,
    presence: presence::Presence,
}

/// Daemon availability policy used by client connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAvailability {
    /// Require an already-running daemon and return transport errors directly.
    RequireRunning,
    /// Start the daemon when recoverable IPC failures indicate it is unavailable.
    AutoStart,
}

/// Event-driven session catalog watcher.
#[derive(Debug)]
pub struct SessionCatalogWatcher {
    connection: ClientConnection,
    last_revision: u64,
    scope: SessionDiscoveryScope,
}

impl SessionCatalogWatcher {
    /// Return the initial catalog snapshot after subscribing to updates.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn initial_snapshot(&mut self) -> Result<SessionList, ClientError> {
        let snapshot = self
            .connection
            .list_sessions_with_scope(self.scope.clone())
            .await?;
        self.last_revision = snapshot.catalog_revision;
        Ok(snapshot)
    }

    /// Wait for invalidation without fetching or accumulating catalog rows.
    ///
    /// # Errors
    /// Returns a transport error if the subscription closes.
    pub async fn next_revision(&mut self) -> Result<u64, ClientError> {
        loop {
            if let Event::SessionCatalogUpdated { revision } = self.connection.recv_event().await?
                && revision > self.last_revision
            {
                self.last_revision = revision;
                return Ok(revision);
            }
        }
    }

    /// Wait for the next catalog revision and fetch its snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon connection fails or listing fails.
    pub async fn next_snapshot(&mut self) -> Result<SessionList, ClientError> {
        loop {
            match self.connection.recv_event().await? {
                Event::SessionCatalogUpdated { revision } if revision > self.last_revision => {
                    let snapshot = self
                        .connection
                        .list_sessions_with_scope(self.scope.clone())
                        .await?;
                    self.last_revision = snapshot.catalog_revision.max(revision);
                    return Ok(snapshot);
                }
                Event::SessionCatalogUpdated { .. }
                | Event::Session(_)
                | Event::SessionLive(_)
                | Event::RuntimeWork(_)
                | Event::Workflow(_)
                | Event::SessionViewResyncRequired { .. }
                | Event::ClientToolInvocation(_)
                | Event::ClientToolCancelled { .. }
                | Event::ClientToolClaimLost { .. }
                | Event::DaemonShutdown { .. } => {}
            }
        }
    }
}

/// Session update received by a long-lived watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWatchEvent {
    /// Durable session event.
    Durable(Box<SessionEvent>),
    /// Ephemeral live session event.
    Live(Box<bcode_session_models::SessionLiveEvent>),
    /// The daemon requires this watcher to replace its view from bounded state.
    ResyncRequired,
}

/// Event-driven session watcher initialized with bounded recent history.
#[derive(Debug)]
pub struct SessionWatcher {
    connection: ClientConnection,
    session_id: SessionId,
    initial: Option<AttachedSessionHistory>,
}

impl SessionWatcher {
    const fn initial_session_id(&self) -> SessionId {
        self.session_id
    }

    /// Take the bounded initial session state captured while subscribing.
    #[must_use]
    pub const fn take_initial(&mut self) -> Option<AttachedSessionHistory> {
        self.initial.take()
    }

    /// Observe the terminal outcome of one exact turn, including bounded initial history.
    ///
    /// Callers should subscribe before submitting new work. Missing historical outcomes are
    /// not inferred from session idleness. Timeout does not cancel or resubmit the turn.
    ///
    /// # Errors
    ///
    /// Returns a transport error, a timeout, or a protocol error when the view requires
    /// resynchronization. Such errors do not establish whether the turn completed.
    pub async fn wait_for_turn_outcome(
        &mut self,
        turn_id: &str,
        timeout: Duration,
    ) -> Result<bcode_session_models::ModelTurnOutcome, ClientError> {
        if let Some(initial) = &self.initial {
            for event in &initial.history {
                if event.session_id == self.session_id
                    && let Some(outcome) = matching_turn_outcome(event, turn_id)
                {
                    return Ok(outcome);
                }
            }
        }
        tokio::time::timeout(timeout, async {
            loop {
                match self.next_event().await? {
                    SessionWatchEvent::Durable(event) => {
                        if event.session_id == self.session_id
                            && let Some(outcome) = matching_turn_outcome(&event, turn_id)
                        {
                            return Ok(outcome);
                        }
                    }
                    SessionWatchEvent::Live(_) => {}
                    SessionWatchEvent::ResyncRequired => {
                        return Err(ClientError::Protocol(
                            "turn outcome observation requires resynchronization".to_string(),
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| ClientError::RequestTimeout { timeout })?
    }

    /// Recover a recent canonical terminal outcome, then observe the subscribed stream.
    ///
    /// Reads at most one history page; older outcomes outside that page remain unknown.
    /// The timeout bounds both the history request and live observation. This never
    /// submits or cancels work.
    ///
    /// # Errors
    /// Returns transport, history, protocol, resynchronization or timeout errors.
    pub async fn recover_and_wait_for_turn_outcome(
        &mut self,
        turn_id: &str,
        timeout: Duration,
    ) -> Result<bcode_session_models::ModelTurnOutcome, ClientError> {
        tokio::time::timeout(timeout, async {
            let response = self
                .connection
                .send_request(Request::SessionHistoryPage {
                    session_id: self.session_id,
                    query: SessionHistoryQuery {
                        cursor: None,
                        limit: bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS,
                        direction: bcode_session_models::SessionHistoryDirection::Backward,
                    },
                })
                .await?;
            let ResponsePayload::SessionHistoryPage { page } = response else {
                return Err(ClientError::UnexpectedResponse);
            };
            if page.session_id != self.session_id {
                return Err(ClientError::Protocol(
                    "turn history session identity mismatch".to_owned(),
                ));
            }
            for event in &page.events {
                if event.session_id == self.session_id
                    && let Some(outcome) = matching_turn_outcome(event, turn_id)
                {
                    return Ok(outcome);
                }
            }
            self.wait_for_turn_outcome(turn_id, timeout).await
        })
        .await
        .map_err(|_| ClientError::RequestTimeout { timeout })?
    }

    /// Wait for the next durable or live session event.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon connection closes or the event cannot be decoded.
    pub async fn next_event(&mut self) -> Result<SessionWatchEvent, ClientError> {
        loop {
            match self.connection.recv_event().await? {
                Event::Session(event) | Event::RuntimeWork(event) => {
                    return Ok(SessionWatchEvent::Durable(Box::new(event)));
                }
                Event::SessionLive(event) => {
                    return Ok(SessionWatchEvent::Live(Box::new(event)));
                }
                Event::SessionViewResyncRequired {
                    session_id: required,
                } if required == self.initial_session_id() => {
                    return Ok(SessionWatchEvent::ResyncRequired);
                }
                Event::SessionCatalogUpdated { .. }
                | Event::Workflow(_)
                | Event::SessionViewResyncRequired { .. }
                | Event::ClientToolInvocation(_)
                | Event::ClientToolCancelled { .. }
                | Event::ClientToolClaimLost { .. }
                | Event::DaemonShutdown { .. } => {}
            }
        }
    }
}

fn matching_turn_outcome(
    event: &SessionEvent,
    expected: &str,
) -> Option<bcode_session_models::ModelTurnOutcome> {
    match &event.kind {
        bcode_session_models::SessionEventKind::ModelTurnFinished {
            turn_id, outcome, ..
        } if turn_id == expected => Some(*outcome),
        _ => None,
    }
}

/// Event-driven runtime-work watcher.
#[derive(Debug)]
pub struct RuntimeWorkWatcher {
    connection: ClientConnection,
}

impl RuntimeWorkWatcher {
    /// Wait for the next runtime-work lifecycle event.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon connection closes or the event cannot be decoded.
    pub async fn next_event(&mut self) -> Result<SessionEvent, ClientError> {
        loop {
            match self.connection.recv_event().await? {
                Event::RuntimeWork(event) => return Ok(event),
                Event::Session(_)
                | Event::SessionLive(_)
                | Event::Workflow(_)
                | Event::SessionViewResyncRequired { .. }
                | Event::SessionCatalogUpdated { .. }
                | Event::ClientToolInvocation(_)
                | Event::ClientToolCancelled { .. }
                | Event::ClientToolClaimLost { .. }
                | Event::DaemonShutdown { .. } => {}
            }
        }
    }
}

/// Event-driven workflow-run watcher.
#[derive(Debug)]
pub struct WorkflowRunWatcher {
    connection: ClientConnection,
    sequence: bcode_workflow_view_models::WorkflowLiveSequence,
}

/// Portable workflow notification outcome, retained here for source compatibility.
pub use bcode_workflow::WorkflowRunWatchEvent;

impl bcode_workflow::WorkflowRunObservationApplication for BcodeClient {
    type Error = ClientError;
    type Subscription = WorkflowRunWatcher;

    async fn watch_workflow_runs(&self) -> Result<Self::Subscription, Self::Error> {
        Self::watch_workflow_runs(self).await
    }
}

impl bcode_workflow::WorkflowRunSubscription for WorkflowRunWatcher {
    type Error = ClientError;

    async fn next_event(&mut self) -> Result<WorkflowRunWatchEvent, Self::Error> {
        Self::next_event(self).await
    }
}

impl WorkflowRunWatcher {
    /// Wait for the next workflow canonical-state notification.
    ///
    /// Transport loss reconnects through the configured daemon acquisition path and returns
    /// `ResyncRequired`, even when the replacement daemon has no new events. Callers must
    /// refetch bounded canonical state; reconnecting does not replay missed notifications.
    ///
    /// # Errors
    ///
    /// Returns an error when reconnection or subscription fails, or an event cannot be decoded.
    pub async fn next_event(&mut self) -> Result<WorkflowRunWatchEvent, ClientError> {
        loop {
            let received = match self.connection.recv_event_without_reconnect().await {
                Ok(event) => event,
                Err(error)
                    if (error.is_daemon_unavailable() || error.is_daemon_stopped())
                        && self.connection.reconnect_client.is_some() =>
                {
                    // A stopped daemon is waited for inside the reconnect, not started.
                    self.connection.restore_state.workflow_runs = false;
                    self.connection.reconnect_and_restore().await?;
                    let after_sequence = self.connection.subscribe_workflow_runs().await?;
                    self.sequence =
                        bcode_workflow_view_models::WorkflowLiveSequence::from_last_observed(
                            after_sequence,
                        );
                    return Ok(WorkflowRunWatchEvent::ResyncRequired);
                }
                Err(error) => return Err(error),
            };
            let event = match received {
                Event::Workflow(event) => event,
                Event::Session(_)
                | Event::SessionLive(_)
                | Event::RuntimeWork(_)
                | Event::SessionViewResyncRequired { .. }
                | Event::SessionCatalogUpdated { .. }
                | Event::ClientToolInvocation(_)
                | Event::ClientToolCancelled { .. }
                | Event::ClientToolClaimLost { .. }
                | Event::DaemonShutdown { .. } => continue,
            };
            match self.sequence.observe(&event) {
                bcode_workflow_view_models::WorkflowLiveEventDisposition::Refetch => {
                    return Ok(WorkflowRunWatchEvent::Changed(event));
                }
                bcode_workflow_view_models::WorkflowLiveEventDisposition::Duplicate => {}
                bcode_workflow_view_models::WorkflowLiveEventDisposition::UnsupportedVersion => {
                    return Ok(WorkflowRunWatchEvent::UnsupportedVersion {
                        version: event.version,
                    });
                }
                bcode_workflow_view_models::WorkflowLiveEventDisposition::Gap => {
                    let after_sequence = self.sequence.last_observed().unwrap_or(0);
                    let page = self
                        .connection
                        .workflow_live_event_catch_up(after_sequence, 256)
                        .await?;
                    if page.resync_required {
                        return Ok(WorkflowRunWatchEvent::ResyncRequired);
                    }
                    for caught_up in page.events {
                        match self.sequence.observe(&caught_up) {
                            bcode_workflow_view_models::WorkflowLiveEventDisposition::Refetch
                            | bcode_workflow_view_models::WorkflowLiveEventDisposition::Duplicate => {}
                            bcode_workflow_view_models::WorkflowLiveEventDisposition::Gap => {
                                return Ok(WorkflowRunWatchEvent::ResyncRequired);
                            }
                            bcode_workflow_view_models::WorkflowLiveEventDisposition::UnsupportedVersion => {
                                return Ok(WorkflowRunWatchEvent::UnsupportedVersion {
                                    version: caught_up.version,
                                });
                            }
                        }
                    }
                    return Ok(WorkflowRunWatchEvent::Changed(event));
                }
            }
        }
    }
}

fn configured_request_timeout() -> Duration {
    bcode_config::load_config().map_or(DEFAULT_CLIENT_IPC_REQUEST_TIMEOUT, |config| {
        Duration::from_secs(config.client.request_timeout_secs)
    })
}

impl bcode_session_models::SessionCompactionRecoveryDiscoveryApplication for BcodeClient {
    async fn prepare_session_compaction_recovery(
        &self,
        request: bcode_session_models::SessionCompactionRecoveryDiscoveryRequest,
    ) -> Result<
        bcode_session_models::SessionCompactionRecoveryPreparation,
        bcode_session_models::SessionApplicationFailure,
    > {
        let mut connection = self
            .connect("bcode-compaction-recovery-prepare")
            .await
            .map_err(session_application_failure)?;
        match connection
            .send_request(Request::PrepareSessionCompactionRecovery { request })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::SessionCompactionRecoveryPrepared { preparation } => Ok(preparation),
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }
}

impl bcode_session_models::SessionCompactionRestartApplication for BcodeClient {
    type CompactionOperation = ClientSessionCompactionOperation;

    async fn begin_session_compaction_restart(
        &self,
        request: bcode_session_models::SessionCompactionRestartRequest,
    ) -> Result<Self::CompactionOperation, bcode_session_models::SessionApplicationFailure> {
        request
            .validate()
            .map_err(|message| session_application_failure(ClientError::Protocol(message)))?;
        let mut connection = self
            .connect("bcode-compaction-restart")
            .await
            .map_err(session_application_failure)?;
        let request_id = connection.next_request_id;
        connection.next_request_id += 1;
        let envelope = request_envelope(request_id, &Request::RestartSessionCompaction { request })
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        send_envelope(&mut connection.stream, &envelope)
            .await
            .map_err(ClientError::from)
            .map_err(session_application_failure)?;
        let deadline = tokio::time::Instant::now() + connection.request_timeout;
        loop {
            let envelope = tokio::time::timeout_at(deadline, recv_envelope(&mut connection.stream))
                .await
                .map_err(|_| {
                    session_application_failure(ClientError::RequestTimeout {
                        timeout: connection.request_timeout,
                    })
                })?
                .map_err(ClientError::from)
                .map_err(session_application_failure)?;
            if envelope.kind != EnvelopeKind::Response || envelope.request_id != request_id {
                continue;
            }
            match decode_response(&envelope.payload)
                .map_err(ClientError::from)
                .map_err(session_application_failure)?
            {
                Response::Ok(ResponsePayload::SessionCompactionAccepted) => {
                    return Ok(ClientSessionCompactionOperation {
                        connection,
                        request_id,
                    });
                }
                Response::Err(error) => return Err(session_application_failure(error.into())),
                Response::Ok(_) => {
                    return Err(session_application_failure(ClientError::UnexpectedResponse));
                }
            }
        }
    }
}

impl BcodeClient {
    /// Release idle request connections shared by this client and its clones.
    ///
    /// In-flight requests and explicit event watches are unchanged. Useful before
    /// an idle-only daemon stop; this does not establish daemon quiescence.
    pub fn release_idle_connections(&self) {
        self.request_lanes.clear_idle();
    }

    /// Construct an independent consumer for an explicitly verified running daemon.
    ///
    /// Configuration and authentication are resolved from the supplied configuration, not
    /// daemon defaults. This client never launches the consumer executable as a daemon,
    /// even if its availability policy is later changed. Start the selected Bcode artifact
    /// separately using its supported lifecycle command before verifying the target.
    ///
    /// # Errors
    /// Rejects non-absolute/nonexistent working directories, a different process authentication
    /// state/configuration scope, and unverifiable configuration or authentication selections.
    /// Select `BCODE_STATE_DIR` and `XDG_CONFIG_HOME` before launching this consumer process.
    /// Construction does not admit session work.
    pub fn for_daemon(
        target: bcode_daemon_lifecycle::DaemonTarget,
        config: &bcode_config::BcodeConfig,
        working_directory: PathBuf,
    ) -> Result<Self, ClientError> {
        if !working_directory.is_absolute() || !working_directory.is_dir() {
            return Err(ClientError::Protocol(
                "consumer working directory must be an existing absolute directory".into(),
            ));
        }
        let caller_scope = bcode_config::runtime_scope_id(
            &bcode_config::default_state_dir(),
            &bcode_config::default_config_dir(),
        );
        if caller_scope != target.state_scope_id() {
            return Err(ClientError::Protocol("consumer authentication state/configuration scope differs from the selected daemon; select BCODE_STATE_DIR and XDG_CONFIG_HOME explicitly before process launch".into()));
        }
        target
            .verify_executable()
            .map_err(|error| ClientError::IncompatibleDaemon {
                message: error.to_string(),
            })?;
        let context = configured_runtime_context(config, working_directory)?;
        let mut client = Self::new(target.endpoint().clone());
        client.runtime_context = Some(context);
        client.request_timeout = Duration::from_secs(config.client.request_timeout_secs);
        client.explicit_daemon_target = Some(target);
        Ok(client)
    }

    /// Create a client that connects to the default endpoint.
    #[must_use]
    pub fn default_endpoint() -> Self {
        Self::default_endpoint_with_context(current_runtime_context())
    }

    fn default_endpoint_with_context(context: Result<ClientRuntimeContext, ClientError>) -> Self {
        // Capture the same process-selected root used by default endpoint routing once.
        // Failed validation retains no authority rather than substituting another location.
        let lifecycle_state_location = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(bcode_config::default_state_dir()),
                profile: None,
            },
        )
        .ok()
        .map(|locations| locations.primary().clone());
        let (runtime_context, runtime_context_error) = match context {
            Ok(context) => (Some(context), None),
            Err(error) => (None, Some(error.to_string())),
        };
        Self {
            explicit_daemon_target: None,
            expected_state_location: None,
            lifecycle_scope_id: lifecycle_state_location.as_ref().map(|location| {
                bcode_config::runtime_scope_id(location.root(), &bcode_config::default_config_dir())
            }),
            lifecycle_state_location,
            endpoint: default_endpoint(),
            runtime_context,
            runtime_context_error,
            daemon_availability: DaemonAvailability::AutoStart,
            connect_timeout: DEFAULT_CLIENT_CONNECT_TIMEOUT,
            startup_timeout: DEFAULT_CLIENT_DAEMON_START_TIMEOUT,
            startup_gate: Arc::new(tokio::sync::Mutex::new(())),
            request_lanes: Arc::default(),
            activity_watches: Arc::default(),
            command_invocations: command_control::Controls::default(),
            contextual_invocations: contextual::Controls::default(),
            request_timeout: configured_request_timeout(),
            presence: presence::Presence::default(),
        }
    }

    /// Create a client for a specific endpoint.
    #[must_use]
    pub fn new(endpoint: IpcEndpoint) -> Self {
        Self {
            explicit_daemon_target: None,
            expected_state_location: None,
            lifecycle_state_location: None,
            lifecycle_scope_id: None,
            endpoint,
            runtime_context: None,
            runtime_context_error: None,
            daemon_availability: DaemonAvailability::RequireRunning,
            connect_timeout: DEFAULT_CLIENT_CONNECT_TIMEOUT,
            startup_timeout: DEFAULT_CLIENT_DAEMON_START_TIMEOUT,
            startup_gate: Arc::new(tokio::sync::Mutex::new(())),
            request_lanes: Arc::default(),
            activity_watches: Arc::default(),
            command_invocations: command_control::Controls::default(),
            contextual_invocations: contextual::Controls::default(),
            request_timeout: DEFAULT_CLIENT_IPC_REQUEST_TIMEOUT,
            presence: presence::Presence::default(),
        }
    }

    /// Create a client for an already-running server at a resolved durable location.
    ///
    /// Handshake and status verification retain this identity across connections without
    /// consulting process state. Automatic daemon launch is disabled for this client,
    /// including after availability policy changes: its host owns scoped server startup.
    #[must_use]
    pub fn for_state_location(
        endpoint: IpcEndpoint,
        location: &bcode_config::StateLocation,
    ) -> Self {
        let mut client = Self::new(endpoint);
        client.expected_state_location = Some(location.id().clone());
        client.lifecycle_state_location = Some(location.clone());
        client.lifecycle_scope_id = Some(location.id().as_str().to_owned());
        client
    }

    /// Attach a client-supplied runtime context to future connections.
    #[must_use]
    pub fn with_runtime_context(mut self, runtime_context: Option<ClientRuntimeContext>) -> Self {
        self.reset_request_lanes();
        self.runtime_context = runtime_context;
        self.runtime_context_error = None;
        self
    }

    /// Opt in to renderer-neutral controller contracts on future connections.
    ///
    /// An empty set is the default. Unknown versions do not establish support, and these
    /// declarations never create producer/schema adapters for opaque exchange resolution.
    #[must_use]
    pub fn with_interaction_controller_versions(
        mut self,
        versions: std::collections::BTreeSet<u32>,
    ) -> Self {
        self.reset_request_lanes();
        self.runtime_context
            .get_or_insert_default()
            .interaction_controller_versions = versions;
        self
    }

    /// Attach renderer interaction adapters to future connections.
    #[must_use]
    pub fn with_interaction_adapters(
        mut self,
        interaction_adapters: Vec<
            bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability,
        >,
    ) -> Self {
        self.reset_request_lanes();
        let context = self.runtime_context.get_or_insert_default();
        context.interaction_adapters = interaction_adapters;
        self
    }

    /// Add an interaction adapter to future connections while retaining existing runtime context.
    #[must_use]
    pub fn with_interaction_adapter(
        mut self,
        interaction_adapter: bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability,
    ) -> Self {
        self.reset_request_lanes();
        self.runtime_context
            .get_or_insert_default()
            .interaction_adapters
            .push(interaction_adapter);
        self
    }

    /// Configure the maximum wait for one transport connection and verified handshake.
    #[must_use]
    pub const fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// Configure the maximum wait for daemon lifecycle startup.
    #[must_use]
    pub const fn with_startup_timeout(mut self, startup_timeout: Duration) -> Self {
        self.startup_timeout = startup_timeout;
        self
    }

    /// Configure the maximum wait for application IPC responses.
    #[must_use]
    pub const fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Return the configured connection and handshake timeout.
    #[must_use]
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Return the configured daemon startup timeout.
    #[must_use]
    pub const fn startup_timeout(&self) -> Duration {
        self.startup_timeout
    }

    /// Return the configured application request timeout.
    #[must_use]
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Configure daemon availability behavior for future connections.
    #[must_use]
    pub const fn with_daemon_availability(
        mut self,
        daemon_availability: DaemonAvailability,
    ) -> Self {
        self.daemon_availability = daemon_availability;
        self
    }

    /// The daemon as this client last saw it: live, or dormant after it said it stopped.
    #[must_use]
    pub fn daemon_presence(&self) -> DaemonPresence {
        self.presence.current()
    }

    /// Return once the daemon is live. At once unless it said it stopped; then this waits,
    /// sending nothing and starting nothing, until real work starts it again, through this
    /// client or another process of this build (noticed from its endpoint appearing). Watchers
    /// call this instead of reconnecting, which would start a daemon nobody needs.
    pub async fn daemon_live(&self) {
        let endpoint = self.endpoint.as_unix_socket().map(Path::to_path_buf);
        self.presence
            .live(endpoint.as_deref(), || async {
                // A daemon that just bound its endpoint may still be starting.
                for _ in 0..DAEMON_PROBE_ATTEMPTS {
                    if self
                        .connect_with_deadline("bcode-daemon-presence")
                        .await
                        .is_ok()
                    {
                        return true;
                    }
                    tokio::time::sleep(DAEMON_PROBE_DELAY).await;
                }
                false
            })
            .await;
    }

    /// Ensure a compatible local daemon is available when auto-start is enabled.
    ///
    /// # Errors
    ///
    /// Returns an error when daemon acquisition fails or this client is configured
    /// to require an already-running daemon.
    pub async fn ensure_daemon_available(&self) -> Result<(), ClientError> {
        if self.explicit_daemon_target.is_some()
            || self.daemon_availability == DaemonAvailability::RequireRunning
            || self.expected_state_location.is_some()
        {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.startup_timeout;
        let coordination_started = std::time::Instant::now();
        let _startup_guard = tokio::time::timeout_at(deadline, self.startup_gate.lock())
            .await
            .map_err(|_| ClientError::DaemonStartupTimeout {
                timeout: self.startup_timeout,
            })?;
        tracing::debug!(
            target: "bcode_client::startup",
            elapsed_us = coordination_started.elapsed().as_micros(),
            "client startup gate acquired"
        );
        if tokio::time::timeout_at(
            deadline,
            self.connect_with_deadline("bcode-daemon-availability"),
        )
        .await
        .map_err(|_| ClientError::DaemonStartupTimeout {
            timeout: self.startup_timeout,
        })?
        .is_ok()
        {
            return Ok(());
        }
        tokio::time::timeout_at(
            deadline,
            ensure_daemon_running_with_budget(
                &EnsureDaemonOptions {
                    endpoint: self.endpoint.clone(),
                    quiet: true,
                    log_path: bcode_daemon_lifecycle::default_daemon_log_path(),
                },
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            ),
        )
        .await
        .map_err(|_| ClientError::DaemonStartupTimeout {
            timeout: self.startup_timeout,
        })??;
        Ok(())
    }

    /// Create an event-driven session catalog watcher.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the subscription.
    pub async fn watch_session_catalog(&self) -> Result<SessionCatalogWatcher, ClientError> {
        self.watch_session_catalog_with_scope(SessionDiscoveryScope::WorkingDirectory(
            current_working_directory(),
        ))
        .await
    }

    /// Subscribe to catalog invalidation for an explicit discovery selection.
    ///
    /// # Errors
    /// Returns transport or subscription errors.
    pub async fn watch_session_catalog_with_scope(
        &self,
        scope: SessionDiscoveryScope,
    ) -> Result<SessionCatalogWatcher, ClientError> {
        let scope = normalize_discovery_scope(scope)?;
        let mut connection = self.connect("bcode-session-catalog").await?;
        connection.subscribe_catalog_updates().await?;
        Ok(SessionCatalogWatcher {
            connection,
            last_revision: 0,
            scope,
        })
    }

    /// Create an event-driven session watcher with bounded recent history.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the attachment.
    pub async fn watch_session(
        &self,
        session_id: SessionId,
        history_limit: usize,
    ) -> Result<SessionWatcher, ClientError> {
        let mut connection = self.connect("bcode-session-view").await?;
        let initial = connection
            .attach_session_recent_with_input_history(session_id, history_limit)
            .await?;
        Ok(SessionWatcher {
            connection,
            session_id,
            initial: Some(initial),
        })
    }

    /// Create an event-driven session watcher with a bounded semantic projection window.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the attachment.
    pub async fn watch_session_projection_window(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<SessionWatcher, ClientError> {
        let mut connection = self.connect("bcode-session-view").await?;
        let initial = connection
            .attach_session_projection_window_with_input_history(session_id, request)
            .await?;
        Ok(SessionWatcher {
            connection,
            session_id,
            initial: Some(initial),
        })
    }

    /// Create an event-driven runtime-work watcher for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the subscription.
    pub async fn watch_runtime_work(
        &self,
        session_id: SessionId,
    ) -> Result<RuntimeWorkWatcher, ClientError> {
        let mut connection = self.connect("bcode-runtime-work").await?;
        connection.subscribe_runtime_work(session_id).await?;
        Ok(RuntimeWorkWatcher { connection })
    }

    /// Create an event-driven watcher for workflow-run canonical-state notifications.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the subscription.
    pub async fn watch_workflow_runs(&self) -> Result<WorkflowRunWatcher, ClientError> {
        let mut connection = self.connect("bcode-workflow-runs").await?;
        let after_sequence = connection.subscribe_workflow_runs().await?;
        Ok(WorkflowRunWatcher {
            connection,
            sequence: bcode_workflow_view_models::WorkflowLiveSequence::from_last_observed(
                after_sequence,
            ),
        })
    }

    /// Check whether the local server accepts requests.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn ping(&self) -> Result<(), ClientError> {
        match self.send_request(Request::Ping).await? {
            ResponsePayload::Pong => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Submit bounded client-side telemetry on a reusable background request lane.
    ///
    /// Background capacity is independent of interactive requests. Transport failures are
    /// returned without replaying a batch whose admission may be ambiguous.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the batch.
    pub async fn ingest_client_metrics(
        &self,
        batch: bcode_metrics::ClientMetricBatch,
    ) -> Result<usize, ClientError> {
        match self
            .send_request(Request::IngestClientMetrics { batch })
            .await?
        {
            ResponsePayload::ClientMetricsIngested { accepted } => Ok(accepted),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Query normalized model-catalog diagnostics.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn model_catalog_diagnostics(
        &self,
    ) -> Result<bcode_model_catalog_models::ModelCatalogDiagnostics, ClientError> {
        match self.send_request(Request::ModelCatalogDiagnostics).await? {
            ResponsePayload::ModelCatalogDiagnostics { diagnostics } => Ok(diagnostics),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Query local server status.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn server_status(&self) -> Result<bcode_ipc::ServerStatus, ClientError> {
        match self
            .send_request(Request::ServerStatus {
                working_directory: Some(current_working_directory()),
            })
            .await?
        {
            ResponsePayload::ServerStatus { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    #[cfg(test)]
    fn verify_daemon_identity(status: &bcode_ipc::DaemonStatus) -> Result<(), ClientError> {
        Self::verify_daemon_identity_at(status, &bcode_ipc::state_location_id())
    }

    fn verify_server_identity(&self, status: &bcode_ipc::DaemonStatus) -> Result<(), ClientError> {
        if let Some(target) = &self.explicit_daemon_target {
            return target
                .verify_status(status)
                .map_err(|error| ClientError::IncompatibleDaemon {
                    message: error.to_string(),
                });
        }
        let expected = self
            .expected_state_location
            .as_ref()
            .map_or_else(bcode_ipc::state_location_id, |id| id.as_str().to_owned());
        Self::verify_daemon_identity_at(status, &expected)
    }

    fn verify_daemon_identity_at(
        status: &bcode_ipc::DaemonStatus,
        expected_state_location: &str,
    ) -> Result<(), ClientError> {
        let expected_namespace = bcode_ipc::daemon_namespace();
        let expected_protocol = u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION);
        let expected_artifact_id = bcode_ipc::ArtifactId::current();
        let expected_writer_epoch = bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH;
        let expected_event_schema = bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION;
        let expected_digest = bcode_daemon_lifecycle::current_executable_identity()
            .map_err(|error| ClientError::IncompatibleDaemon {
                message: error.to_string(),
            })?
            .1;
        if status.executable_digest.as_deref() == Some(expected_digest.as_str())
            && status.namespace == expected_namespace
            && status.protocol_version == expected_protocol
            && status.artifact_id.as_ref() == Some(&expected_artifact_id)
            && status.build_fingerprint == bcode_ipc::BUILD_FINGERPRINT
            && status.storage_writer_epoch == Some(expected_writer_epoch)
            && status.session_event_schema_version == Some(expected_event_schema)
            // A daemon that does not advertise a state location is unverifiable, not
            // assumed compatible: connecting anyway would let this client mutate a
            // different location's canonical session storage.
            && status.state_location_id.as_deref() == Some(expected_state_location)
        {
            return Ok(());
        }
        Err(ClientError::IncompatibleDaemon {
            message: format!(
                "client expects namespace={expected_namespace} artifact={expected_artifact_id} protocol={expected_protocol} build={} session_event_schema={expected_event_schema} storage_writer_epoch={expected_writer_epoch} state_location={expected_state_location}; daemon reported namespace={} artifact={} protocol={} build={} executable={} session_event_schema={} storage_writer_epoch={} state_location={}",
                bcode_ipc::BUILD_FINGERPRINT,
                status.namespace,
                status
                    .artifact_id
                    .as_ref()
                    .map_or("<unknown>", bcode_ipc::ArtifactId::as_str),
                status.protocol_version,
                status.build_fingerprint,
                status.executable_digest.as_deref().unwrap_or("<unknown>"),
                status
                    .session_event_schema_version
                    .map_or_else(|| "<unknown>".to_owned(), |value| value.to_string()),
                status
                    .storage_writer_epoch
                    .map_or_else(|| "<unknown>".to_owned(), |value| value.to_string()),
                status.state_location_id.as_deref().unwrap_or("<unknown>"),
            ),
        })
    }

    /// Return server status after verifying daemon executable identity.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects the request, or does not match
    /// this client's executable identity.
    pub async fn verified_server_status(&self) -> Result<bcode_ipc::ServerStatus, ClientError> {
        let status = self.server_status().await?;
        self.verify_server_identity(&status.daemon)?;
        Ok(status)
    }

    /// Request graceful local server shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn server_stop(&self) -> Result<(), ClientError> {
        self.server_stop_with_mode(ServerStopMode::Force).await
    }

    /// Request graceful local server shutdown only if the daemon is idle.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects the request,
    /// or is not idle.
    pub async fn server_stop_if_idle(&self) -> Result<(), ClientError> {
        self.server_stop_with_mode(ServerStopMode::IfIdle).await
    }

    /// Ask the connected daemon to release one quiescent session's runtime ownership.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects the request, or returns an
    /// unexpected response.
    pub async fn release_session_ownership(
        &self,
        session_id: bcode_session_models::SessionId,
    ) -> Result<bcode_ipc::SessionOwnershipReleaseOutcome, ClientError> {
        match self
            .send_request(Request::ReleaseSessionOwnership { session_id })
            .await?
        {
            ResponsePayload::SessionOwnershipReleased {
                session_id: released_session_id,
                outcome,
            } if released_session_id == session_id => Ok(outcome),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    async fn server_stop_with_mode(&self, mode: ServerStopMode) -> Result<(), ClientError> {
        match self.send_request(Request::ServerStop { mode }).await? {
            ResponsePayload::ServerStopping => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return the persisted composer draft for a scope.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn composer_draft(
        &self,
        scope: bcode_session_models::ComposerDraftScope,
    ) -> Result<Option<String>, ClientError> {
        match self.send_request(Request::ComposerDraft { scope }).await? {
            ResponsePayload::ComposerDraft { draft } => Ok(draft),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Set or clear the persisted composer draft for a scope.
    ///
    /// Empty text clears the draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn set_composer_draft(
        &self,
        scope: bcode_session_models::ComposerDraftScope,
        text: String,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::SetComposerDraft { scope, text })
            .await?
        {
            ResponsePayload::ComposerDraftSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Create a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn create_session(
        &self,
        name: Option<String>,
    ) -> Result<SessionSummary, ClientError> {
        self.create_session_in_working_directory(name, current_working_directory())
            .await
    }

    /// Create a session in a specific working directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn create_session_in_working_directory(
        &self,
        name: Option<String>,
        working_directory: std::path::PathBuf,
    ) -> Result<SessionSummary, ClientError> {
        self.create_session_with_origin(name, working_directory, None)
            .await
    }

    /// Create a session in a specific working directory that records the creating application.
    ///
    /// The origin is written once in the session's creation event. It labels the session in
    /// pickers and catalog filters and never grants access or changes how the session runs.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, or rejects the request, including an
    /// origin outside the origin contract's bounds (`session_origin_invalid`).
    pub async fn create_session_with_origin(
        &self,
        name: Option<String>,
        working_directory: std::path::PathBuf,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<SessionSummary, ClientError> {
        let working_directory =
            resolve_path_from(Some(working_directory), &current_working_directory());
        match self
            .send_request(Request::CreateSession {
                name,
                working_directory,
                origin,
            })
            .await?
        {
            ResponsePayload::SessionCreated { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Create an ordinary child with fresh context. Retain `request.child_id` for retries.
    ///
    /// An identical retry reconciles the original creation; conflicting identity reuse fails.
    /// Parentage does not grant execution control or cancellation authority.
    ///
    /// # Errors
    /// Returns an error when the daemon is unavailable or rejects the creation.
    pub async fn create_child_session(
        &self,
        mut request: bcode_session_models::SessionChildCreateRequest,
    ) -> Result<SessionSummary, ClientError> {
        request.working_directory = resolve_path_from(
            Some(request.working_directory),
            &current_working_directory(),
        );
        match self
            .send_request(Request::CreateChildSession { request })
            .await?
        {
            ResponsePayload::SessionCreated { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly reconcile relationship indexes/cards; this may perform maintenance scans.
    ///
    /// # Errors
    /// Fails if maintenance is unconfirmed, ownership is live, or storage cannot be verified.
    pub async fn reconcile_session_children(
        &self,
        parent_id: SessionId,
        apply: bool,
    ) -> Result<bcode_session_models::SessionChildReconciliation, ClientError> {
        match self
            .send_request(Request::ReconcileSessionChildren { parent_id, apply })
            .await?
        {
            ResponsePayload::SessionChildrenReconciled { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve exact canonical metadata and parent navigation without attaching.
    ///
    /// # Errors
    /// Returns an error for unavailable, missing, or unverifiable metadata.
    pub async fn session_summary(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, ClientError> {
        match self
            .send_request(Request::SessionSummary { session_id })
            .await?
        {
            ResponsePayload::SessionSummary { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read current activity without attaching, loading a runtime, or granting control.
    ///
    /// Expand descendant pages through `query_child_sessions`; no page claims subtree totals.
    /// Unknown/degraded observations must not be interpreted as idle or completion.
    ///
    /// # Errors
    /// Returns an error when the daemon is unavailable or rejects the bounded query.
    pub async fn session_activity(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionActivityQuery,
    ) -> Result<bcode_session_models::SessionActivityPage, ClientError> {
        match self
            .send_request(Request::SessionActivity { session_id, query })
            .await?
        {
            ResponsePayload::SessionActivity { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read an exact content-free live progress marker without attaching or owning the session.
    ///
    /// Unavailable observations and epoch discontinuities must not be interpreted as idle.
    /// This own-session snapshot makes no claim about subtree or live-hook coverage.
    ///
    /// # Errors
    /// Returns transport/daemon errors, unexpected responses, unsupported contract versions,
    /// or a response naming a different session.
    pub async fn session_progress(
        &self,
        session_id: SessionId,
    ) -> Result<SessionProgressSnapshot, ClientError> {
        let payload = self
            .send_request(Request::SessionProgressSnapshot { session_id })
            .await?;
        decode_session_progress_response(payload, session_id)
    }

    /// Discover a bounded page of direct children without opening or controlling them.
    ///
    /// Preserve `page.complete` and `page.next_after`: an incomplete result is not an
    /// empty or complete subtree. Traverse deeper levels through separate bounded calls.
    ///
    /// # Errors
    /// Returns an error when the daemon is unavailable or rejects the query.
    pub async fn query_child_sessions(
        &self,
        query: bcode_session_models::SessionChildQuery,
    ) -> Result<bcode_session_models::SessionChildPage, ClientError> {
        match self
            .send_request(Request::SessionChildren { query })
            .await?
        {
            ResponsePayload::SessionChildren { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, ClientError> {
        Ok(self.list_sessions_with_status().await?.sessions)
    }

    /// List sessions and return the persistent catalog status observed by the server.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_sessions_with_status(&self) -> Result<SessionList, ClientError> {
        self.list_sessions_in_working_directory(current_working_directory())
            .await
    }

    /// List a scoped catalog window. Global callers should use the page API to continue.
    ///
    /// # Errors
    /// Returns transport, selection, or daemon errors.
    pub async fn list_sessions_with_scope(
        &self,
        scope: SessionDiscoveryScope,
    ) -> Result<SessionList, ClientError> {
        let scope = normalize_discovery_scope(scope)?;
        decode_scoped_session_list(
            self.send_request(Request::ListSessionsWithScope { scope })
                .await?,
        )
    }

    /// Read a bounded candidate page. Empty filtered pages can have a continuation.
    ///
    /// # Errors
    /// Returns transport errors or rejects stale/mismatched cursors and invalid limits.
    pub async fn list_sessions_page_with_scope(
        &self,
        scope: SessionDiscoveryScope,
        query: SessionCatalogQuery,
        cursor: Option<SessionCatalogCursor>,
        limit: usize,
    ) -> Result<SessionCatalogPage, ClientError> {
        let scope = normalize_discovery_scope(scope)?;
        match self
            .send_request(Request::ListSessionsPageWithScope {
                scope,
                query,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::SessionCatalogPage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List sessions and catalog status for an explicit working directory.
    ///
    /// This selects discovery scope only; it does not confer authority over returned sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_sessions_in_working_directory(
        &self,
        working_directory: PathBuf,
    ) -> Result<SessionList, ClientError> {
        let working_directory = std::path::absolute(working_directory).map_err(|_| {
            ClientError::Protocol("cannot resolve catalog working directory".into())
        })?;
        match self
            .send_request(Request::ListSessions { working_directory })
            .await?
        {
            ResponsePayload::SessionList {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            } => Ok(SessionList {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded, non-mutating session compatibility inventory page.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_compatibility_inventory(
        &self,
        request: SessionCompatibilityInventoryRequest,
    ) -> Result<SessionCompatibilityInventoryResponse, ClientError> {
        match self
            .send_request(Request::SessionCompatibilityInventory { request })
            .await?
        {
            ResponsePayload::SessionCompatibilityInventory { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start explicit bounded bulk canonical migration or its inventory mode.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn start_session_bulk_migration(
        &self,
        request: SessionBulkMigrationStartRequest,
    ) -> Result<SessionBulkMigrationOperationStatus, ClientError> {
        match self
            .send_request(Request::SessionBulkMigrationStart { request })
            .await?
        {
            ResponsePayload::SessionBulkMigrationOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read transient bulk migration operation status.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unavailable.
    pub async fn session_bulk_migration_status(
        &self,
        operation_id: String,
    ) -> Result<SessionBulkMigrationOperationStatus, ClientError> {
        match self
            .send_request(Request::SessionBulkMigrationStatus { operation_id })
            .await?
        {
            ResponsePayload::SessionBulkMigrationOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Wait for a newer transient bulk migration operation revision.
    ///
    /// Aggregate operation state is daemon-local and is not durable across restart.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unavailable.
    pub async fn wait_session_bulk_migration(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<SessionBulkMigrationOperationStatus, ClientError> {
        validate_session_bulk_migration_wait_timeout(timeout_ms)?;
        let server_wait = Duration::from_millis(timeout_ms);
        let response_timeout = self
            .request_timeout
            .max(server_wait.saturating_add(LONG_POLL_TRANSPORT_GRACE));
        match self
            .send_request_with_timeout(
                Request::SessionBulkMigrationWait {
                    operation_id,
                    after_revision,
                    timeout_ms,
                },
                response_timeout,
            )
            .await?
        {
            ResponsePayload::SessionBulkMigrationOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cooperative bulk migration cancellation between sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unavailable.
    pub async fn cancel_session_bulk_migration(
        &self,
        operation_id: String,
    ) -> Result<SessionBulkMigrationOperationStatus, ClientError> {
        match self
            .send_request(Request::SessionBulkMigrationCancel { operation_id })
            .await?
        {
            ResponsePayload::SessionBulkMigrationOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Import an external session and return the native Bcode session plus one-time warnings.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the import request.
    pub async fn import_external_session(
        &self,
        source_id: impl Into<String>,
        external_session_id: impl Into<String>,
    ) -> Result<(SessionSummary, Vec<SessionImportWarning>), ClientError> {
        match self
            .send_request(Request::ImportExternalSession {
                source_id: source_id.into(),
                external_session_id: external_session_id.into(),
                working_directory: Some(current_working_directory()),
            })
            .await?
        {
            ResponsePayload::ExternalSessionImported { session, warnings } => {
                Ok((session, warnings))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Import one source-owned file, such as an SDK JSON conversation, as a canonical session.
    ///
    /// The file is read by the source's import plugin and never changed. Importing identical
    /// content again returns the existing session; different content under the same external
    /// session id is rejected (`session_import_conflict`) and nothing is merged.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the import: an unknown or
    /// disabled source, an unreadable or invalid file, a conflict, or an out-of-bounds origin.
    pub async fn import_session_file(
        &self,
        source_id: impl Into<String>,
        path: std::path::PathBuf,
        working_directory: std::path::PathBuf,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<(SessionSummary, Vec<SessionImportWarning>), ClientError> {
        let current = current_working_directory();
        match self
            .send_request(Request::ImportSessionFile {
                source_id: source_id.into(),
                path: resolve_path_from(Some(path), &current),
                working_directory: resolve_path_from(Some(working_directory), &current),
                origin,
            })
            .await?
        {
            ResponsePayload::ExternalSessionImported { session, warnings } => {
                Ok((session, warnings))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Refresh the session catalog and return the refreshed snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn refresh_session_catalog(
        &self,
        sources: Option<Vec<String>>,
    ) -> Result<SessionList, ClientError> {
        self.refresh_session_catalog_in_working_directory(current_working_directory(), sources)
            .await
    }

    /// Request catalog refresh for an explicit discovery directory and optional source IDs.
    ///
    /// The returned snapshot may still be loading. This does not repair canonical history
    /// or grant authority over discovered sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn refresh_session_catalog_in_working_directory(
        &self,
        working_directory: PathBuf,
        sources: Option<Vec<String>>,
    ) -> Result<SessionList, ClientError> {
        let working_directory = std::path::absolute(working_directory).map_err(|_| {
            ClientError::Protocol("cannot resolve catalog working directory".into())
        })?;
        match self
            .send_request(Request::RefreshSessionCatalog {
                working_directory: Some(working_directory),
                sources,
            })
            .await?
        {
            ResponsePayload::SessionCatalogRefreshed {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            } => Ok(SessionList {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Change a session's canonical working directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn change_session_working_directory(
        &self,
        session_id: SessionId,
        working_directory: impl Into<std::path::PathBuf>,
    ) -> Result<SessionSummary, ClientError> {
        let working_directory =
            resolve_path_from(Some(working_directory.into()), &current_working_directory());
        match self
            .send_request(Request::ChangeSessionWorkingDirectory {
                session_id,
                working_directory,
            })
            .await?
        {
            ResponsePayload::SessionWorkingDirectoryChanged { session, .. } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List Git worktrees for the current repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_worktrees(
        &self,
        mut request: WorktreeListRequest,
    ) -> Result<WorktreeListResponse, ClientError> {
        request.cwd = Some(resolve_caller_path(request.cwd));
        match self.send_request(Request::ListWorktrees(request)).await? {
            ResponsePayload::WorktreeList(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start an idempotent daemon-owned worktree creation operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the operation.
    pub async fn start_worktree_create(
        &self,
        operation_id: String,
        mut request: WorktreeCreateRequest,
    ) -> Result<WorktreeCreateOperationStatus, ClientError> {
        request.cwd = Some(resolve_caller_path(request.cwd));
        match self
            .send_request(Request::WorktreeCreateStart {
                operation_id,
                request,
            })
            .await?
        {
            ResponsePayload::WorktreeCreateOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one transient worktree creation operation snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unavailable.
    pub async fn worktree_create_status(
        &self,
        operation_id: String,
    ) -> Result<WorktreeCreateOperationStatus, ClientError> {
        match self
            .send_request(Request::WorktreeCreateStatus { operation_id })
            .await?
        {
            ResponsePayload::WorktreeCreateOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Wait for a newer worktree creation operation revision.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unavailable.
    pub async fn wait_worktree_create(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<WorktreeCreateOperationStatus, ClientError> {
        let server_wait = Duration::from_millis(timeout_ms);
        let response_timeout = self
            .request_timeout
            .max(server_wait.saturating_add(LONG_POLL_TRANSPORT_GRACE));
        match self
            .send_request_with_timeout(
                Request::WorktreeCreateWait {
                    operation_id,
                    after_revision,
                    timeout_ms,
                },
                response_timeout,
            )
            .await?
        {
            ResponsePayload::WorktreeCreateOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Create a Git worktree, waiting through bounded long-poll requests until completion.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or creation reaches a failed terminal
    /// state.
    pub async fn create_worktree(
        &self,
        request: WorktreeCreateRequest,
    ) -> Result<WorktreeCreateResponse, ClientError> {
        let operation_id = format!(
            "worktree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut status = self
            .start_worktree_create(operation_id.clone(), request)
            .await?;
        loop {
            if let Some(response) = status.response {
                return Ok(response);
            }
            if let Some(error) = status.error {
                return Err(ClientError::WorktreeCreate {
                    code: error.code,
                    message: error.message,
                    created_path: error.created_path,
                });
            }
            status = self
                .wait_worktree_create(operation_id.clone(), status.revision, 30_000)
                .await?;
        }
    }

    /// Remove a Git worktree.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn remove_worktree(
        &self,
        mut request: WorktreeRemoveRequest,
    ) -> Result<WorktreeRemoveResponse, ClientError> {
        request.cwd = Some(resolve_caller_path(request.cwd));
        match self.send_request(Request::RemoveWorktree(request)).await? {
            ResponsePayload::WorktreeRemoved(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return Ralph loop status for a repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn ralph_status(
        &self,
        request: RalphStatusRequest,
    ) -> Result<RalphStatusResponse, ClientError> {
        match self.send_request(Request::RalphStatus(request)).await? {
            ResponsePayload::RalphStatus(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start a bounded Ralph autonomous run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn run_ralph_loop(
        &self,
        request: RalphRunRequest,
    ) -> Result<RalphRunResponse, ClientError> {
        match self.send_request(Request::RunRalphLoop(request)).await? {
            ResponsePayload::RalphRunStarted(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Approve and start an approval-gated Ralph autonomous run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn approve_ralph_run(
        &self,
        request: RalphApproveRequest,
    ) -> Result<RalphRunResponse, ClientError> {
        match self.send_request(Request::ApproveRalphRun(request)).await? {
            ResponsePayload::RalphRunApproved(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Cancel a Ralph autonomous run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_ralph_loop(
        &self,
        request: RalphCancelRequest,
    ) -> Result<RalphCancelResponse, ClientError> {
        match self.send_request(Request::CancelRalphLoop(request)).await? {
            ResponsePayload::RalphRunCancelled(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List recent Ralph runs for a repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_ralph_runs(
        &self,
        request: RalphListRunsRequest,
    ) -> Result<RalphListRunsResponse, ClientError> {
        match self
            .send_request(Request::ListRalphRuns(Box::new(request)))
            .await?
        {
            ResponsePayload::RalphRunsListed(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List recent Ralph iterations for a repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_ralph_iterations(
        &self,
        request: RalphListIterationsRequest,
    ) -> Result<RalphListIterationsResponse, ClientError> {
        match self
            .send_request(Request::ListRalphIterations(Box::new(request)))
            .await?
        {
            ResponsePayload::RalphIterationsListed(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Prepare a Ralph resume run for an interrupted run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn resume_ralph_run(
        &self,
        request: RalphResumeRequest,
    ) -> Result<RalphResumeResponse, ClientError> {
        match self.send_request(Request::ResumeRalphRun(request)).await? {
            ResponsePayload::RalphRunResumed(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return Ralph autonomous run status for a repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn ralph_run_status(
        &self,
        request: RalphRunStatusRequest,
    ) -> Result<RalphRunStatusResponse, ClientError> {
        match self.send_request(Request::RalphRunStatus(request)).await? {
            ResponsePayload::RalphRunStatus(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Record a Ralph lifecycle marker in session history.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn record_ralph_lifecycle(
        &self,
        request: RalphLifecycleRequest,
    ) -> Result<SessionEvent, ClientError> {
        match self
            .send_request(Request::RecordRalphLifecycle(request))
            .await?
        {
            ResponsePayload::RalphLifecycleRecorded { event } => Ok(event),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Rename a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        name: Option<String>,
    ) -> Result<SessionSummary, ClientError> {
        match self
            .send_request(Request::RenameSession { session_id, name })
            .await?
        {
            ResponsePayload::SessionRenamed { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Delete a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn delete_session(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, ClientError> {
        match self
            .send_request(Request::DeleteSession { session_id })
            .await?
        {
            ResponsePayload::SessionDeleted { session } => Ok(session),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Deliver opaque schema-versioned input to an active invocation.
    ///
    /// Success means the active invocation's bounded queue accepted the input, not that
    /// the plugin processed it. A lost response leaves delivery uncertain. This operation
    /// does not automatically replay input; `input_id` does not confer host deduplication.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the input.
    pub async fn send_invocation_input(
        &self,
        session_id: SessionId,
        input: bcode_tool::ToolInvocationInput,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::InvocationInput { session_id, input })
            .await?
        {
            ResponsePayload::InvocationInputAccepted => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Discover bounded receipt-backed diagnostic artifact identities, not their contents.
    ///
    /// # Errors
    /// Rejects unavailable or mismatched receipt metadata.
    pub async fn workflow_diagnostic_artifacts(
        &self,
        run_id: String,
        dispatch_identity: String,
    ) -> Result<bcode_workflow::WorkflowDiagnosticArtifacts, ClientError> {
        match self
            .send_request(Request::ListWorkflowDiagnosticArtifacts {
                run_id: run_id.clone(),
                dispatch_identity: dispatch_identity.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowDiagnosticArtifacts { artifacts }
                if artifacts.version == 1
                    && artifacts.run_id == run_id
                    && artifacts.dispatch_identity == dispatch_identity
                    && artifacts.artifacts.len() + artifacts.unavailable.len() <= 100 =>
            {
                Ok(artifacts)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read an explicitly captured sensitive workflow invocation artifact.
    ///
    /// # Errors
    /// Rejects unavailable, incompatible, damaged or mismatched diagnostic ranges.
    pub async fn workflow_diagnostic_artifact(
        &self,
        request: bcode_workflow::WorkflowDiagnosticArtifactRequest,
    ) -> Result<bcode_workflow::WorkflowDiagnosticArtifactRange, ClientError> {
        let expected = request.clone();
        match self
            .send_request(Request::ReadWorkflowDiagnosticArtifact { request })
            .await?
        {
            ResponsePayload::WorkflowDiagnosticArtifactRange { range }
                if range.version == 1
                    && range.run_id == expected.run_id
                    && range.dispatch_identity == expected.dispatch_identity
                    && range.artifact_id == expected.artifact_id
                    && range.offset == expected.offset
                    && range.bytes.len() <= expected.length as usize
                    && range
                        .offset
                        .checked_add(range.bytes.len() as u64)
                        .is_some_and(|end| {
                            end <= range.byte_len && range.eof == (end == range.byte_len)
                        })
                    && range.sha256.len() == 64
                    && range.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Ok(range)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Bootstrap an authenticated local HTTP diagnostic capability for exactly one session.
    /// The returned lease retains the authenticated connection for client-scoped revocation.
    /// Call `XrayEndpointLease::close` after draining or on failure. No provider configuration
    /// is selected and no execution is submitted or cancelled.
    ///
    /// # Errors
    /// Fails on authorization/admission errors or mismatched session, scope or schema replies.
    pub async fn open_xray_endpoint(
        &self,
        session_id: SessionId,
        deep_capture: bool,
    ) -> Result<xray::XrayEndpointLease, ClientError> {
        let mut connection = self.connect("bcode-xray").await?;
        let info = connection
            .open_xray_endpoint(session_id, deep_capture)
            .await?;
        Ok(xray::XrayEndpointLease { info, connection })
    }

    /// Explicitly read sensitive retained trace bytes referenced by a canonical event.
    ///
    /// # Errors
    /// Fails for unsupported versions, damaged/unavailable references, invalid ranges,
    /// transport errors, or a response that does not match the requested identity/range.
    pub async fn session_trace_blob_range(
        &self,
        request: bcode_session_models::ReadSessionTraceBlobRequest,
    ) -> Result<bcode_session_models::SessionTraceBlobRange, ClientError> {
        let expected = request.clone();
        match self
            .send_request(Request::ReadSessionTraceBlob { request })
            .await?
        {
            ResponsePayload::SessionTraceBlobRange { range }
                if range.version == expected.version
                    && range.session_id == expected.session_id
                    && range.sequence == expected.sequence
                    && range.offset == expected.offset
                    && range.bytes.len() <= expected.length as usize
                    && range
                        .offset
                        .checked_add(range.bytes.len() as u64)
                        .is_some_and(|end| {
                            end <= range.byte_len && range.eof == (end == range.byte_len)
                        }) =>
            {
                Ok(range)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read a bounded generic artifact range from canonical session metadata.
    ///
    /// # Errors
    /// Fails for invalid ranges, transport errors, rejected references, or unexpected responses.
    pub async fn session_artifact_range(
        &self,
        session_id: SessionId,
        artifact_id: String,
        reference_key: String,
        offset: u64,
        length: u32,
    ) -> Result<SessionArtifactRange, ClientError> {
        if length == 0 || length > bcode_session_models::MAX_SESSION_ARTIFACT_RANGE_BYTES {
            return Err(ClientError::Protocol(format!(
                "artifact range length must be between 1 and {} bytes",
                bcode_session_models::MAX_SESSION_ARTIFACT_RANGE_BYTES,
            )));
        }
        match self
            .send_request(Request::ReadSessionArtifact {
                session_id,
                artifact_id: artifact_id.clone(),
                reference_key: reference_key.clone(),
                offset,
                length,
            })
            .await?
        {
            ResponsePayload::SessionArtifactRange { range } => {
                validate_artifact_range_response(
                    &range,
                    &artifact_id,
                    &reference_key,
                    offset,
                    length,
                )?;
                Ok(range)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Capture bounded source context for an isolated structured-generation session.
    ///
    /// # Errors
    /// Returns source compatibility, capture, admission or transport errors.
    pub async fn prepare_context_generation(
        &self,
        request: bcode_session_models::PrepareContextGeneration,
    ) -> Result<bcode_session_models::PreparedContextGeneration, ClientError> {
        match self
            .send_request(Request::PrepareContextGeneration { request })
            .await?
        {
            ResponsePayload::PreparedContextGeneration { prepared } => Ok(prepared),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Prepare or inspect one session-owned mutable working document.
    ///
    /// # Errors
    /// Returns transport, ownership, version, confinement or storage errors.
    pub async fn session_working_document(
        &self,
        request: bcode_session_models::SessionWorkingDocumentRequest,
    ) -> Result<Option<bcode_session_models::SessionWorkingDocument>, ClientError> {
        match self
            .send_request(Request::SessionWorkingDocument { request })
            .await?
        {
            ResponsePayload::SessionWorkingDocument { document } => Ok(document),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Submit an ordinary turn with generic admission metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn submit_turn(
        &self,
        session_id: SessionId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
    ) -> Result<bcode_session_models::TurnAdmission, ClientError> {
        match self
            .send_request(Request::SubmitTurn {
                session_id,
                text,
                admission,
            })
            .await?
        {
            ResponsePayload::TurnAdmission { admission } => Ok(admission),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return complete replayable session history for explicit export/debug/history commands.
    ///
    /// This request performs a full canonical event read on the daemon. Do not use it for
    /// normal UI, attach, prompt/model-context, catalog, or background maintenance flows; use
    /// [`Self::session_history_page`] or projection-specific APIs instead.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_history(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionEvent>, ClientError> {
        match self
            .send_request(Request::SessionHistory { session_id })
            .await?
        {
            ResponsePayload::SessionHistory { history, .. } => Ok(history),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly reprice recorded usage in a time range from a supplied catalog snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects ownership, the snapshot, or the projection update.
    pub async fn reprice_session(
        &self,
        session_id: SessionId,
        range: bcode_session_models::SessionCostRange,
        catalog: bcode_model_catalog_models::CatalogDocument,
    ) -> Result<bcode_session_models::SessionRepriceReport, ClientError> {
        match self
            .send_request(Request::RepriceSession {
                session_id,
                range,
                catalog: Box::new(catalog),
            })
            .await?
        {
            ResponsePayload::SessionRepriced { report } => Ok(*report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Discover one bounded native session-ID page for explicit usage collection.
    /// An empty page ends traversal; concurrent catalog changes require another collection pass.
    /// # Errors
    /// Returns an error when discovery is incomplete or transport fails.
    pub async fn usage_catalog(
        &self,
        after: Option<SessionId>,
    ) -> Result<Vec<SessionId>, ClientError> {
        match self.send_request(Request::UsageCatalog { after }).await? {
            ResponsePayload::UsageCatalog { session_ids } => Ok(session_ids),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Query a bounded usage reporting snapshot page.
    /// # Errors
    /// Returns an error for invalid queries, changed generations, or transport failure.
    pub async fn usage_report(
        &self,
        query: bcode_usage_models::UsageQuery,
    ) -> Result<bcode_usage_models::UsageReport, ClientError> {
        match self.send_request(Request::UsageReport { query }).await? {
            ResponsePayload::UsageReport { report } => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one generation-fenced accounting page without collecting or repairing state.
    ///
    /// # Errors
    /// Returns an error for unavailable projections, changed generations, or transport failure.
    pub async fn session_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<bcode_session_models::SessionUsagePage, ClientError> {
        match self
            .send_request(Request::SessionUsage { session_id, query })
            .await?
        {
            ResponsePayload::SessionUsage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly collect one source accounting page into the disposable reporting index.
    /// Empty initial acknowledgements either confirm an unchanged published generation or
    /// provide a cursor for matching durable staging. Always follow a returned cursor.
    /// # Errors
    /// Returns an error for unsafe source state, generation conflicts, or transport failure.
    pub async fn collect_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<bcode_session_models::SessionUsagePage, ClientError> {
        match self
            .send_request(Request::UsageCollect { session_id, query })
            .await?
        {
            ResponsePayload::UsageCollected { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Inspect admission; apply explicitly resets access age and retires abandoned reads.
    /// # Errors
    /// Returns ownership, validation or transport failures.
    pub async fn session_admission(
        &self,
        session_id: SessionId,
        apply: bool,
    ) -> Result<bcode_session_models::StorageAdmissionReport, ClientError> {
        match self
            .send_request(Request::SessionAdmission { session_id, apply })
            .await?
        {
            ResponsePayload::SessionAdmission { report } => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Execute one bounded compression page. Continuations are not durable operation handles.
    ///
    /// # Errors
    /// Returns transport, admission or invalid-policy errors.
    pub async fn compress_session_page(
        &self,
        request: bcode_session_models::StorageCompressionRequest,
    ) -> Result<bcode_session_models::StorageCompressionResult, ClientError> {
        match self
            .send_request(Request::SessionCompress { request })
            .await?
        {
            ResponsePayload::SessionCompressed { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Measure physical session files with an explicit directory-entry budget.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon rejects the budget or cannot inspect the storage roots.
    pub async fn session_storage_usage(
        &self,
        session_id: SessionId,
        entry_budget: u32,
    ) -> Result<bcode_session_models::SessionStorageUsage, ClientError> {
        match self
            .send_request(Request::SessionStorageUsage {
                session_id,
                entry_budget,
            })
            .await?
        {
            ResponsePayload::SessionStorageUsage { usage } => Ok(usage),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read a bounded canonical history page.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon cannot read the page or rejects the query.
    pub async fn session_history_page(
        &self,
        session_id: SessionId,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, ClientError> {
        match self
            .send_request(Request::SessionHistoryPage { session_id, query })
            .await?
        {
            ResponsePayload::SessionHistoryPage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one non-mutating bounded projection-selected history page.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot read the page or rejects the request.
    pub async fn session_projection_history_page(
        &self,
        session_id: SessionId,
        request: bcode_session_models::ProjectionWindowRequest,
    ) -> Result<bcode_session_models::ProjectionHistoryPage, ClientError> {
        match self
            .send_request(Request::SessionProjectionHistoryPage {
                session_id,
                request: Box::new(request),
            })
            .await?
        {
            ResponsePayload::SessionProjectionHistoryPage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return a bounded canonical history window around one event sequence.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_history_around(
        &self,
        session_id: SessionId,
        query: SessionHistoryAroundQuery,
    ) -> Result<SessionHistoryWindow, ClientError> {
        match self
            .send_request(Request::SessionHistoryAround { session_id, query })
            .await?
        {
            ResponsePayload::SessionHistoryAround { window } => Ok(window),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded, secret-safe compaction observations without opening a session.
    ///
    /// # Errors
    /// Returns an error if the request fails or the daemon returns an incompatible response.
    pub async fn session_compaction_inspection(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionCompactionInspectionQuery,
    ) -> Result<bcode_session_models::SessionCompactionInspectionPage, ClientError> {
        let response = self
            .send_request(Request::SessionCompactionInspection { session_id, query })
            .await?;
        match response {
            ResponsePayload::SessionCompactionInspection { page } if page.version == 1 => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded structured session investigation page.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_inspection(
        &self,
        session_id: SessionId,
        query: SessionInspectionQuery,
    ) -> Result<SessionInspectionPage, ClientError> {
        match self
            .send_request(Request::SessionInspection { session_id, query })
            .await?
        {
            ResponsePayload::SessionInspection { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Run one bounded terminal federated session search and optionally hydrate exact locators.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
        hydrate: bool,
    ) -> Result<
        (
            bcode_session_search::FederatedSessionSearchResponse,
            Vec<bcode_session_search::HydratedSessionSearchHit>,
        ),
        ClientError,
    > {
        match self
            .send_request(Request::SessionSearch {
                request,
                policy,
                routes,
                hydrate,
            })
            .await?
        {
            ResponsePayload::SessionSearch {
                response,
                hydrated_hits,
            } => Ok((response, hydrated_hits)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return discovered session-search provider capabilities, status, coverage, and failures.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search_providers(
        &self,
    ) -> Result<bcode_session_search::ListSessionSearchProvidersResponse, ClientError> {
        match self.send_request(Request::SessionSearchProviders).await? {
            ResponsePayload::SessionSearchProviders { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explain deterministic provider selection without invoking provider searches.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search_explain(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
    ) -> Result<bcode_session_search::SessionSearchPlan, ClientError> {
        match self
            .send_request(Request::SessionSearchExplain {
                request,
                policy,
                routes,
            })
            .await?
        {
            ResponsePayload::SessionSearchPlan { plan } => Ok(plan),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly purge one provider's derived session-search state.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the provider rejects the operation.
    pub async fn session_search_purge(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<bcode_session_search::SessionSearchMaintenanceResponse, ClientError> {
        match self
            .send_request(Request::SessionSearchPurge {
                provider_id,
                confirmation,
            })
            .await?
        {
            ResponsePayload::SessionSearchMaintenance { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly recreate one provider's empty derived session-search state.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the provider rejects the operation.
    pub async fn session_search_rebuild(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<bcode_session_search::SessionSearchMaintenanceResponse, ClientError> {
        match self
            .send_request(Request::SessionSearchRebuild {
                provider_id,
                confirmation,
            })
            .await?
        {
            ResponsePayload::SessionSearchMaintenance { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start an addressable complete historical backfill operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search_complete_backfill_start(
        &self,
        request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    ) -> Result<bcode_session_search::StartSessionSearchBackfillResponse, ClientError> {
        match self
            .send_request(Request::SessionSearchCompleteBackfillStart { request })
            .await?
        {
            ResponsePayload::SessionSearchCompleteBackfillStarted { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start explicit bounded indexing across every enabled session-search provider.
    ///
    /// The server owns canonical traversal and provider coordination; this client call only starts
    /// the addressable operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search_index_all_start(
        &self,
        request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    ) -> Result<bcode_session_search::StartSessionSearchBackfillResponse, ClientError> {
        self.session_search_complete_backfill_start(request).await
    }

    /// Start an addressable bounded single-provider historical backfill operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_search_backfill_start(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<bcode_session_search::StartSessionSearchBackfillResponse, ClientError> {
        match self
            .send_request(Request::SessionSearchBackfillStart { request })
            .await?
        {
            ResponsePayload::SessionSearchBackfillStarted { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded status for an addressable historical backfill operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unknown.
    pub async fn session_search_backfill_status(
        &self,
        operation_id: String,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, ClientError> {
        match self
            .send_request(Request::SessionSearchBackfillStatus { operation_id })
            .await?
        {
            ResponsePayload::SessionSearchBackfillOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Wait for a newer addressable historical backfill revision or timeout.
    ///
    /// The revision is in-process notification state and does not imply durable resume.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, the operation is unknown, or the wait
    /// bound is invalid.
    pub async fn session_search_backfill_wait(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, ClientError> {
        validate_session_search_backfill_wait_timeout(timeout_ms)?;
        let server_wait = Duration::from_millis(timeout_ms);
        let response_timeout = self
            .request_timeout
            .max(server_wait.saturating_add(LONG_POLL_TRANSPORT_GRACE));
        match self
            .send_request_with_timeout(
                Request::SessionSearchBackfillWait {
                    operation_id,
                    after_revision,
                    timeout_ms,
                },
                response_timeout,
            )
            .await?
        {
            ResponsePayload::SessionSearchBackfillOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cancellation of an addressable historical backfill operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unknown.
    pub async fn session_search_backfill_cancel(
        &self,
        operation_id: String,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, ClientError> {
        match self
            .send_request(Request::SessionSearchBackfillCancel { operation_id })
            .await?
        {
            ResponsePayload::SessionSearchBackfillOperation { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly backfill selected or bounded catalog sessions into one provider.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded maintenance
    /// request.
    pub async fn session_search_backfill(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<bcode_session_search::SessionSearchBackfillResponse, ClientError> {
        match self
            .send_request(Request::SessionSearchBackfill { request })
            .await?
        {
            ResponsePayload::SessionSearchBackfill { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read a bounded acceptance-ordered page of currently pending input.
    ///
    /// `after` is an exclusive acceptance-sequence cursor over a mutable queue,
    /// not a snapshot or event stream. Rescan from the beginning for earlier items.
    /// # Errors
    /// Returns invalid-limit (outside 1..=128), storage, transport, or response errors.
    pub async fn pending_submissions(
        &self,
        session_id: SessionId,
        after: Option<u64>,
        limit: u32,
    ) -> Result<bcode_session_models::PendingSubmissionsPage, ClientError> {
        match self
            .send_request(Request::PendingSubmissions {
                session_id,
                after,
                limit,
            })
            .await?
        {
            ResponsePayload::PendingSubmissions { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Observe the oldest pending acceptance and its current recovery blocker.
    ///
    /// # Errors
    /// Returns storage, transport, or unexpected-response errors.
    pub async fn queue_status(
        &self,
        session_id: SessionId,
    ) -> Result<bcode_session_models::SubmissionQueueStatus, ClientError> {
        match self
            .send_request(Request::SubmissionQueueStatus { session_id })
            .await?
        {
            ResponsePayload::SubmissionQueueStatus { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Prepare the requesting client's exact secret-free recovery recipe for confirmation.
    /// This read-only operation does not authorize or dispatch execution.
    ///
    /// # Errors
    /// Returns stale acceptance, unavailable context, workflow authority, transport, or response errors.
    pub async fn prepare_submission_resume(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
    ) -> Result<bcode_session_models::SubmissionResumeConfirmation, ClientError> {
        match self
            .send_request(Request::PrepareSubmissionResume {
                session_id,
                submission_id,
                expected_accepted_sequence,
            })
            .await?
        {
            ResponsePayload::SubmissionResumePrepared { confirmation } => Ok(confirmation),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Authorize only the exact confirmed pending acceptance. Retain `operation_id` for retries.
    /// This never resumes ambiguous tool execution or reopens a terminal turn.
    ///
    /// # Errors
    /// Returns conflicting duplicate, stale confirmation, workflow authority, storage, or transport errors.
    pub async fn resume_submission(
        &self,
        session_id: SessionId,
        confirmation: bcode_session_models::SubmissionResumeConfirmation,
        operation_id: String,
    ) -> Result<bcode_session_models::SubmissionRecoveryResult, ClientError> {
        match self
            .send_request(Request::ResumeSubmission {
                session_id,
                confirmation,
                operation_id,
            })
            .await?
        {
            ResponsePayload::SubmissionRecovered { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Cancel one exact pending acceptance without cancelling active work or clearing the queue.
    /// Retain the acceptance sequence and `operation_id` unchanged for retries.
    ///
    /// # Errors
    /// Returns stale acceptance, conflicting duplicate, workflow authority, storage, or transport errors.
    pub async fn cancel_pending_submission(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
    ) -> Result<bcode_session_models::SubmissionRecoveryResult, ClientError> {
        match self
            .send_request(Request::CancelPendingSubmission {
                session_id,
                submission_id,
                expected_accepted_sequence,
                operation_id,
            })
            .await?
        {
            ResponsePayload::SubmissionRecovered { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Accept a conversational prompt using a caller-retained identity for retries.
    ///
    /// Acceptance does not imply activation or independent turn execution.
    /// Steering through this compatibility API may fall back to an independent
    /// queued turn; use [`Self::steer_prompt`] to forbid that fallback.
    /// # Errors
    /// Returns transport, conflicting-duplicate, admission, or unexpected-response errors.
    pub async fn submit_prompt(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        text: String,
        placement: bcode_session_models::SubmissionPlacement,
        admission: bcode_session_models::TurnAdmissionMetadata,
    ) -> Result<bcode_session_models::SubmissionReceipt, ClientError> {
        match self
            .send_request(Request::SubmitPrompt {
                session_id,
                submission_id,
                text,
                placement,
                admission,
                require_active_turn: false,
            })
            .await?
        {
            ResponsePayload::SubmissionAccepted { receipt } => Ok(receipt),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Steer a compatible active turn without admitting an independent queued task.
    ///
    /// Retain the identity for exact retries. An accepted steering submission keeps
    /// its original target, even after that turn has ended.
    /// # Errors
    /// Returns `steering_unavailable` when no compatible active target exists, or
    /// transport, conflicting-duplicate, admission, or unexpected-response errors.
    pub async fn steer_prompt(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
    ) -> Result<bcode_session_models::SubmissionReceipt, ClientError> {
        match self
            .send_request(Request::SubmitPrompt {
                session_id,
                submission_id,
                text,
                placement: bcode_session_models::SubmissionPlacement::Steer,
                admission,
                require_active_turn: true,
            })
            .await?
        {
            ResponsePayload::SubmissionAccepted { receipt } => Ok(receipt),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve lifecycle records referenced by one bounded history window.
    /// # Errors
    /// Returns lookup errors, or rejects windows exceeding the bounded lookup budget.
    pub async fn submissions_for_history(
        &self,
        session_id: SessionId,
        events: &[SessionEvent],
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, ClientError> {
        let mut ids = std::collections::BTreeSet::new();
        for event in events {
            match &event.kind {
                SessionEventKind::SubmissionAccepted { submission } => {
                    ids.insert(submission.id.clone());
                }
                SessionEventKind::SubmissionCancelled { submission_id }
                | SessionEventKind::SubmissionContextObserved { submission_id, .. } => {
                    ids.insert(submission_id.clone());
                }
                _ => {}
            }
            if ids.len() > 256 {
                return Err(ClientError::Protocol("submission hydration window exceeds 256 identities; request a smaller history window".to_owned()));
            }
        }
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            let record = self.get_submission(session_id, id).await?.ok_or_else(|| {
                ClientError::Protocol(
                    "canonical submission referenced by history is unavailable".to_owned(),
                )
            })?;
            records.push(record);
        }
        Ok(records)
    }

    /// Read one retained submission without replaying session history.
    /// # Errors
    /// Returns transport, unavailable-projection, or unexpected-response errors.
    pub async fn get_submission(
        &self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
    ) -> Result<Option<bcode_session_models::SubmissionRecord>, ClientError> {
        match self
            .send_request(Request::GetSubmission {
                session_id,
                submission_id,
            })
            .await?
        {
            ResponsePayload::Submission { record } => Ok(record),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Send a user message to a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn send_user_message(
        &self,
        session_id: SessionId,
        text: String,
        placement: bcode_session_models::PromptPlacement,
    ) -> Result<MessageAcceptance, ClientError> {
        decode_message_acceptance(
            &self
                .send_request(Request::SendUserMessageWithPlacement {
                    session_id,
                    text,
                    placement,
                })
                .await?,
        )
    }

    /// Send a user message with immutable execution options for its admitted turn.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn send_user_message_with_execution(
        &self,
        session_id: SessionId,
        text: String,
        placement: bcode_session_models::PromptPlacement,
        execution: bcode_session_models::TurnExecutionOptions,
    ) -> Result<MessageAcceptance, ClientError> {
        decode_message_acceptance(
            &self
                .send_request(Request::SendUserMessageWithExecution {
                    session_id,
                    text,
                    placement,
                    execution,
                })
                .await?,
        )
    }

    /// Read the revision to supply to [`Self::set_session_model_checked`].
    ///
    /// # Errors
    /// Returns an error on transport failure, daemon rejection or an unexpected response.
    pub async fn session_model_revision(&self, session_id: SessionId) -> Result<u64, ClientError> {
        match self
            .send_request(Request::SessionModelRevision { session_id })
            .await?
        {
            ResponsePayload::SessionModelRevision { revision } => Ok(revision),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Set the model at the expected revision and return the resulting revision.
    ///
    /// # Errors
    /// Returns conflicts without retrying. Also fails on transport errors, other daemon
    /// rejections or an unexpected response.
    pub async fn set_session_model_checked(
        &self,
        session_id: SessionId,
        expected_revision: u64,
        provider_plugin_id: Option<String>,
        model_id: String,
        account_reference: Option<String>,
        external_auth_binding: Option<String>,
    ) -> Result<u64, ClientError> {
        match self
            .send_request(Request::SetSessionModelChecked {
                session_id,
                expected_revision,
                provider_plugin_id,
                model_id,
                account_reference,
                external_auth_binding,
            })
            .await?
        {
            ResponsePayload::SessionModelRevision { revision } => Ok(revision),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Set a session-specific model selection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn set_session_model(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
    ) -> Result<(), ClientError> {
        self.set_session_model_with_connection(session_id, provider_plugin_id, model_id, None)
            .await
    }

    /// Set a session-specific model selection that also selects an approved external
    /// credential connection, or clears one when `external_auth_binding` is `None`.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request, including an
    /// unapproved connection or a model its provider does not recommend for it.
    pub async fn set_session_model_with_connection(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        external_auth_binding: Option<String>,
    ) -> Result<(), ClientError> {
        let revision = self.session_model_revision(session_id).await?;
        self.set_session_model_checked(
            session_id,
            revision,
            provider_plugin_id,
            model_id,
            None,
            external_auth_binding,
        )
        .await?;
        Ok(())
    }

    /// Read a session's runtime permission mode.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request, such as for
    /// an unknown session or a daemon without runtime permission modes.
    pub async fn session_permission_mode(
        &self,
        session_id: SessionId,
    ) -> Result<bcode_session_models::TurnPermissionMode, ClientError> {
        match self
            .send_request(Request::SessionPermissionMode { session_id })
            .await?
        {
            ResponsePayload::SessionPermissionMode { mode } => Ok(mode),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Step a session into or out of permission bypass at runtime; returns the mode now in
    /// effect. Never persisted: the daemon forgets it when it restarts.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request, such as for
    /// an unknown session or a daemon without runtime permission modes.
    pub async fn set_session_permission_mode(
        &self,
        session_id: SessionId,
        mode: bcode_session_models::TurnPermissionMode,
    ) -> Result<bcode_session_models::TurnPermissionMode, ClientError> {
        match self
            .send_request(Request::SetSessionPermissionMode { session_id, mode })
            .await?
        {
            ResponsePayload::SessionPermissionMode { mode } => Ok(mode),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
}

impl bcode_model::ProviderAccountModelsApplication for BcodeClient {
    async fn provider_account_models(
        &self,
    ) -> Result<Vec<bcode_model::ProviderAccountModels>, String> {
        Self::provider_account_models(self)
            .await
            .map_err(|_| "account model discovery failed".to_owned())
    }
}

impl BcodeClient {
    /// Discover account-scoped models using this caller's configuration.
    ///
    /// # Errors
    /// Returns an error on transport failure or unavailable caller configuration.
    pub async fn provider_account_models(
        &self,
    ) -> Result<Vec<bcode_model::ProviderAccountModels>, ClientError> {
        match self.send_request(Request::ProviderAccountModels).await? {
            ResponsePayload::ProviderAccountModels { accounts } => Ok(accounts),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Persist a model and exact account reference, without changing defaults.
    ///
    /// # Errors
    /// Returns an error for unavailable, incompatible or out-of-scope accounts/models,
    /// session admission failures, or transport failure.
    pub async fn set_session_model_with_account(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        account_reference: String,
    ) -> Result<(), ClientError> {
        let revision = self.session_model_revision(session_id).await?;
        self.set_session_model_checked(
            session_id,
            revision,
            provider_plugin_id,
            model_id,
            Some(account_reference),
            None,
        )
        .await?;
        Ok(())
    }

    /// Apply/read account routing bound to this session's effective configuration.
    /// # Errors
    /// Fails on transport, invalid scope/account, or unavailable durable state.
    pub async fn account_routing(
        &self,
        session_id: SessionId,
    ) -> Result<bcode_provider_auth_models::AccountRouting, ClientError> {
        match self
            .send_request(Request::AccountRouting { session_id })
            .await?
        {
            ResponsePayload::AccountRouting { routing } => Ok(routing),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply/read account routing bound to this session's effective configuration.
    /// # Errors
    /// Fails on transport, invalid scope/account, or unavailable durable state.
    pub async fn set_account_routing(
        &self,
        session_id: SessionId,
        request: bcode_provider_auth_models::SetAccountRoutingRequest,
    ) -> Result<bcode_provider_auth_models::AccountRouting, ClientError> {
        match self
            .send_request(Request::SetAccountRouting {
                session_id,
                request,
            })
            .await?
        {
            ResponsePayload::AccountRouting { routing } => Ok(routing),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply/read account routing bound to this session's effective configuration.
    /// # Errors
    /// Fails on transport, invalid scope/account, or unavailable durable state.
    pub async fn set_account_pause(
        &self,
        session_id: SessionId,
        request: bcode_provider_auth_models::SetAccountPauseRequest,
    ) -> Result<bcode_provider_auth_models::AccountRouting, ClientError> {
        match self
            .send_request(Request::SetAccountPause {
                session_id,
                request,
            })
            .await?
        {
            ResponsePayload::AccountRouting { routing } => Ok(routing),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply/read account routing bound to this session's effective configuration.
    /// # Errors
    /// Fails on transport, invalid scope/account, or unavailable durable state.
    pub async fn rename_account(
        &self,
        session_id: SessionId,
        request: bcode_provider_auth_models::RenameAccountRequest,
    ) -> Result<bcode_provider_auth_models::AccountRouting, ClientError> {
        match self
            .send_request(Request::RenameAccount {
                session_id,
                request,
            })
            .await?
        {
            ResponsePayload::AccountRouting { routing } => Ok(routing),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List portable, secret-free auth-pool status.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or returns an unexpected response.
    pub async fn auth_pool_list(
        &self,
    ) -> Result<Vec<bcode_provider_auth_models::AuthPoolSummary>, ClientError> {
        match self.send_request(Request::AuthPoolList).await? {
            ResponsePayload::AuthPoolList { pools } => Ok(pools),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Persist or clear an interactive preferred profile for an auth pool.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the pool/profile.
    pub async fn set_auth_pool_preference(
        &self,
        pool: String,
        profile: Option<String>,
    ) -> Result<(), ClientError> {
        self.apply_auth_pool_preference(bcode_provider_auth_models::SetAuthPoolPreferenceRequest {
            pool,
            profile,
        })
        .await
    }

    /// Read registered providers and owned declared/runtime accounts without credentials.
    /// # Errors
    /// Fails on transport, caller configuration, or authoritative registry errors.
    pub async fn account_lifecycle_catalog(
        &self,
    ) -> Result<bcode_provider_auth_models::application::AccountLifecycleCatalog, ClientError> {
        match self.send_request(Request::AccountLifecycleCatalog).await? {
            ResponsePayload::AccountLifecycleCatalog { catalog } => Ok(catalog),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply a portable auth-pool preference request through the daemon boundary.
    ///
    /// # Errors
    /// Returns an error if transport fails or the daemon rejects the preference.
    pub async fn apply_auth_pool_preference(
        &self,
        request: bcode_provider_auth_models::SetAuthPoolPreferenceRequest,
    ) -> Result<(), ClientError> {
        let bcode_provider_auth_models::SetAuthPoolPreferenceRequest { pool, profile } = request;
        match self
            .send_request(Request::SetAuthPoolPreference { pool, profile })
            .await?
        {
            ResponsePayload::AuthPoolPreferenceSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Set a session-specific reasoning selection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn set_session_reasoning(
        &self,
        session_id: SessionId,
        effort: Option<String>,
        summary: Option<String>,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::SetSessionReasoning {
                session_id,
                effort,
                summary,
            })
            .await?
        {
            ResponsePayload::SessionModelSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Append a durable presentation-only note to a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the note.
    pub async fn append_presentation_note(
        &self,
        session_id: SessionId,
        source_id: String,
        note_id: String,
        text: String,
        format: bcode_command::CommandTextFormat,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::AppendPresentationNote {
                session_id,
                source_id,
                note_id,
                text,
                format,
            })
            .await?
        {
            ResponsePayload::PresentationNoteAppended => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return active model metadata for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_model_status(
        &self,
        session_id: SessionId,
    ) -> Result<bcode_model::SessionModelStatus, ClientError> {
        match self
            .send_request(Request::SessionModelStatus { session_id })
            .await?
        {
            ResponsePayload::SessionModelStatus { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return active model metadata for a new draft session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn default_model_status(
        &self,
    ) -> Result<bcode_model::SessionModelStatus, ClientError> {
        match self.send_request(Request::DefaultModelStatus).await? {
            ResponsePayload::SessionModelStatus { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return available models for a provider.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_model_list(
        &self,
        provider_plugin_id: Option<String>,
    ) -> Result<bcode_model::ModelList, ClientError> {
        match self
            .send_request(Request::SessionModelList { provider_plugin_id })
            .await?
        {
            ResponsePayload::SessionModelList { models, .. } => Ok(models),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Probe exact models with explicit quota consent and persist scoped availability.
    ///
    /// # Errors
    /// Returns an error for invalid bounds, missing consent, unavailable provider setup,
    /// incompatible reports, or daemon communication failure.
    pub async fn check_models(
        &self,
        session_id: Option<SessionId>,
        provider_plugin_id: Option<String>,
        model_ids: Vec<String>,
        timeout_seconds: u64,
        allow_provider_requests: bool,
    ) -> Result<bcode_model::ModelCheckReport, ClientError> {
        self.check_models_with_id(
            SessionId::new().to_string(),
            session_id,
            provider_plugin_id,
            model_ids,
            timeout_seconds,
            allow_provider_requests,
        )
        .await
    }

    /// Probe models with a caller-retained cancellation identity.
    ///
    /// # Errors
    /// Rejects invalid identities, bounds or consent; reports daemon/protocol failures.
    pub async fn check_models_with_id(
        &self,
        check_id: String,
        session_id: Option<SessionId>,
        provider_plugin_id: Option<String>,
        model_ids: Vec<String>,
        timeout_seconds: u64,
        allow_provider_requests: bool,
    ) -> Result<bcode_model::ModelCheckReport, ClientError> {
        if check_id.is_empty()
            || check_id.len() > 128
            || !check_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(ClientError::UnexpectedResponse);
        }
        if !allow_provider_requests
            || model_ids.is_empty()
            || model_ids.len() > 16
            || !(1..=60).contains(&timeout_seconds)
            || model_ids
                .iter()
                .any(|id| id.trim().is_empty() || id.len() > 256)
        {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::CheckModels {
                check_id,
                session_id,
                provider_plugin_id,
                model_ids,
                timeout_seconds,
                allow_provider_requests,
            })
            .await?
        {
            ResponsePayload::CheckModels { result_json } => {
                serde_json::from_str(&result_json).map_err(|_| ClientError::UnexpectedResponse)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request provider cancellation without claiming terminal settlement.
    ///
    /// # Errors
    /// Returns daemon communication, ownership or protocol errors.
    pub async fn cancel_model_check(&self, check_id: String) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelModelCheck { check_id })
            .await?
        {
            ResponsePayload::ModelCheckCancellationRequested {
                cancellation_requested,
            } => Ok(cancellation_requested),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List models in the same effective session scope used for model checks.
    ///
    /// # Errors
    /// Returns selection, daemon communication or protocol errors.
    pub async fn session_model_list_for_session(
        &self,
        session_id: SessionId,
        provider_plugin_id: Option<String>,
    ) -> Result<bcode_model::ModelList, ClientError> {
        match self
            .send_request(Request::SessionModelListForSession {
                session_id,
                provider_plugin_id,
            })
            .await?
        {
            ResponsePayload::SessionModelList { models, .. } => Ok(models),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read exact turn-correlated transient consumer evidence without canonical replay.
    ///
    /// # Errors
    /// Rejects invalid identities, unknown versions, oversized or mismatched snapshots,
    /// and incompatible transport responses. Absence is unknown, never zero calls.
    pub async fn turn_judgement_observation(
        &self,
        session_id: SessionId,
        turn_id: &str,
    ) -> Result<Option<bcode_model::judgement::TurnJudgementObservation>, ClientError> {
        if turn_id.is_empty() || turn_id.len() > 128 {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::TurnJudgementObservation {
                session_id,
                turn_id: turn_id.into(),
            })
            .await?
        {
            ResponsePayload::TurnJudgementObservation {
                observation_json: Some(json),
            } if json.len() <= bcode_model::judgement::MAX_TURN_OBSERVATION_BYTES => {
                let observation: bcode_model::judgement::TurnJudgementObservation =
                    serde_json::from_str(&json).map_err(|_| ClientError::UnexpectedResponse)?;
                observation
                    .validate()
                    .map_err(|_| ClientError::UnexpectedResponse)?;
                if observation.session_id != session_id.to_string()
                    || observation.turn_id != turn_id
                {
                    return Err(ClientError::UnexpectedResponse);
                }
                Ok(Some(observation))
            }
            ResponsePayload::TurnJudgementObservation {
                observation_json: None,
            } => Ok(None),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded disposable advisory labels without replaying session history.
    /// Labels may be absent after eviction or daemon restart; they confer no authority.
    ///
    /// # Errors
    /// Returns an error for transport failure or an incompatible response.
    pub async fn session_categorization(
        &self,
        session_id: SessionId,
    ) -> Result<Option<bcode_session_models::SessionCategorization>, ClientError> {
        match self
            .send_request(Request::SessionCategorization { session_id })
            .await?
        {
            ResponsePayload::SessionCategorization { categorization } => Ok(categorization),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Rank a bounded caller-eligible page using plugin-owned advisory category semantics.
    ///
    /// # Errors
    /// Returns transport, unavailable-plugin, invalid-input or incompatible-response errors.
    pub async fn rank_session_categories(
        &self,
        request: &bcode_session_models::SessionCategoryRankRequest,
    ) -> Result<bcode_session_models::SessionCategoryRankResponse, ClientError> {
        let payload = serde_json::to_vec(request).map_err(|_| ClientError::UnexpectedResponse)?;
        let response = self
            .call_plugin_service(
                bcode_session_models::CATEGORIZATION_INTERFACE_ID.to_owned(),
                bcode_session_models::OP_RANK_CATEGORIZATION.to_owned(),
                payload,
            )
            .await?;
        if response.error.is_some() {
            return Err(ClientError::UnexpectedResponse);
        }
        let ranking: bcode_session_models::SessionCategoryRankResponse =
            serde_json::from_slice(&response.payload)
                .map_err(|_| ClientError::UnexpectedResponse)?;
        ranking
            .validate_for(request)
            .map_err(|_| ClientError::UnexpectedResponse)?;
        Ok(ranking)
    }

    /// Request an advisory judgement; absence retains baseline behavior.
    ///
    /// # Errors
    /// Returns an error for oversized requests, transport failure or invalid responses.
    pub async fn optional_judge(
        &self,
        request: &bcode_model::judgement::OptionalRequest,
    ) -> Result<bcode_model::judgement::OptionalResponse, ClientError> {
        let request_json =
            serde_json::to_string(request).map_err(|_| ClientError::UnexpectedResponse)?;
        if request_json.len() > bcode_model::judgement::MAX_REQUEST_BYTES {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::OptionalJudge { request_json })
            .await?
        {
            ResponsePayload::OptionalJudgement { result_json }
                if result_json.len() <= bcode_model::judgement::MAX_RESPONSE_BYTES =>
            {
                let response: bcode_model::judgement::OptionalResponse =
                    serde_json::from_str(&result_json)
                        .map_err(|_| ClientError::UnexpectedResponse)?;
                Ok(response)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Select original request-only context through plugin policy and central access.
    ///
    /// # Errors
    /// Returns transport errors or rejects oversized/malformed boundary responses.
    pub async fn select_optional_context(
        &self,
        request: &bcode_session_models::ContextSelectionRequest,
    ) -> Result<bcode_session_models::ContextSelectionResponse, ClientError> {
        let request_json =
            serde_json::to_string(request).map_err(|_| ClientError::UnexpectedResponse)?;
        if request_json.len() > bcode_model::judgement::MAX_REQUEST_BYTES {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::SelectOptionalContext { request_json })
            .await?
        {
            ResponsePayload::OptionalContextSelection { result_json }
                if result_json.len() <= bcode_model::judgement::MAX_RESPONSE_BYTES =>
            {
                let response: bcode_session_models::ContextSelectionResponse =
                    serde_json::from_str(&result_json)
                        .map_err(|_| ClientError::UnexpectedResponse)?;
                let original: std::collections::BTreeSet<_> = request
                    .candidates
                    .iter()
                    .map(|candidate| &candidate.id)
                    .collect();
                let ordered: std::collections::BTreeSet<_> = response.ordered_ids.iter().collect();
                let matching_order_length = response.ordered_ids.len() == request.candidates.len();
                if original != ordered
                    || !matching_order_length
                    || request
                        .candidates
                        .iter()
                        .zip(&response.ordered_ids)
                        .any(|(candidate, id)| candidate.protected && candidate.id != *id)
                    || response.included_ids.iter().any(|id| !ordered.contains(id))
                    || response
                        .included_ids
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        != response.included_ids.len()
                    || request.candidates.iter().any(|candidate| {
                        candidate.protected && !response.included_ids.contains(&candidate.id)
                    })
                {
                    return Err(ClientError::UnexpectedResponse);
                }
                Ok(response)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Rank already pressure-checked bounded evidence; admission stays with the producer.
    /// Absence preserves baseline on off, no-key, error, or unavailable consumer.
    /// Dropping this request future does not promise daemon-side cancellation.
    ///
    /// # Errors
    /// Returns transport errors or rejects malformed/oversized requests and responses.
    pub async fn rank_optional_context(
        &self,
        task: &str,
        candidates: &[bcode_session_models::JudgementContextCandidate],
    ) -> Result<Option<Vec<String>>, ClientError> {
        let response = self
            .select_optional_context(&bcode_session_models::ContextSelectionRequest {
                task: task.into(),
                candidates: candidates.to_vec(),
                budget_bytes: None,
            })
            .await?;
        Ok(response.applied.then_some(response.ordered_ids))
    }

    /// Probe one exact judgement selection without changing session state.
    ///
    /// # Errors
    /// Returns an error for oversized selections, transport failure or invalid responses.
    pub async fn verify_judgement(
        &self,
        selection: &bcode_model::judgement::SetupSelection,
    ) -> Result<bcode_model::judgement::VerificationResult, ClientError> {
        let selection_json =
            serde_json::to_string(selection).map_err(|_| ClientError::UnexpectedResponse)?;
        if selection_json.len() > 1024 {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::JudgementVerify { selection_json })
            .await?
        {
            ResponsePayload::JudgementVerified { result_json } if result_json.len() <= 4096 => {
                serde_json::from_str(&result_json).map_err(|_| ClientError::UnexpectedResponse)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return bounded, secret-free judgement setup options from the connected daemon.
    /// Discovery indicates advertised capability, not successful remote authentication.
    ///
    /// # Errors
    /// Returns a client error when the daemon cannot be reached or the catalog is invalid.
    pub async fn judgement_setup(
        &self,
    ) -> Result<bcode_model::judgement::SetupCatalog, ClientError> {
        match self.send_request(Request::JudgementSetup).await? {
            ResponsePayload::JudgementSetup { catalog_json } if catalog_json.len() <= 262_144 => {
                serde_json::from_str(&catalog_json).map_err(|_| ClientError::UnexpectedResponse)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Recheck a selected evaluator and its exact account against the connected daemon.
    /// This does not perform an upstream evaluation or prove an API key is valid.
    ///
    /// # Errors
    /// Returns a client error when the daemon is unavailable or rejects this check.
    pub async fn validate_judgement_setup(
        &self,
        selection: &bcode_model::judgement::SetupSelection,
    ) -> Result<bool, ClientError> {
        let selection_json =
            serde_json::to_string(selection).map_err(|_| ClientError::UnexpectedResponse)?;
        if selection_json.len() > 1024 {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::JudgementSetupValidate { selection_json })
            .await?
        {
            ResponsePayload::JudgementSetupValidated { available } => Ok(available),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Evaluate named questions with a non-conversational model. A named auth profile must be
    /// owned by the provider; an empty name explicitly selects its declared environment keys.
    /// This does not create a session or select a chat turn model.
    ///
    /// # Errors
    /// Returns a client error if the daemon is unavailable or rejects the invocation.
    /// An empty `auth_profile` explicitly selects provider-declared daemon environment keys;
    /// a named profile never falls back to ambient keys.
    pub async fn judge(
        &self,
        provider_plugin_id: String,
        auth_profile: String,
        request: bcode_model::judgement::Request,
    ) -> Result<bcode_model::judgement::Response, ClientError> {
        bcode_model::judgement::validate_request(&request)
            .map_err(|_| ClientError::UnexpectedResponse)?;
        let request_json =
            serde_json::to_string(&request).map_err(|_| ClientError::UnexpectedResponse)?;
        if request_json.len() > bcode_model::judgement::MAX_REQUEST_BYTES {
            return Err(ClientError::UnexpectedResponse);
        }
        match self
            .send_request(Request::Judge {
                provider_plugin_id,
                auth_profile,
                request_json,
            })
            .await?
        {
            ResponsePayload::Judgement { result_json } => {
                if result_json.len() > bcode_model::judgement::MAX_RESPONSE_BYTES {
                    return Err(ClientError::UnexpectedResponse);
                }
                serde_json::from_str(&result_json).map_err(|_| ClientError::UnexpectedResponse)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Check whether an exact resolved model is visible in the application's provider catalog.
    ///
    /// This is a read-only discovery check, not proof that a remote inference request will succeed.
    /// A model absent from a partial catalog is unverified and returns false, not unsupported.
    ///
    /// # Errors
    /// Returns an error when catalog discovery cannot complete.
    pub async fn model_available_for_setup(
        &self,
        provider_plugin_id: String,
        model_id: &str,
    ) -> Result<bool, ClientError> {
        let models = self.session_model_list(Some(provider_plugin_id)).await?;
        Ok(models.models.iter().any(|model| {
            model.model_id == model_id
                && matches!(model.visibility, bcode_model::ModelVisibility::Visible)
        }))
    }

    /// Request cancellation of the active model turn for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_session_turn(&self, session_id: SessionId) -> Result<bool, ClientError> {
        self.cancel_session_turn_with_options(session_id, false)
            .await
    }

    /// Request cancellation of the active model turn and optionally clear queued commands.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_session_turn_with_options(
        &self,
        session_id: SessionId,
        clear_queue: bool,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelSessionTurn {
                session_id,
                expected_turn_id: None,
                clear_queue,
            })
            .await?
        {
            ResponsePayload::TurnCancellationRequested { cancelled } => Ok(cancelled),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cancellation only of the specified live or interrupted turn.
    ///
    /// An interrupted turn is ended without replaying tools. Prior effects remain unverifiable.
    /// Never clears queued work. A true acknowledgement is not by itself a terminal observation.
    ///
    /// # Errors
    ///
    /// Returns an error when transport fails or the daemon rejects the request.
    pub async fn cancel_exact_session_turn(
        &self,
        session_id: SessionId,
        turn_id: String,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelSessionTurn {
                session_id,
                expected_turn_id: Some(turn_id),
                clear_queue: false,
            })
            .await?
        {
            ResponsePayload::TurnCancellationRequested { cancelled } => Ok(cancelled),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Atomically create one logical workflow and its initial draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the authored document.
    pub async fn create_authored_workflow(
        &self,
        request: bcode_workflow::CreateAuthoredWorkflowRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        ClientError,
    > {
        match self
            .send_request(Request::CreateAuthoredWorkflow(request))
            .await?
        {
            ResponsePayload::AuthoredWorkflowCreated { workflow, draft } => Ok((workflow, *draft)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply one already-lowered portable source through the canonical authored-workflow lifecycle.
    ///
    /// The operation creates an absent logical workflow or performs at most one optimistic
    /// replacement of an existing source draft. It never publishes, activates, starts, or retries
    /// a conflict.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects canonical state, or the logical
    /// workflow exists without the selected source-draft identity.
    pub async fn apply_workflow_source(
        &self,
        source_format: bcode_workflow::WorkflowSourceFormat,
        source: String,
        draft_id: String,
    ) -> Result<bcode_workflow::WorkflowSourceApplyResult, ClientError> {
        match self
            .send_request(Request::ApplyWorkflowSource(
                bcode_workflow::ApplyWorkflowSourceRequest {
                    source_format,
                    source,
                    draft_id,
                },
            ))
            .await?
        {
            ResponsePayload::WorkflowSourceApplied { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply one bounded renderer-neutral semantic edit batch.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the operation boundary.
    pub async fn apply_workflow_draft_edits(
        &self,
        request: bcode_workflow::ApplyWorkflowDraftEditsRequest,
    ) -> Result<bcode_workflow::WorkflowDraftEditResult, ClientError> {
        match self
            .send_request(Request::ApplyWorkflowDraftEdits(request))
            .await?
        {
            ResponsePayload::WorkflowDraftEditResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Replace one exact authored-workflow draft generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the authored document.
    pub async fn update_workflow_draft(
        &self,
        request: bcode_workflow::UpdateWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftUpdateResult, ClientError> {
        match self
            .send_request(Request::UpdateWorkflowDraft(request))
            .await?
        {
            ResponsePayload::WorkflowDraftUpdateResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Publish one exact draft generation, optionally activating the new immutable revision.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects publication.
    pub async fn publish_workflow_draft(
        &self,
        request: bcode_workflow::PublishWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowPublicationResult, ClientError> {
        match self
            .send_request(Request::PublishWorkflowDraft(request))
            .await?
        {
            ResponsePayload::WorkflowPublicationResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Publish one exact draft and then attempt separately reported durable run admission.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the operation before its
    /// publication outcome can be produced.
    pub async fn publish_and_start_workflow(
        &self,
        request: bcode_workflow::PublishAndStartWorkflowRequest,
    ) -> Result<bcode_workflow::WorkflowPublishAndStartResult, ClientError> {
        match self
            .send_request(Request::PublishAndStartWorkflow(Box::new(request)))
            .await?
        {
            ResponsePayload::WorkflowPublishAndStartResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Compare-and-set one immutable revision as active.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects activation.
    pub async fn activate_workflow_revision(
        &self,
        request: bcode_workflow::ActivateWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, ClientError> {
        match self
            .send_request(Request::ActivateWorkflowRevision(request))
            .await?
        {
            ResponsePayload::WorkflowActivationResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Archive or unarchive one logical authored workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the mutation.
    pub async fn set_authored_workflow_archived(
        &self,
        request: bcode_workflow::SetAuthoredWorkflowArchivedRequest,
    ) -> Result<bcode_workflow::AuthoredWorkflowSnapshot, ClientError> {
        match self
            .send_request(Request::SetAuthoredWorkflowArchived(request))
            .await?
        {
            ResponsePayload::AuthoredWorkflowArchived { workflow } => Ok(workflow),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Discard one exact mutable draft generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the mutation.
    pub async fn discard_workflow_draft(
        &self,
        request: bcode_workflow::DiscardWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, ClientError> {
        match self
            .send_request(Request::DiscardWorkflowDraft(request))
            .await?
        {
            ResponsePayload::WorkflowDraftDiscardResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Fork one exact draft or immutable revision into a new generation-1 draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the source/identity.
    pub async fn fork_workflow_draft(
        &self,
        request: bcode_workflow::ForkWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftSnapshot, ClientError> {
        match self
            .send_request(Request::ForkWorkflowDraft(request))
            .await?
        {
            ResponsePayload::WorkflowDraftForked { draft } => Ok(*draft),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Create one revision-bound workflow preset.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the preset.
    pub async fn create_workflow_preset(
        &self,
        request: bcode_workflow::CreateWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowPresetSnapshot, ClientError> {
        match self
            .send_request(Request::CreateWorkflowPreset(request))
            .await?
        {
            ResponsePayload::WorkflowPresetCreated { preset } => Ok(preset),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Replace one exact workflow preset generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the preset.
    pub async fn update_workflow_preset(
        &self,
        request: bcode_workflow::UpdateWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowPresetUpdateResult, ClientError> {
        match self
            .send_request(Request::UpdateWorkflowPreset(request))
            .await?
        {
            ResponsePayload::WorkflowPresetUpdateResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Delete one exact workflow preset generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects deletion.
    pub async fn delete_workflow_preset(
        &self,
        request: bcode_workflow::DeleteWorkflowPresetRequest,
    ) -> Result<bcode_workflow::WorkflowAuthoringMutationResult, ClientError> {
        match self
            .send_request(Request::DeleteWorkflowPreset(request))
            .await?
        {
            ResponsePayload::WorkflowPresetDeleteResult { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Export one exact immutable authored revision.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the revision is unavailable.
    pub async fn export_workflow_revision(
        &self,
        request: bcode_workflow::ExportWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowExportBundle, ClientError> {
        match self
            .send_request(Request::ExportWorkflowRevision(request))
            .await?
        {
            ResponsePayload::WorkflowRevisionExported { bundle } => Ok(*bundle),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Preview one portable import without mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the bundle is incompatible.
    pub async fn preview_workflow_import(
        &self,
        request: bcode_workflow::PreviewWorkflowImportRequest,
    ) -> Result<bcode_workflow::WorkflowImportPreview, ClientError> {
        match self
            .send_request(Request::PreviewWorkflowImport(request))
            .await?
        {
            ResponsePayload::WorkflowImportPreview { preview } => Ok(*preview),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Import one portable bundle as a new logical workflow and initial draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or import is incompatible/unauthorized.
    pub async fn import_workflow(
        &self,
        request: bcode_workflow::ImportWorkflowRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        ClientError,
    > {
        match self.send_request(Request::ImportWorkflow(request)).await? {
            ResponsePayload::WorkflowImported { workflow, draft } => Ok((workflow, *draft)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Import one portable bundle as a generation-1 draft in an existing logical workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or import is incompatible/unauthorized.
    pub async fn import_workflow_draft(
        &self,
        request: bcode_workflow::ImportWorkflowDraftRequest,
    ) -> Result<bcode_workflow::WorkflowDraftImportResult, ClientError> {
        match self
            .send_request(Request::ImportWorkflowDraft(request))
            .await?
        {
            ResponsePayload::WorkflowDraftImported { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Import one portable bundle as the exact next immutable revision of an existing workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or import is incompatible/unauthorized.
    pub async fn import_workflow_revision(
        &self,
        request: bcode_workflow::ImportWorkflowRevisionRequest,
    ) -> Result<bcode_workflow::WorkflowRevisionImportResult, ClientError> {
        match self
            .send_request(Request::ImportWorkflowRevision(request))
            .await?
        {
            ResponsePayload::WorkflowRevisionImported { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve and start one immutable authored-workflow revision.
    ///
    /// # Errors
    ///
    /// Returns an error when resolution, configuration, authorization, or durable run admission
    /// fails.
    pub async fn start_authored_workflow(
        &self,
        request: bcode_workflow::StartAuthoredWorkflowRequest,
    ) -> Result<bcode_workflow::AuthoredWorkflowRunStartResponse, ClientError> {
        match self
            .send_request(Request::StartAuthoredWorkflow(request))
            .await?
        {
            ResponsePayload::AuthoredWorkflowRunStarted(started) => Ok(started),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded logical authored workflows.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bound.
    pub async fn list_authored_workflows(
        &self,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        ClientError,
    > {
        match self
            .send_request(Request::ListAuthoredWorkflows { cursor, limit })
            .await?
        {
            ResponsePayload::AuthoredWorkflowList { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Get one logical authored workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn authored_workflow(
        &self,
        workflow_id: String,
    ) -> Result<Option<bcode_workflow::AuthoredWorkflowSnapshot>, ClientError> {
        match self
            .send_request(Request::GetAuthoredWorkflow { workflow_id })
            .await?
        {
            ResponsePayload::AuthoredWorkflowDescription { workflow } => Ok(workflow),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded aggregate authored-workflow inspection snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity/bound.
    pub async fn inspect_authored_workflow(
        &self,
        workflow_id: String,
        limit: usize,
    ) -> Result<Option<bcode_workflow::AuthoredWorkflowInspection>, ClientError> {
        match self
            .send_request(Request::InspectAuthoredWorkflow { workflow_id, limit })
            .await?
        {
            ResponsePayload::AuthoredWorkflowInspection { inspection } => {
                Ok(inspection.map(|inspection| *inspection))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded mutable drafts for one logical workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity/bound.
    pub async fn list_workflow_drafts(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowDraftSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        ClientError,
    > {
        match self
            .send_request(Request::ListWorkflowDrafts {
                workflow_id,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowDraftList { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Get one exact mutable workflow draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn workflow_draft(
        &self,
        workflow_id: String,
        draft_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowDraftSnapshot>, ClientError> {
        match self
            .send_request(Request::GetWorkflowDraft {
                workflow_id,
                draft_id,
            })
            .await?
        {
            ResponsePayload::WorkflowDraftDescription { draft } => Ok(draft.map(|draft| *draft)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded immutable published revisions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity/bound.
    pub async fn list_workflow_revisions(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowRevisionListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowRevisionSnapshot,
            bcode_workflow::WorkflowRevisionListCursor,
        >,
        ClientError,
    > {
        match self
            .send_request(Request::ListWorkflowRevisions {
                workflow_id,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowRevisionList { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Get one exact immutable published revision.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn workflow_revision(
        &self,
        workflow_id: String,
        revision: u64,
    ) -> Result<Option<bcode_workflow::WorkflowRevisionSnapshot>, ClientError> {
        match self
            .send_request(Request::GetWorkflowRevision {
                workflow_id,
                revision,
            })
            .await?
        {
            ResponsePayload::WorkflowRevisionDescription { revision } => {
                Ok(revision.map(|revision| *revision))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Inspect immutable revision facts with current derived requirement availability.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn workflow_revision_requirement_inspection(
        &self,
        workflow_id: String,
        revision: u64,
    ) -> Result<Option<bcode_workflow::WorkflowRevisionRequirementInspection>, ClientError> {
        match self
            .send_request(Request::InspectWorkflowRevisionRequirements {
                workflow_id,
                revision,
            })
            .await?
        {
            ResponsePayload::WorkflowRevisionRequirementInspection { inspection } => Ok(inspection),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded revision-bound presets.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity/bound.
    pub async fn list_workflow_presets(
        &self,
        workflow_id: String,
        cursor: Option<bcode_workflow::WorkflowAuthoringListCursor>,
        limit: usize,
    ) -> Result<
        bcode_workflow::WorkflowAuthoringPage<
            bcode_workflow::WorkflowPresetSnapshot,
            bcode_workflow::WorkflowAuthoringListCursor,
        >,
        ClientError,
    > {
        match self
            .send_request(Request::ListWorkflowPresets {
                workflow_id,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowPresetList { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Get one exact revision-bound preset.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn workflow_preset(
        &self,
        workflow_id: String,
        preset_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowPresetSnapshot>, ClientError> {
        match self
            .send_request(Request::GetWorkflowPreset {
                workflow_id,
                preset_id,
            })
            .await?
        {
            ResponsePayload::WorkflowPresetDescription { preset } => Ok(preset),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return the portable runtime-workflow authoring catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or catalog construction fails.
    pub async fn workflow_authoring_catalog(
        &self,
    ) -> Result<bcode_workflow::WorkflowAuthoringCatalogSnapshot, ClientError> {
        match self.send_request(Request::WorkflowAuthoringCatalog).await? {
            ResponsePayload::WorkflowAuthoringCatalog { catalog } => Ok(catalog),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Discover one bounded portable launch catalog for a workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or discovery/preview fails.
    pub async fn workflow_launch_catalog(
        &self,
        request: bcode_workflow::WorkflowLaunchCatalogRequest,
    ) -> Result<bcode_workflow::WorkflowLaunchCatalogPage, ClientError> {
        match self
            .send_request(Request::WorkflowLaunchCatalog(request))
            .await?
        {
            ResponsePayload::WorkflowLaunchCatalog { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Run catalog discovery with caller-owned interruption, without terminal dependencies.
    ///
    /// Tokenless requests first acquire admission. Interruption during admission waits for
    /// its bounded response to release the token. Ready interruption takes precedence over
    /// a simultaneously ready response at the local client. `None` means interrupted, not confirmed
    /// worker termination; active blocking work retains capacity until it exits.
    /// Dropping this future is not an explicit cancellation request. Lost responses may
    /// retain admission until expiry. No retries or durable resume are provided.
    ///
    /// # Errors
    /// Returns transport, protocol, discovery, or cancellation-request errors.
    pub async fn workflow_launch_catalog_until<F>(
        &self,
        mut request: bcode_workflow::WorkflowLaunchCatalogRequest,
        interrupted: F,
    ) -> Result<Option<bcode_workflow::WorkflowLaunchCatalogPage>, ClientError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        use bcode_workflow::WorkflowAuthoringApplication;
        tokio::pin!(interrupted);
        if let Some(token) = request
            .cursor
            .as_ref()
            .and_then(|cursor| cursor.result_token.clone())
        {
            let started = std::sync::atomic::AtomicBool::new(false);
            let page_request = async {
                started.store(true, std::sync::atomic::Ordering::Relaxed);
                self.workflow_launch_catalog(request).await
            };
            tokio::pin!(page_request);
            let result = tokio::select! {
                biased;
                () = &mut interrupted => {
                    if !started.load(std::sync::atomic::Ordering::Relaxed) {
                        self.cancel_workflow_discovery(token).await?;
                        return Ok(None);
                    }
                    // A completed page can rotate authority before cancellation reaches the
                    // server. Drain this bounded read and release its successor as well.
                    let cancellation = self.cancel_workflow_discovery(token).await;
                    let page = page_request.await;
                    if let Ok(page) = &page
                        && let Some(successor) = page.detail_token.clone().or_else(|| page.next_cursor.as_ref().and_then(|cursor| cursor.result_token.clone()))
                    {
                        self.cancel_workflow_discovery(successor).await?;
                    }
                    if !cancellation? {
                        page?;
                    }
                    return Ok(None);
                }
                result = &mut page_request => result?,
            };
            return Ok(Some(result));
        }
        if request.discovery_token.is_none() {
            let mut admission = request.clone();
            admission.incremental = true;
            let admission = self.workflow_launch_catalog(admission);
            tokio::pin!(admission);
            let (page, cancelled) = tokio::select! {
                biased;
                () = &mut interrupted => (admission.await?, true),
                page = &mut admission => (page?, false),
            };
            let token = page
                .discovery_token
                .clone()
                .ok_or(ClientError::UnexpectedResponse)?;
            if cancelled {
                self.cancel_workflow_discovery(token).await?;
                return Ok(None);
            }
            if request.incremental {
                return Ok(Some(page));
            }
            request.discovery_token = Some(token);
        }
        let token = request
            .discovery_token
            .clone()
            .ok_or(ClientError::UnexpectedResponse)?;
        let started = std::sync::atomic::AtomicBool::new(false);
        let page_request = async {
            started.store(true, std::sync::atomic::Ordering::Relaxed);
            self.workflow_launch_catalog(request).await
        };
        tokio::pin!(page_request);
        tokio::select! {
            biased;
            () = &mut interrupted => {
                if !started.load(std::sync::atomic::Ordering::Relaxed) {
                    self.cancel_workflow_discovery(token).await?;
                    return Ok(None);
                }
                let cancellation = self.cancel_workflow_discovery(token).await;
                let page = page_request.await;
                if let Ok(page) = &page {
                    let successor = page.discovery_token.clone().or_else(|| page.detail_token.clone()).or_else(|| page.next_cursor.as_ref().and_then(|cursor| cursor.result_token.clone()));
                    if let Some(successor) = successor {
                        self.cancel_workflow_discovery(successor).await?;
                    }
                }
                if !cancellation? {
                    page?;
                }
                Ok(None)
            }
            result = &mut page_request => result.map(Some),
        }
    }

    /// Inspect one exact workflow launch target without mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the source is unavailable or stale.
    pub async fn workflow_launch_detail(
        &self,
        request: bcode_workflow::WorkflowLaunchDetailRequest,
    ) -> Result<bcode_workflow::WorkflowLaunchDetail, ClientError> {
        match self
            .send_request(Request::WorkflowLaunchDetail(request))
            .await?
        {
            ResponsePayload::WorkflowLaunchDetail { detail } => Ok(*detail),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve detail with caller-owned interruption and bounded discovery requests.
    ///
    /// Tokenless discovered identities first reconcile a retained catalog. Only one page
    /// is received; exact detail lookup uses its retained index, not a second scan.
    /// Explicit source reads bypass discovery. `None` means interrupted, not confirmed
    /// termination of blocking work. Dropping the future is not explicit cancellation;
    /// response loss can retain resources until expiry. No durable resume is promised.
    ///
    /// # Errors
    /// Returns transport, protocol, discovery, detail, or cancellation-request errors.
    pub async fn workflow_launch_detail_until<F>(
        &self,
        mut request: bcode_workflow::WorkflowLaunchDetailRequest,
        interrupted: F,
    ) -> Result<Option<bcode_workflow::WorkflowLaunchDetail>, ClientError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        use bcode_workflow::WorkflowAuthoringApplication as _;
        tokio::pin!(interrupted);
        if request.catalog_token.is_none()
            && !matches!(
                request.source,
                bcode_workflow::WorkflowLaunchSourceIdentity::ExplicitSource { .. }
            )
        {
            let mut query = bcode_workflow::WorkflowLaunchCatalogRequest {
                version: request.version,
                workspace: request.workspace.clone(),
                incremental: true,
                retain_for_detail: true,
                discovery_token: None,
                limit: 1,
                cursor: None,
                search: None,
                source_kind: None,
                readiness: None,
            };
            loop {
                let Some(page) =
                    Box::pin(self.workflow_launch_catalog_until(query.clone(), &mut interrupted))
                        .await?
                else {
                    return Ok(None);
                };
                if let Some(token) = page.discovery_token {
                    query.discovery_token = Some(token);
                } else {
                    request.catalog_token =
                        Some(page.detail_token.ok_or(ClientError::UnexpectedResponse)?);
                    break;
                }
            }
        }
        let token = request.catalog_token.clone();
        let detail = self.workflow_launch_detail(request);
        tokio::pin!(detail);
        tokio::select! {
            biased;
            () = &mut interrupted => {
                if let Some(token) = token {
                    self.cancel_workflow_discovery(token).await?;
                }
                Ok(None)
            }
            result = &mut detail => result.map(Some),
        }
    }

    /// Read one bounded derived package publication receipt without mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the package identity is invalid.
    pub async fn workflow_package_publication(
        &self,
        package_id: String,
    ) -> Result<Option<bcode_workflow::WorkflowPackagePublicationReceipt>, ClientError> {
        match self
            .send_request(Request::GetWorkflowPackagePublication { package_id })
            .await?
        {
            ResponsePayload::WorkflowPackagePublication { receipt } => Ok(receipt),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Atomically apply one validated package plan through the daemon-owned workflow store.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, optimistic generations conflict, or
    /// the complete transaction cannot commit.
    pub async fn apply_workflow_package(
        &self,
        request: bcode_workflow::ApplyWorkflowPackageRequest,
    ) -> Result<bcode_workflow::WorkflowPackageMutationResult, ClientError> {
        match self
            .send_request(Request::ApplyWorkflowPackage(request))
            .await?
        {
            ResponsePayload::WorkflowPackageApplied { result } => Ok(*result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Atomically publish every exact package draft generation through the daemon-owned store.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, package facts drift, optimistic
    /// generations conflict, or the complete transaction cannot commit.
    pub async fn publish_workflow_package(
        &self,
        request: bcode_workflow::PublishWorkflowPackageRequest,
    ) -> Result<bcode_workflow::WorkflowPackageMutationResult, ClientError> {
        match self
            .send_request(Request::PublishWorkflowPackage(request))
            .await?
        {
            ResponsePayload::WorkflowPackagePublished { result } => Ok(*result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Validate and plan one bounded workflow package through the daemon-owned catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or package planning fails.
    pub async fn validate_workflow_package(
        &self,
        request: bcode_workflow::WorkflowPackageComputationRequest,
    ) -> Result<bcode_workflow::WorkflowPackageValidationResult, ClientError> {
        match self
            .send_request(Request::ValidateWorkflowPackage(request))
            .await?
        {
            ResponsePayload::WorkflowPackageValidated { result } => Ok(*result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Compile-preview one complete package plan through the daemon-owned catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or any package member cannot compile.
    pub async fn preview_workflow_package(
        &self,
        request: bcode_workflow::WorkflowPackagePreviewRequest,
    ) -> Result<bcode_workflow::WorkflowPackagePreview, ClientError> {
        match self
            .send_request(Request::PreviewWorkflowPackage(request))
            .await?
        {
            ResponsePayload::WorkflowPackagePreviewed { preview } => Ok(*preview),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Validate and lower one raw source through the daemon-owned catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or source lowering fails.
    pub async fn validate_workflow_source(
        &self,
        request: bcode_workflow::WorkflowSourceComputationRequest,
    ) -> Result<bcode_workflow::WorkflowSourceValidationResult, ClientError> {
        match self
            .send_request(Request::ValidateWorkflowSource(request))
            .await?
        {
            ResponsePayload::WorkflowSourceValidated { result } => Ok(*result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Lower and compile-preview one raw source through the daemon-owned catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or source compilation fails.
    pub async fn preview_workflow_source(
        &self,
        request: bcode_workflow::WorkflowSourcePreviewRequest,
    ) -> Result<bcode_workflow::WorkflowSourcePreviewResult, ClientError> {
        match self
            .send_request(Request::PreviewWorkflowSource(request))
            .await?
        {
            ResponsePayload::WorkflowSourcePreviewed { result } => Ok(*result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Validate one portable authoring document without durable mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or returns an incompatible response.
    pub async fn validate_workflow_authoring(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
    ) -> Result<bcode_workflow::WorkflowValidationReport, ClientError> {
        self.validate_workflow_authoring_with_control(
            document,
            bcode_workflow::WorkflowComputationControl::default(),
        )
        .await
    }

    /// Validate one document with an explicit server-side deadline/cancellation identity.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, computation is cancelled/times out, or
    /// the response is incompatible.
    pub async fn validate_workflow_authoring_with_control(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        control: bcode_workflow::WorkflowComputationControl,
    ) -> Result<bcode_workflow::WorkflowValidationReport, ClientError> {
        match self
            .send_request(Request::ValidateWorkflowAuthoring { document, control })
            .await?
        {
            ResponsePayload::WorkflowAuthoringValidated { report } => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Compile and preview one authored workflow without persistence or dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or returns an incompatible response.
    pub async fn preview_workflow_compilation(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        configuration: Option<serde_json::Value>,
    ) -> Result<bcode_workflow::WorkflowCompilationPreview, ClientError> {
        self.preview_workflow_compilation_with_control(
            document,
            configuration,
            bcode_workflow::WorkflowComputationControl::default(),
        )
        .await
    }

    /// Compile and preview with an explicit server-side deadline/cancellation identity.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, computation is cancelled/times out, or
    /// the response is incompatible.
    pub async fn preview_workflow_compilation_with_control(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        configuration: Option<serde_json::Value>,
        control: bcode_workflow::WorkflowComputationControl,
    ) -> Result<bcode_workflow::WorkflowCompilationPreview, ClientError> {
        match self
            .send_request(Request::PreviewWorkflowCompilation {
                document,
                configuration,
                control,
            })
            .await?
        {
            ResponsePayload::WorkflowCompilationPreview { preview } => Ok(*preview),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cancellation of one exact authored-workflow validation or compilation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the operation identity.
    pub async fn cancel_workflow_computation(
        &self,
        operation_id: String,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelWorkflowComputation { operation_id })
            .await?
        {
            ResponsePayload::WorkflowComputationCancellationRequested { cancelled } => {
                Ok(cancelled)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly request incompatible workflow-store reset.
    ///
    /// The running daemon refuses this request because it owns the store; clients use the typed
    /// error to direct operators to the offline maintenance entry point.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or refuses online reset.
    pub async fn reset_incompatible_workflow_store(
        &self,
        confirm: String,
    ) -> Result<bcode_workflow_store::WorkflowStoreResetReceipt, ClientError> {
        match self
            .send_request(Request::ResetIncompatibleWorkflowStore { confirm })
            .await?
        {
            ResponsePayload::WorkflowStoreReset { receipt } => Ok(receipt),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded plugin-owned workflow templates with availability diagnostics.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bound.
    pub async fn list_workflow_templates(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_ipc::WorkflowTemplateDescription>, ClientError> {
        match self
            .send_request(Request::ListWorkflowTemplates { limit })
            .await?
        {
            ResponsePayload::WorkflowTemplateList { templates } => Ok(templates),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Describe one exact loaded plugin-owned workflow template.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity.
    pub async fn describe_workflow_template(
        &self,
        owner_plugin_id: String,
        template_id: String,
        template_version: u32,
    ) -> Result<Option<bcode_ipc::WorkflowTemplateDescription>, ClientError> {
        match self
            .send_request(Request::DescribeWorkflowTemplate {
                owner_plugin_id,
                template_id,
                template_version,
            })
            .await?
        {
            ResponsePayload::WorkflowTemplateDescription { template } => {
                Ok(template.map(|template| *template))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start one exact loaded plugin-owned workflow template.
    ///
    /// # Errors
    ///
    /// Returns an error when requirements are unavailable, configuration is invalid, or the
    /// daemon cannot register and start the exact compiled definition.
    pub async fn start_workflow_template(
        &self,
        request: bcode_workflow::WorkflowTemplateStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, ClientError> {
        match self
            .send_request(Request::StartWorkflowTemplate(request))
            .await?
        {
            ResponsePayload::WorkflowTemplateStarted(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Instantiate a maintainable plugin template as a normal mutable authored draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, the template is unavailable, or
    /// authored-state creation is rejected.
    pub async fn instantiate_workflow_template(
        &self,
        request: bcode_workflow::WorkflowTemplateInstantiationRequest,
    ) -> Result<
        (
            bcode_workflow::AuthoredWorkflowSnapshot,
            bcode_workflow::WorkflowDraftSnapshot,
        ),
        ClientError,
    > {
        match self
            .send_request(Request::InstantiateWorkflowTemplate(request))
            .await?
        {
            ResponsePayload::AuthoredWorkflowCreated { workflow, draft } => Ok((workflow, *draft)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Durably register one structurally validated compiled workflow definition.
    ///
    /// Re-registering byte-identical content is idempotent. Reusing an exact identity/version for
    /// different content fails closed.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the definition contract.
    pub async fn register_workflow_definition(
        &self,
        request: bcode_workflow::WorkflowDefinitionRegistrationRequest,
    ) -> Result<bcode_workflow::StoredWorkflowDefinition, ClientError> {
        match self
            .send_request(Request::RegisterWorkflowDefinition(request))
            .await?
        {
            ResponsePayload::WorkflowDefinitionRegistered { definition } => Ok(definition),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Register an exact typed definition and start one associated durable workflow through one
    /// retry-safe daemon operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects identity, definition, input,
    /// binding, or execution context.
    pub async fn start_workflow(
        &self,
        request: bcode_workflow::WorkflowStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, ClientError> {
        match self.send_request(Request::StartWorkflow(request)).await? {
            ResponsePayload::WorkflowRunStarted(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve and start one exact published package export.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, publication facts drift, or the exact
    /// authored revision cannot start.
    pub async fn start_workflow_package_export(
        &self,
        request: bcode_workflow::StartWorkflowPackageExportRequest,
    ) -> Result<bcode_workflow::WorkflowPackageExportRunStartResponse, ClientError> {
        match self
            .send_request(Request::StartWorkflowPackageExport(request))
            .await?
        {
            ResponsePayload::WorkflowPackageExportRunStarted(response) => Ok(*response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read a bounded, verified exhausted-repeat checkpoint.
    ///
    /// # Errors
    /// Returns transport errors or rejects ineligible/damaged state.
    pub async fn workflow_continuation_source(
        &self,
        run_id: String,
    ) -> Result<bcode_workflow::WorkflowContinuationSource, ClientError> {
        match self
            .send_request(Request::WorkflowContinuationSource { run_id })
            .await?
        {
            ResponsePayload::WorkflowContinuationSource(source) => Ok(*source),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly admit a retry-safe successor without reopening terminal execution.
    ///
    /// # Errors
    /// Returns transport errors, denied admission, or ownership/checkpoint conflicts.
    pub async fn continue_workflow(
        &self,
        request: bcode_workflow::WorkflowContinuationRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, ClientError> {
        match self
            .send_request(Request::ContinueWorkflow(request))
            .await?
        {
            ResponsePayload::WorkflowRunStarted(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request durable replacement through normal application admission.
    ///
    /// # Errors
    /// Returns an error for transport failure, denied admission, or ownership conflicts.
    pub async fn request_workflow_replacement(
        &self,
        request: bcode_workflow::WorkflowReplacementRequest,
    ) -> Result<bcode_workflow::WorkflowReplacementResponse, ClientError> {
        match self
            .send_request(Request::RequestWorkflowReplacement(request))
            .await?
        {
            ResponsePayload::WorkflowReplacementRequested(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Start one durable workflow from a registered exact definition.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the immutable execution
    /// context, definition identity, or run limits.
    pub async fn start_workflow_run(
        &self,
        request: bcode_workflow::WorkflowRunStartRequest,
    ) -> Result<bcode_workflow::WorkflowRunStartResponse, ClientError> {
        match self
            .send_request(Request::StartWorkflowRun(request))
            .await?
        {
            ResponsePayload::WorkflowRunStarted(response) => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Run one bounded non-mutating workflow doctor inspection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bound.
    pub async fn doctor_workflow_run(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowDoctorReport, ClientError> {
        match self
            .send_request(Request::DoctorWorkflowRun { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowDoctorReport { report } => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply one explicit typed repair resolution.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the attempt/resolution is invalid.
    pub async fn repair_workflow_attempt(
        &self,
        dispatch_identity: String,
        resolution: bcode_workflow::RepairResolution,
    ) -> Result<bcode_workflow::RepairResult, ClientError> {
        match self
            .send_request(Request::RepairWorkflowAttempt {
                dispatch_identity,
                resolution,
            })
            .await?
        {
            ResponsePayload::WorkflowAttemptRepaired { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded, checksum-verified durable workflow definitions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn list_workflow_definitions(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::StoredWorkflowDefinition>, ClientError> {
        match self
            .send_request(Request::ListWorkflowDefinitions { limit })
            .await?
        {
            ResponsePayload::WorkflowDefinitionList { definitions } => Ok(definitions),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Describe one exact durable workflow definition version.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn describe_workflow_definition(
        &self,
        definition_id: String,
        version: u32,
    ) -> Result<Option<bcode_workflow::StoredWorkflowDefinition>, ClientError> {
        match self
            .send_request(Request::DescribeWorkflowDefinition {
                definition_id,
                version,
            })
            .await?
        {
            ResponsePayload::WorkflowDefinitionDescription { definition } => Ok(definition),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Stage a run-owned graph candidate, without publishing topology or dispatching work.
    ///
    /// Returns true for new candidates and false for identical duplicate delivery.
    ///
    /// # Errors
    /// Returns an error for transport failure, policy denial (including unconfigured policy),
    /// invalid candidates, unverified authority, revision conflicts, or conflicting duplicates.
    pub async fn stage_workflow_run_graph_edit(
        &self,
        request: bcode_workflow::WorkflowRunGraphEditBatch,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::StageWorkflowRunGraphEdit { request })
            .await?
        {
            ResponsePayload::WorkflowRunGraphEditStaged { created } => Ok(created),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Inspect daemon-configured plugin delegation prerequisites; this grants no authority.
    ///
    /// # Errors
    /// Returns transport, unavailable-domain, invalid-identity or incompatible-response errors.
    pub async fn workflow_delegation_preflight(
        &self,
        plugin_id: String,
    ) -> Result<bcode_workflow::WorkflowDelegationPreflight, ClientError> {
        match self
            .send_request(Request::WorkflowDelegationPreflight {
                plugin_id: plugin_id.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowDelegationPreflight { result }
                if result.version == 1 && result.plugin_id == plugin_id =>
            {
                Ok(result)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Accept a staged publication; pending acceptance is not a committed revision.
    ///
    /// # Errors
    /// Returns transport, authorization, candidate, or unexpected-response errors.
    pub async fn accept_workflow_run_graph_publication(
        &self,
        request: bcode_workflow::WorkflowRunGraphEditBatch,
    ) -> Result<bcode_workflow::WorkflowRunGraphPublicationStatus, ClientError> {
        match self
            .send_request(Request::AcceptWorkflowRunGraphPublication { request })
            .await?
        {
            ResponsePayload::WorkflowRunGraphPublicationAccepted { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Publish an exact staged run-owned graph candidate with separate publication authorization.
    ///
    /// # Errors
    /// Returns transport, policy, candidate, reconciliation, or unexpected-response errors.
    pub async fn publish_workflow_run_graph_edit(
        &self,
        request: bcode_workflow::WorkflowRunGraphEditBatch,
    ) -> Result<u64, ClientError> {
        match self
            .send_request(Request::PublishWorkflowRunGraphEdit { request })
            .await?
        {
            ResponsePayload::WorkflowRunGraphEditPublished { revision } => Ok(revision),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded run-owned graph page.
    ///
    /// # Errors
    /// Returns an error for transport failures, missing or damaged graphs, invalid
    /// cursors or limits, or an expected revision that is no longer current.
    pub async fn inspect_workflow_run_graph(
        &self,
        request: bcode_workflow::WorkflowRunGraphPageRequest,
    ) -> Result<bcode_workflow::WorkflowRunGraphInspection, ClientError> {
        match self
            .send_request(Request::InspectWorkflowRunGraph { request })
            .await?
        {
            ResponsePayload::WorkflowRunGraphInspection { graph } => Ok(graph),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded aggregate workflow inspection snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, the run is absent, or a bounded
    /// canonical query fails.
    pub async fn inspect_workflow_run(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowRunInspection, ClientError> {
        match self
            .send_request(Request::InspectWorkflowRun { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowRunInspection { inspection } => Ok(*inspection),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one durable workflow run summary.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn workflow_run_status(
        &self,
        run_id: String,
    ) -> Result<Option<bcode_workflow_store::WorkflowRunSummary>, ClientError> {
        match self
            .send_request(Request::WorkflowRunStatus { run_id })
            .await?
        {
            ResponsePayload::WorkflowRunStatus { run } => Ok(run),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return the newest workflow run associated with one exact generic binding key.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded lookup.
    pub async fn associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
    ) -> Result<Option<bcode_workflow_store::WorkflowRunSummary>, ClientError> {
        match self
            .send_request(Request::AssociatedWorkflowRun { key })
            .await?
        {
            ResponsePayload::AssociatedWorkflowRun { run } => Ok(run),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Inspect the newest workflow run associated with one exact generic binding key.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or a bounded canonical query fails.
    pub async fn inspect_associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
        limit: usize,
    ) -> Result<Option<bcode_workflow::WorkflowRunInspection>, ClientError> {
        match self
            .send_request(Request::InspectAssociatedWorkflowRun { key, limit })
            .await?
        {
            ResponsePayload::AssociatedWorkflowRunInspection { inspection } => {
                Ok(inspection.map(|inspection| *inspection))
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Apply one lifecycle transition to the newest run for one generic binding key.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, lookup fails, or the transition is not
    /// valid for the associated run.
    /// Control one exact workflow run.
    ///
    /// # Errors
    /// Returns transport, ownership, policy, or transition errors from the application.
    pub async fn control_workflow_run(
        &self,
        run_id: String,
        action: bcode_workflow::WorkflowRunControlAction,
    ) -> Result<(Option<bcode_workflow::WorkflowRunSummary>, bool), ClientError> {
        match self
            .send_request(Request::ControlWorkflowRun { run_id, action })
            .await?
        {
            ResponsePayload::AssociatedWorkflowRunControlled { run, changed } => Ok((run, changed)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Control the newest run for one binding.
    ///
    /// # Errors
    /// Returns transport, ownership, policy, or transition errors from the application.
    pub async fn control_associated_workflow_run(
        &self,
        key: bcode_workflow::WorkflowRunBindingLookup,
        action: bcode_workflow::WorkflowRunControlAction,
    ) -> Result<(Option<bcode_workflow_store::WorkflowRunSummary>, bool), ClientError> {
        match self
            .send_request(Request::ControlAssociatedWorkflowRun { key, action })
            .await?
        {
            ResponsePayload::AssociatedWorkflowRunControlled { run, changed } => Ok((run, changed)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded renderer-neutral workflow run projection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_run_view(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<bcode_workflow_view_models::WorkflowRunView, ClientError> {
        match self
            .send_request(Request::WorkflowRunView { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowRunView { view } => Ok(*view),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read canonical identities across supported workflow representations.
    /// # Errors
    /// Returns transport, invalid bounds, or unavailable storage errors.
    pub async fn workflow_identity_catalog(
        &self,
        request: bcode_workflow_view_models::WorkflowIdentityCatalogRequest,
    ) -> Result<bcode_workflow_view_models::WorkflowIdentityCatalogPage, ClientError> {
        match self
            .send_request(Request::WorkflowIdentityCatalog { request })
            .await?
        {
            ResponsePayload::WorkflowIdentityCatalog { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded page in a retained, non-resumable workflow inventory snapshot.
    ///
    /// Recursively expand child runs using the same scan ID. Expiry/eviction is an
    /// observation failure, not idle evidence. Close the scan on completion or error.
    /// # Errors
    /// Returns transport, invalid cursor, unavailable snapshot or mismatched response errors.
    pub async fn workflow_activity_page(
        &self,
        request: bcode_workflow_view_models::WorkflowActivityPageRequest,
    ) -> Result<bcode_workflow_view_models::WorkflowActivityPage, ClientError> {
        let expected = request.clone();
        match self
            .send_request(Request::WorkflowActivityPage { request })
            .await?
        {
            ResponsePayload::WorkflowActivityPage { page }
                if page.version == bcode_workflow_view_models::WORKFLOW_ACTIVITY_VERSION
                    && page.run_id == expected.run_id
                    && page.root_run_id == expected.root_run_id
                    && page.section == expected.section
                    && expected
                        .scan_id
                        .as_ref()
                        .is_none_or(|id| id == &page.scan_id)
                    && expected
                        .expected_revision
                        .is_none_or(|revision| revision == page.revision) =>
            {
                Ok(page)
            }
            ResponsePayload::WorkflowActivityPage { .. } => Err(ClientError::Protocol(
                "unsupported or mismatched workflow activity page".into(),
            )),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Release a retained read snapshot without cancelling or mutating workflow execution.
    /// # Errors
    /// Returns transport, daemon cleanup or unexpected response errors.
    pub async fn workflow_activity_close(&self, scan_id: String) -> Result<(), ClientError> {
        match self
            .send_request(Request::WorkflowActivityClose { scan_id })
            .await?
        {
            ResponsePayload::WorkflowActivityClosed => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded scheduling page using an opaque application cursor.
    ///
    /// # Errors
    /// Returns transport, invalid request, or stale cursor errors.
    pub async fn workflow_scheduling_page(
        &self,
        request: bcode_workflow::WorkflowSchedulingPageRequest,
    ) -> Result<
        bcode_workflow::WorkflowSchedulingPage<bcode_workflow_view_models::WorkflowSchedulingView>,
        ClientError,
    > {
        match self
            .send_request(Request::WorkflowSchedulingPage { request })
            .await?
        {
            ResponsePayload::WorkflowSchedulingPage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded renderer-neutral workflow run catalog.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_catalog_view(
        &self,
        request: bcode_workflow_view_models::WorkflowCatalogRequest,
    ) -> Result<bcode_workflow_view_models::WorkflowCatalogView, ClientError> {
        match self
            .send_request(Request::WorkflowCatalogView { request })
            .await?
        {
            ResponsePayload::WorkflowCatalogView { view } => Ok(view),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded durable workflow run summaries.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn list_workflow_runs(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow_store::WorkflowRunSummary>, ClientError> {
        match self
            .send_request(Request::ListWorkflowRuns { limit })
            .await?
        {
            ResponsePayload::WorkflowRunList { runs } => Ok(runs),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return bounded canonical validated output values for one workflow run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_run_outputs(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowOutputInspection>, ClientError> {
        match self
            .send_request(Request::WorkflowRunOutputs { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowRunOutputs { outputs } => Ok(outputs),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request durable cancellation for one workflow run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_workflow_run(&self, run_id: String) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelWorkflowRun { run_id })
            .await?
        {
            ResponsePayload::WorkflowRunCancellationRequested { recorded } => Ok(recorded),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly reconcile nonterminal workflow runs whose coordinator daemon verifiably ended.
    ///
    /// With `apply == false` this only reports what would change.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn reconcile_orphaned_workflow_runs(
        &self,
        apply: bool,
        limit: usize,
    ) -> Result<bcode_workflow::OrphanedWorkflowRunReport, ClientError> {
        match self
            .send_request(Request::ReconcileOrphanedWorkflowRuns { apply, limit })
            .await?
        {
            ResponsePayload::OrphanedWorkflowRunsReconciled { report } => Ok(report),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Pause one running workflow before further scheduler admission.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the transition.
    pub async fn pause_workflow_run(&self, run_id: String) -> Result<bool, ClientError> {
        match self
            .send_request(Request::PauseWorkflowRun { run_id })
            .await?
        {
            ResponsePayload::WorkflowRunPaused { changed } => Ok(changed),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resume one paused workflow for subsequent scheduler admission.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the transition.
    pub async fn resume_workflow_run(&self, run_id: String) -> Result<bool, ClientError> {
        match self
            .send_request(Request::ResumeWorkflowRun { run_id })
            .await?
        {
            ResponsePayload::WorkflowRunResumed { changed } => Ok(changed),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly retry one exact latest failed workflow node attempt.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the exact activation/attempt is stale,
    /// unsafe, cancelled, or outside its retry budget.
    pub async fn retry_workflow_node(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        failed_attempt: u32,
    ) -> Result<bcode_workflow_store::WorkflowNodeRetryResult, ClientError> {
        match self
            .send_request(Request::RetryWorkflowNode {
                run_id,
                node_id,
                activation_id,
                failed_attempt,
            })
            .await?
        {
            ResponsePayload::WorkflowNodeRetried { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded durable input/approval waits for one run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn list_workflow_waits(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WaitingActivation>, ClientError> {
        match self
            .send_request(Request::ListWorkflowWaits { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowWaitList { waits } => Ok(waits),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve one exact durable input wait with schema-validated JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity, state, or value.
    pub async fn provide_workflow_input(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        value: serde_json::Value,
    ) -> Result<bcode_workflow_store::WaitingResolutionResult, ClientError> {
        match self
            .send_request(Request::ProvideWorkflowInput {
                run_id,
                node_id,
                activation_id,
                value,
            })
            .await?
        {
            ResponsePayload::WorkflowWaitResolved { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve one exact durable approval wait.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity or state.
    pub async fn resolve_workflow_approval(
        &self,
        run_id: String,
        node_id: String,
        activation_id: String,
        approved: bool,
    ) -> Result<bcode_workflow_store::WaitingResolutionResult, ClientError> {
        match self
            .send_request(Request::ResolveWorkflowApproval {
                run_id,
                node_id,
                activation_id,
                approved,
            })
            .await?
        {
            ResponsePayload::WorkflowWaitResolved { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded pending mutation approvals across all workflow runs.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn list_all_workflow_mutation_approvals(
        &self,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowMutationApprovalInspection>, ClientError> {
        match self
            .send_request(Request::ListWorkflowMutationApprovalsAll { limit })
            .await?
        {
            ResponsePayload::WorkflowMutationApprovalList { approvals } => Ok(approvals),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List bounded pending mutation approvals for one run.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn list_workflow_mutation_approvals(
        &self,
        run_id: String,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowMutationApprovalInspection>, ClientError> {
        match self
            .send_request(Request::ListWorkflowMutationApprovals { run_id, limit })
            .await?
        {
            ResponsePayload::WorkflowMutationApprovalList { approvals } => Ok(approvals),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve one exact durable mutation approval.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the identity or decision.
    pub async fn resolve_workflow_mutation_approval(
        &self,
        approval_id: String,
        decision: bcode_workflow::WorkflowMutationApprovalDecision,
    ) -> Result<bcode_workflow::WorkflowMutationApprovalResolution, ClientError> {
        match self
            .send_request(Request::ResolveWorkflowMutationApproval {
                approval_id,
                decision,
            })
            .await?
        {
            ResponsePayload::WorkflowMutationApprovalResolved { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded page of workflow attempts.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_attempt_history(
        &self,
        run_id: String,
        cursor: Option<bcode_workflow_store::AttemptCursor>,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::AttemptSummary>, ClientError> {
        match self
            .send_request(Request::WorkflowAttemptHistory {
                run_id,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowAttemptHistory { attempts } => Ok(attempts),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return one bounded page of workflow events.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_event_history(
        &self,
        run_id: String,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<bcode_workflow::WorkflowHistoryEvent>, ClientError> {
        match self
            .send_request(Request::WorkflowEventHistory {
                run_id,
                after_sequence,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowEventHistory { events } => Ok(events),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded public facts with independent source coverage, without execution.
    /// # Errors
    /// Rejects invalid queries, transport failures and inconsistent responses.
    pub async fn workflow_committed_history(
        &self,
        query: bcode_workflow::WorkflowCommittedHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowCommittedHistoryPage, ClientError> {
        query
            .validate()
            .map_err(|_| ClientError::UnexpectedResponse)?;
        match self
            .send_request(Request::WorkflowCommittedHistory {
                query: query.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowCommittedHistory { page } => {
                query
                    .validate_page(&page)
                    .map_err(|_| ClientError::UnexpectedResponse)?;
                Ok(page)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one exact, pinned lifecycle-history page without execution or provider work.
    ///
    /// # Errors
    /// Rejects invalid queries, transport failures and inconsistent responses.
    pub async fn workflow_lifecycle_history(
        &self,
        query: bcode_workflow::WorkflowLifecycleHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowLifecycleHistoryPage, ClientError> {
        query
            .validate()
            .map_err(|_| ClientError::UnexpectedResponse)?;
        match self
            .send_request(Request::WorkflowLifecycleHistory {
                query: query.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowLifecycleHistory { page } => {
                query
                    .validate_page(&page)
                    .map_err(|_| ClientError::UnexpectedResponse)?;
                Ok(page)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one generation-pinned canonical current inventory page.
    ///
    /// # Errors
    /// Rejects invalid queries, transport failures and inconsistent responses.
    pub async fn workflow_inventory(
        &self,
        query: bcode_workflow::WorkflowInventoryQuery,
    ) -> Result<bcode_workflow::WorkflowInventoryPage, ClientError> {
        query
            .validate()
            .map_err(|_| ClientError::UnexpectedResponse)?;
        match self
            .send_request(Request::WorkflowInventory {
                query: query.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowInventory { page } => {
                query
                    .validate_page(&page)
                    .map_err(|_| ClientError::UnexpectedResponse)?;
                Ok(page)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one exact, pinned attempt-history page without execution or provider work.
    ///
    /// # Errors
    /// Rejects invalid queries, transport failures and inconsistent responses.
    pub async fn workflow_semantic_history(
        &self,
        query: bcode_workflow::WorkflowSemanticHistoryQuery,
    ) -> Result<bcode_workflow::WorkflowSemanticHistoryPage, ClientError> {
        query
            .validate()
            .map_err(|_| ClientError::UnexpectedResponse)?;
        match self
            .send_request(Request::WorkflowSemanticHistory {
                query: query.clone(),
            })
            .await?
        {
            ResponsePayload::WorkflowSemanticHistory { page } => {
                query
                    .validate_page(&page)
                    .map_err(|_| ClientError::UnexpectedResponse)?;
                Ok(page)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded finite observations with explicit coverage.
    ///
    /// # Errors
    /// Returns an error for invalid bounds, incompatible or damaged state, or transport failure.
    pub async fn workflow_observations(
        &self,
        run_id: String,
        after_sequence: Option<u64>,
        through_sequence: Option<u64>,
        limit: usize,
    ) -> Result<bcode_workflow::WorkflowObservationPage, ClientError> {
        match self
            .send_request(Request::WorkflowObservations {
                run_id: run_id.clone(),
                after_sequence,
                through_sequence,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowObservations { page }
                if page.version == 1
                    && page.run_id == run_id
                    && page.observations.len() <= limit
                    && limit <= 100 =>
            {
                Ok(page)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cancellation of a specific active runtime-work item.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_runtime_work(
        &self,
        session_id: SessionId,
        work_id: bcode_session_models::WorkId,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelRuntimeWork {
                session_id,
                work_id,
            })
            .await?
        {
            ResponsePayload::RuntimeWorkCancellationRequested { cancelled } => Ok(cancelled),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List active runtime work for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_runtime_work(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<bcode_session_models::RuntimeWorkSnapshot>, ClientError> {
        match self
            .send_request(Request::ListRuntimeWork { session_id })
            .await?
        {
            ResponsePayload::RuntimeWorkList { work } => Ok(work),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read bounded, ephemeral stages observed by this daemon's runtime-work owner.
    ///
    /// Missing stages remain unknown. The exclusive cursor is best effort, not
    /// durable resume evidence; rescan to discover arrivals behind the cursor.
    ///
    /// # Errors
    /// Returns an error if the daemon is unavailable or rejects the operation.
    pub async fn runtime_work_observations(
        &self,
        session_id: SessionId,
        after: Option<bcode_session_models::WorkId>,
        limit: usize,
    ) -> Result<bcode_session_models::RuntimeWorkObservationPage, ClientError> {
        match self
            .send_request(Request::RuntimeWorkObservations {
                session_id,
                after,
                limit,
            })
            .await?
        {
            ResponsePayload::RuntimeWorkObservations { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return recent runtime-work lifecycle events reconstructed from the bounded read model.
    ///
    /// The daemon clamps `limit` to 1 through
    /// [`bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS`]. Zero is not unlimited.
    /// A small window can omit a work's start event; these events are not a complete
    /// canonical event-log export.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn runtime_work_history(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<Vec<bcode_session_models::SessionEvent>, ClientError> {
        match self
            .send_request(Request::RuntimeWorkHistory { session_id, limit })
            .await?
        {
            ResponsePayload::RuntimeWorkHistory { events } => Ok(events),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return grouped runtime-work lifecycle spans for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the history request.
    pub async fn runtime_work_spans(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<Vec<RuntimeWorkSpan>, ClientError> {
        Ok(runtime_work_spans(
            self.runtime_work_history(session_id, limit).await?,
        ))
    }

    /// Compact the model-visible context for a session while preserving append-only history.
    ///
    /// The request deadline applies until the daemon accepts the queued operation. After
    /// acceptance, this future awaits completion without an execution deadline. Poll it in
    /// a background task; session runtime subscriptions provide live progress, and normal
    /// session cancellation remains available. Transport errors are returned without replay.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn compact_session(&self, session_id: SessionId) -> Result<String, ClientError> {
        match self
            .send_request(Request::CompactSession { session_id })
            .await?
        {
            ResponsePayload::SessionCompacted { message, .. } => Ok(message),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List available agent profiles.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_agents(&self) -> Result<Vec<AgentInfo>, ClientError> {
        match self.send_request(Request::ListAgents).await? {
            ResponsePayload::AgentList { agents } => Ok(agents),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List available skills.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_skills(&self) -> Result<SkillList, ClientError> {
        match self.send_request(Request::ListSkills).await? {
            ResponsePayload::SkillList { skills } => Ok(*skills),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Describe a skill.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn describe_skill(&self, skill_id: SkillId) -> Result<SkillManifest, ClientError> {
        match self
            .send_request(Request::DescribeSkill { skill_id })
            .await?
        {
            ResponsePayload::SkillManifest { skill } => Ok(*skill),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Invoke a skill for one model turn.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn invoke_skill(
        &self,
        session_id: SessionId,
        skill_id: SkillId,
        arguments: String,
        display_text: String,
    ) -> Result<MessageAcceptance, ClientError> {
        self.invoke_skill_request(Request::InvokeSkill {
            session_id,
            skill_id,
            arguments,
            display_text,
        })
        .await
    }

    /// Invoke a skill for one model turn with immutable execution options.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn invoke_skill_with_execution(
        &self,
        session_id: SessionId,
        skill_id: SkillId,
        arguments: String,
        display_text: String,
        execution: bcode_session_models::TurnExecutionOptions,
    ) -> Result<MessageAcceptance, ClientError> {
        self.invoke_skill_request(Request::InvokeSkillWithExecution {
            session_id,
            skill_id,
            arguments,
            display_text,
            execution,
        })
        .await
    }

    async fn invoke_skill_request(
        &self,
        request: Request,
    ) -> Result<MessageAcceptance, ClientError> {
        decode_message_acceptance(&self.send_request(request).await?)
    }

    /// Activate a skill for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn activate_skill(
        &self,
        session_id: SessionId,
        skill_id: SkillId,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::ActivateSkill {
                session_id,
                skill_id,
            })
            .await?
        {
            ResponsePayload::SessionAgentSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Deactivate a skill for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn deactivate_skill(
        &self,
        session_id: SessionId,
        skill_id: SkillId,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::DeactivateSkill {
                session_id,
                skill_id,
            })
            .await?
        {
            ResponsePayload::SessionAgentSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return active skills for a session as loaded contexts.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn active_skills(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<bcode_skill_models::SkillContextResponse>, ClientError> {
        match self
            .send_request(Request::ActiveSkills { session_id })
            .await?
        {
            ResponsePayload::ActiveSkills { skills } => Ok(skills),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return agent policy provider status.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn agent_policy_status(&self) -> Result<PolicyStatusResponse, ClientError> {
        match self.send_request(Request::AgentPolicyStatus).await? {
            ResponsePayload::AgentPolicyStatus { status } => Ok(status),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Set a session-specific active agent profile.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn set_session_agent(
        &self,
        session_id: SessionId,
        agent_id: String,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::SetSessionAgent {
                session_id,
                agent_id,
            })
            .await?
        {
            ResponsePayload::SessionAgentSet => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read a bounded indexed permission page or one complete batch for a session.
    /// Results are observations, not reservations; copy returned identities unchanged
    /// into [`Self::resolve_permissions_conditional`]. Never infer authority from a
    /// truncated page, or assemble a complete batch from separately timed pages.
    ///
    /// # Errors
    /// Returns transport or server rejection errors; invalid bounds and unavailable
    /// batches are explicit typed results.
    pub async fn scoped_permissions(
        &self,
        query: bcode_session_models::ScopedPermissionQuery,
    ) -> Result<bcode_session_models::ScopedPermissionLookup, ClientError> {
        match self
            .send_request(Request::ScopedPermissions { query })
            .await?
        {
            ResponsePayload::ScopedPermissions { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve only an unchanged exact checkpoint set addressed to the session.
    /// A batch requires all original members, never remembers policy, and commits
    /// all canonical resolution events in one transaction before releasing approvals.
    /// Stale validation causes zero pending-state mutation. This is not an exactly-once
    /// durable receipt: ambiguous transport requires fresh inspection, not retry.
    ///
    /// # Errors
    /// Returns transport or server rejection errors. Stale/invalid sets are typed results.
    pub async fn resolve_permissions_conditional(
        &self,
        decision: bcode_session_models::ConditionalPermissionDecision,
    ) -> Result<bcode_session_models::ConditionalPermissionResult, ClientError> {
        match self
            .send_request(Request::ResolvePermissionsConditional { decision })
            .await?
        {
            ResponsePayload::PermissionsConditionalResolved { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List pending permission checkpoints.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_permissions(&self) -> Result<Vec<PermissionSummary>, ClientError> {
        match self.send_request(Request::ListPermissions).await? {
            ResponsePayload::PermissionList { permissions } => Ok(permissions),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve a pending permission checkpoint.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
    ) -> Result<bool, ClientError> {
        self.resolve_permission_with_remember(permission_id, approved, false)
            .await
    }

    /// Resolve a pending permission checkpoint and optionally remember the policy decision.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn resolve_permission_with_remember(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
    ) -> Result<bool, ClientError> {
        self.resolve_permission_choice(permission_id, approved, remember, None)
            .await
    }

    /// Ask again for the external resources the `page` fence `page_id` (of sanitized-HTML
    /// digest `source_digest`) waits for. Returns the waiting permission request's id, or `None`
    /// when the fence waits for nothing or the policy decided on its own.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn request_fence_approval(
        &self,
        session_id: SessionId,
        page_id: String,
        source_digest: String,
    ) -> Result<Option<String>, ClientError> {
        match self
            .send_request(Request::RequestFenceApproval {
                session_id,
                page_id,
                source_digest,
            })
            .await?
        {
            ResponsePayload::FenceApprovalRequested { permission_id } => Ok(permission_id),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve a pending permission checkpoint; with `remember_scope`, approve it and have the
    /// permission owner store the rules of the remember choice its policy proposed with that
    /// scope (the request's [`bcode_session_models::PermissionSummary::remember_options`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn resolve_permission_choice(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::ResolvePermission {
                permission_id,
                approved,
                remember,
                remember_scope,
            })
            .await?
        {
            ResponsePayload::PermissionResolved { resolved } => Ok(resolved),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve all currently pending checkpoints in one authorization batch.
    ///
    /// Batch decisions never persist a remembered policy rule; each targeted checkpoint receives
    /// the same one-time decision. Returns the number of checkpoints resolved.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn resolve_permission_batch(
        &self,
        batch_id: String,
        approved: bool,
    ) -> Result<usize, ClientError> {
        match self
            .send_request(Request::ResolvePermissionBatch { batch_id, approved })
            .await?
        {
            ResponsePayload::PermissionBatchResolved { resolved } => Ok(resolved),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List pending renderer-neutral tool exchanges.
    ///
    /// Results are observations ordered by exchange ID, not reservations. Exchanges
    /// may resolve or be cancelled before a subsequent resolution request. Request
    /// payloads retain their producer-owned schema and must not be interpreted as a
    /// supported older version when that schema is unknown to the caller.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_pending_tool_exchanges(
        &self,
    ) -> Result<Vec<PendingToolExchangeSummary>, ClientError> {
        match self.send_request(Request::ListPendingToolExchanges).await? {
            ResponsePayload::PendingToolExchangeList { exchanges } => Ok(exchanges),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Inspect one pending exchange without interpreting its producer-owned payload.
    ///
    /// Returns `None` when the exchange is no longer pending. This observation does
    /// not reserve the exchange or establish that a later resolution will succeed.
    ///
    /// # Errors
    ///
    /// Returns an error if listing fails or multiple exchanges claim the identifier.
    pub async fn inspect_pending_tool_exchange(
        &self,
        exchange_id: &str,
    ) -> Result<Option<PendingToolExchangeSummary>, ClientError> {
        select_pending_tool_exchange(self.list_pending_tool_exchanges().await?, exchange_id)
    }

    /// Resolve a pending renderer-neutral tool exchange.
    ///
    /// Returns `true` when this request resolves the pending exchange, or `false` when
    /// it is already terminal or no longer pending. A `false` result does not confirm
    /// that an earlier response carried the same payload. Transport failure does not
    /// establish whether the daemon committed the resolution.
    ///
    /// Callers may submit only `Responded` or `Cancelled`; other outcomes are host-owned.
    /// The daemon limits the complete JSON-encoded resolution to 64 KiB, including
    /// envelope fields and escaping, and requires a compatible interaction adapter.
    ///
    /// # Errors
    ///
    /// Returns an error when encoding fails, the daemon cannot be reached, the response
    /// is unexpected, or the daemon rejects an invalid/oversized resolution or an
    /// incompatible consumer.
    pub async fn resolve_tool_exchange(
        &self,
        exchange_id: String,
        resolution: bcode_session_models::ToolExchangeResolution,
    ) -> Result<bool, ClientError> {
        let resolution_json = serde_json::to_value(resolution).map_err(|error| {
            ClientError::Protocol(format!("exchange resolution encode failed: {error}"))
        })?;
        match self
            .send_request(Request::ResolveToolExchange {
                exchange_id,
                resolution_json,
            })
            .await?
        {
            ResponsePayload::ToolExchangeResolved { resolved } => Ok(resolved),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Persist and activate a permission policy rule under `[agent.<agent_id>.permission.<category>]`.
    ///
    /// `category` must be one of `command`, `read`, `write`, `edit`, or `web`.
    /// `action` must be one of `allow`, `ask`, or `deny`.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn add_permission_rule(
        &self,
        agent_id: String,
        category: String,
        pattern: String,
        action: String,
    ) -> Result<String, ClientError> {
        match self
            .send_request(Request::AddPermissionRule {
                agent_id,
                category,
                pattern,
                action,
            })
            .await?
        {
            ResponsePayload::PermissionRuleAdded { config_path } => Ok(config_path),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List services provided by loaded daemon plugins.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn plugin_services(&self) -> Result<Vec<PluginServiceSummary>, ClientError> {
        match self.send_request(Request::ListPluginServices).await? {
            ResponsePayload::PluginServices { services } => Ok(services),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List manifest-declared plugin contributions without executing plugin code.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn plugin_contributions(&self) -> Result<PluginContributions, ClientError> {
        match self.send_request(Request::ListPluginContributions).await? {
            ResponsePayload::PluginContributions { contributions } => Ok(contributions),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Explicitly request optional configured milestone generation. No prompt is supplied.
    ///
    /// # Errors
    ///
    /// Returns an error for unavailable generation, rejected admission, or IPC failure.
    pub async fn generate_session_milestone(
        &self,
        session_id: SessionId,
    ) -> Result<bcode_ipc::SessionMilestoneGenerationOutcome, ClientError> {
        match self
            .send_request(Request::GenerateSessionMilestone { session_id })
            .await?
        {
            ResponsePayload::SessionMilestoneGenerated { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded page of canonical milestones. This never invokes a model.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid query, unavailable canonical storage, or IPC failure.
    pub async fn session_milestones(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionMilestoneQuery,
    ) -> Result<bcode_session_models::SessionMilestonePage, ClientError> {
        match self
            .send_request(Request::SessionMilestones { session_id, query })
            .await?
        {
            ResponsePayload::SessionMilestones { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Capture a bounded stable source snapshot for generic derivation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the source cannot be read boundedly.
    pub async fn session_derivation_snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<SessionDerivationSourceSnapshot, ClientError> {
        match self
            .send_request(Request::SessionDerivationSnapshot { session_id })
            .await?
        {
            ResponsePayload::SessionDerivationSnapshot { snapshot } => Ok(snapshot),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded generation-pinned page of derivation prompt candidates.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, the generation changed, or the query is
    /// invalid.
    pub async fn session_derivation_prompts(
        &self,
        session_id: SessionId,
        query: SessionDerivationPromptQuery,
    ) -> Result<SessionDerivationPromptPage, ClientError> {
        match self
            .send_request(Request::SessionDerivationPrompts { session_id, query })
            .await?
        {
            ResponsePayload::SessionDerivationPrompts { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Execute one generic session derivation request.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or derivation fails.
    pub async fn derive_session(
        &self,
        request: SessionDerivationRequest,
    ) -> Result<SessionDerivationTerminalOutcome, ClientError> {
        match self
            .send_request(Request::DeriveSession {
                request: Box::new(request),
            })
            .await?
        {
            ResponsePayload::SessionDerived { outcome } => Ok(outcome),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return the latest derivation operation status.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or the operation is unknown.
    pub async fn session_derivation_status(
        &self,
        operation_id: bcode_session_models::SessionDerivationOperationId,
    ) -> Result<bcode_session_models::SessionDerivationOperationSnapshot, ClientError> {
        match self
            .send_request(Request::SessionDerivationStatus { operation_id })
            .await?
        {
            ResponsePayload::SessionDerivationStatus { snapshot } => Ok(snapshot),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Request cancellation of one running derivation operation.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn cancel_session_derivation(
        &self,
        operation_id: bcode_session_models::SessionDerivationOperationId,
    ) -> Result<bool, ClientError> {
        match self
            .send_request(Request::CancelSessionDerivation { operation_id })
            .await?
        {
            ResponsePayload::SessionDerivationCancellationRequested { accepted } => Ok(accepted),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Invoke a plugin through a workspace-authorized, cancellable daemon scope.
    ///
    /// # Errors
    /// Returns transport, context, authorization or invocation errors.
    pub async fn invoke_plugin_service_contextual(
        &self,
        context: bcode_ipc::PluginServiceContext,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<PluginServiceResponse, ClientError> {
        contextual::invoke(self, context, plugin_id, interface_id, operation, payload).await
    }

    /// Cancel this client's contextual invocation; stale or foreign IDs return false.
    ///
    /// # Errors
    /// Returns transport errors or an unexpected daemon response.
    pub async fn cancel_plugin_service_invocation(
        &self,
        invocation_id: String,
    ) -> Result<bool, ClientError> {
        contextual::cancel(self, &invocation_id).await
    }

    /// Invoke a loaded daemon plugin service without workspace capabilities.
    ///
    /// # Errors
    /// Returns transport errors or a daemon rejection.
    pub async fn invoke_plugin_service(
        &self,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<PluginServiceResponse, ClientError> {
        match self
            .send_request(Request::InvokePluginService {
                plugin_id,
                interface_id,
                operation,
                payload,
            })
            .await?
        {
            ResponsePayload::PluginServiceResult { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Validate a provider's configuration using this client's runtime context.
    ///
    /// # Errors
    /// Returns transport errors or a secret-safe error for provider failure or malformed output.
    pub async fn validate_provider_config(
        &self,
        provider_plugin_id: String,
    ) -> Result<bcode_model::ValidateConfigResponse, ClientError> {
        self.validate_model_config(Some(provider_plugin_id)).await
    }

    /// Validate the selected provider, or the unique registered provider when omitted.
    ///
    /// # Errors
    /// Returns transport, ambiguous-provider, provider-failure, or malformed-response errors.
    pub async fn validate_model_config(
        &self,
        provider_plugin_id: Option<String>,
    ) -> Result<bcode_model::ValidateConfigResponse, ClientError> {
        // Configuration/auth resolution already owns this context. Do not reload config,
        // reconstruct provider settings, or substitute daemon credentials here.
        let request = bcode_model::ValidateConfigRequest {
            provider_context: self
                .runtime_context
                .as_ref()
                .map_or_else(Default::default, |context| context.provider_context.clone()),
            ..Default::default()
        };
        let payload = serde_json::to_vec(&request).map_err(|_| {
            ClientError::Protocol("Provider validation request could not be encoded.".to_owned())
        })?;
        let response = if let Some(provider) = provider_plugin_id {
            self.invoke_plugin_service(
                provider,
                bcode_model::MODEL_PROVIDER_INTERFACE_ID.to_owned(),
                bcode_model::OP_VALIDATE_CONFIG.to_owned(),
                payload,
            )
            .await?
        } else {
            self.call_plugin_service(
                bcode_model::MODEL_PROVIDER_INTERFACE_ID.to_owned(),
                bcode_model::OP_VALIDATE_CONFIG.to_owned(),
                payload,
            )
            .await?
        };
        decode_provider_validation(&response)
    }

    /// Invoke a loaded daemon plugin service by interface ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn call_plugin_service(
        &self,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<PluginServiceResponse, ClientError> {
        match self
            .send_request(Request::CallPluginService {
                interface_id,
                operation,
                payload,
            })
            .await?
        {
            ResponsePayload::PluginServiceResult { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Publish an event to matching daemon plugin subscriptions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn publish_plugin_event(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Result<usize, ClientError> {
        match self
            .send_request(Request::PublishPluginEvent { topic, payload })
            .await?
        {
            ResponsePayload::PluginEventPublished { delivered } => Ok(delivered),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    async fn send_request(&self, request: Request) -> Result<ResponsePayload, ClientError> {
        // Keep transport state machines out of every application caller's future.
        // This is owned, inline dispatch: dropping the box still cancels the lane
        // future immediately, discarding any in-flight connection and its permit.
        Box::pin(self.send_on_request_lane(request, self.request_timeout)).await
    }

    async fn send_request_with_timeout(
        &self,
        request: Request,
        request_timeout: Duration,
    ) -> Result<ResponsePayload, ClientError> {
        Box::pin(self.send_on_request_lane(request, request_timeout)).await
    }

    /// Open a long-lived connection to the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects the handshake, or reports a
    /// different build fingerprint.
    pub async fn connect(&self, client_name: &str) -> Result<ClientConnection, ClientError> {
        use tracing::Instrument as _;

        if let Some(error) = &self.runtime_context_error {
            return Err(ClientError::Protocol(error.clone()));
        }

        let span = tracing::debug_span!(target: "bcode_client::startup", "daemon_connection");
        Box::pin(async {
            let started = std::time::Instant::now();
            let mut acquisition_required = false;
            let result = async {
                match self.connect_with_deadline(client_name).await {
                    Ok(connection) => Ok(connection),
                    Err(error)
                        if self.daemon_availability == DaemonAvailability::AutoStart
                            && self.expected_state_location.is_none()
                            && error.is_daemon_unavailable() =>
                    {
                        acquisition_required = true;
                        self.ensure_daemon_available().await?;
                        self.connect_with_deadline(client_name).await
                    }
                    Err(error) => Err(error),
                }
            }
            .await;
            tracing::debug!(
                target: "bcode_client::startup",
                elapsed_us = started.elapsed().as_micros(),
                acquisition_required,
                success = result.is_ok(),
                "daemon connection completed"
            );
            result
        })
        .instrument(span)
        .await
    }

    async fn connect_with_deadline(
        &self,
        client_name: &str,
    ) -> Result<ClientConnection, ClientError> {
        let phase = bcode_metrics::startup::phase("client.verified_connection_attempt");
        let started = std::time::Instant::now();
        let result =
            tokio::time::timeout(self.connect_timeout, self.connect_once(client_name)).await;
        if matches!(&result, Ok(Ok(_))) {
            phase.finish();
        } else {
            phase.fail();
        }
        tracing::debug!(
            target: "bcode_client::startup",
            elapsed_us = started.elapsed().as_micros(),
            timed_out = result.is_err(),
            success = matches!(&result, Ok(Ok(_))),
            "verified connection attempt completed"
        );
        result.map_err(|_| ClientError::ConnectTimeout {
            timeout: self.connect_timeout,
        })?
    }

    /// Observe detached session-open preparation until terminal state or receiver drop.
    ///
    /// Dropping the returned receiver stops only this client observer. The server-owned migration
    /// continues independently.
    #[must_use]
    pub fn observe_session_open(&self, session_id: SessionId) -> SessionOpenProgressObserver {
        let client = self.clone();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut connection = client.connect("bcode-session-open-observer").await?;
            let close_sender = sender.clone();
            let observation = connection.prepare_session_open_while(session_id, |snapshot| {
                sender.send(snapshot.clone()).is_ok()
            });
            tokio::pin!(observation);
            tokio::select! {
                result = &mut observation => {
                    result?;
                }
                () = close_sender.closed() => {}
            }
            Ok(())
        });
        SessionOpenProgressObserver { receiver, task }
    }

    async fn connect_once(&self, client_name: &str) -> Result<ClientConnection, ClientError> {
        if let Some(target) = &self.explicit_daemon_target {
            target
                .verify_executable()
                .map_err(|error| ClientError::IncompatibleDaemon {
                    message: error.to_string(),
                })?;
        }
        let phase = bcode_metrics::startup::phase("client.transport_connect");
        let transport_started = std::time::Instant::now();
        let stream = LocalIpcStream::connect(&self.endpoint).await;
        phase.finish_result(&stream);
        tracing::debug!(
            target: "bcode_client::startup",
            elapsed_us = transport_started.elapsed().as_micros(),
            success = stream.is_ok(),
            "local transport connection completed"
        );
        let stream = stream?;
        let handshake_phase = bcode_metrics::startup::phase("client.hello");
        let handshake_started = std::time::Instant::now();
        let mut connection = ClientConnection {
            stream,
            next_request_id: 1,
            client_id: None,
            verified_daemon: None,
            pending_events: VecDeque::new(),
            request_timeout: self.request_timeout,
            reconnect_client: Some(std::sync::Arc::new(self.clone())),
            reconnect_name: std::sync::Arc::from(client_name),
            restore_state: ConnectionRestoreState {
                runtime_context: self.runtime_context.clone(),
                ..ConnectionRestoreState::default()
            },
            presence: self.presence.clone(),
        };
        match connection
            .send_request(Request::Hello {
                client_name: format!(
                    "{client_name};cap=message_accepted;pid={}",
                    std::process::id()
                ),
                runtime_context: self.runtime_context.clone(),
                daemon_namespace: self
                    .explicit_daemon_target
                    .as_ref()
                    .map_or_else(bcode_ipc::daemon_namespace, |target| {
                        target.namespace().to_owned()
                    }),
                artifact_id: Some(
                    self.explicit_daemon_target
                        .as_ref()
                        .map_or_else(bcode_ipc::ArtifactId::current, |target| {
                            target.artifact_id().clone()
                        }),
                ),
                build_fingerprint: self.explicit_daemon_target.as_ref().map_or_else(
                    || bcode_ipc::BUILD_FINGERPRINT.to_owned(),
                    |target| target.build_fingerprint().to_owned(),
                ),
                state_location_id: Some(self.explicit_daemon_target.as_ref().map_or_else(
                    || {
                        self.expected_state_location
                            .as_ref()
                            .map_or_else(bcode_ipc::state_location_id, |id| id.as_str().to_owned())
                    },
                    |target| target.state_scope_id().to_owned(),
                )),
            })
            .await?
        {
            ResponsePayload::Hello {
                client_id, daemon, ..
            } => {
                self.verify_server_identity(&daemon)?;
                tracing::debug!(
                    target: "bcode_client::startup",
                    elapsed_us = handshake_started.elapsed().as_micros(),
                    "daemon identity handshake verified"
                );
                connection.client_id = Some(client_id);
                connection.verified_daemon = Some(daemon);
                handshake_phase.finish();
                self.presence.connected();
                Ok(connection)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
}

#[derive(Debug, Clone)]
enum SessionRestoreAttachment {
    Full {
        session_id: SessionId,
    },
    Recent {
        session_id: SessionId,
        limit: usize,
    },
    Projection {
        session_id: SessionId,
        request: ProjectionWindowRequest,
    },
}

impl SessionRestoreAttachment {
    const fn session_id(&self) -> SessionId {
        match self {
            Self::Full { session_id }
            | Self::Recent { session_id, .. }
            | Self::Projection { session_id, .. } => *session_id,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ConnectionRestoreState {
    runtime_context: Option<ClientRuntimeContext>,
    attached_session: Option<SessionRestoreAttachment>,
    catalog_updates: bool,
    workflow_runs: bool,
    runtime_work_sessions: std::collections::BTreeSet<SessionId>,
}

/// Attempts to confirm a daemon whose endpoint appeared, while it finishes starting.
const DAEMON_PROBE_ATTEMPTS: u32 = 20;
const DAEMON_PROBE_DELAY: Duration = Duration::from_millis(250);

/// Attempts to replace a daemon lost during a stream before the loss is reported (about eight
/// seconds of backoff).
const RECONNECT_ATTEMPTS: u32 = 8;

/// Long-lived client connection.
#[derive(Debug)]
pub struct ClientConnection {
    stream: LocalIpcStream,
    next_request_id: u64,
    client_id: Option<ClientId>,
    verified_daemon: Option<bcode_ipc::DaemonStatus>,
    pending_events: VecDeque<Event>,
    request_timeout: Duration,
    reconnect_client: Option<std::sync::Arc<BcodeClient>>,
    reconnect_name: std::sync::Arc<str>,
    restore_state: ConnectionRestoreState,
    presence: presence::Presence,
}

impl ClientConnection {
    /// Admit a fresh workflow with explicitly authorized capture before scheduling.
    ///
    /// # Errors
    /// Rejects denied execution/observation scope and unavailable admission. Transport
    /// failure is ambiguous: do not blindly retry an effectful admission.
    pub async fn start_workflow_run_observed(
        &mut self,
        start: bcode_workflow::WorkflowRunStartRequest,
        observation: bcode_xray_models::execution_watch::ExecutionWatchStartOptions,
    ) -> Result<
        (
            bcode_workflow::WorkflowRunStartResponse,
            bcode_xray_models::execution_watch::ExecutionWatchReady,
        ),
        ClientError,
    > {
        match self
            .send_request(Request::StartWorkflowRunObserved { start, observation })
            .await?
        {
            ResponsePayload::WorkflowRunStartedObserved { started, ready } => Ok((started, ready)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Open explicitly authorized workflow execution diagnostics.
    /// # Errors
    /// Rejects denied scope, unavailable capture, and inconsistent responses.
    pub async fn open_execution_watch(
        &mut self,
        request: bcode_xray_models::execution_watch::OpenExecutionWatchRequest,
    ) -> Result<bcode_xray_models::execution_watch::ExecutionWatchReady, ClientError> {
        match self
            .send_request(Request::OpenXrayExecutionWatch { request })
            .await?
        {
            ResponsePayload::OpenXrayExecutionWatch { opened } => Ok(opened),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Consume a bounded live diagnostic page, not a replay cursor.
    /// # Errors
    /// Rejects denied scope, stale cursors, and unavailable capture.
    pub async fn read_execution_watch(
        &mut self,
        request: bcode_xray_models::execution_watch::ReadExecutionWatchRequest,
    ) -> Result<bcode_xray_models::execution_watch::ExecutionWatchPage, ClientError> {
        match self
            .send_request(Request::ReadXrayExecutionWatch { request })
            .await?
        {
            ResponsePayload::ReadXrayExecutionWatch { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Establish diagnostic cutoffs without changing execution.
    /// # Errors
    /// Rejects denied scope, invalid bounds, and unavailable capture.
    pub async fn finalize_execution_watch(
        &mut self,
        request: bcode_xray_models::execution_watch::FinalizeExecutionWatchRequest,
    ) -> Result<bcode_xray_models::execution_watch::ExecutionWatchFinalEvidence, ClientError> {
        match self
            .send_request(Request::FinalizeXrayExecutionWatch { request })
            .await?
        {
            ResponsePayload::FinalizeXrayExecutionWatch { evidence } => Ok(evidence),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Export an authorized retained diagnostic payload range.
    /// # Errors
    /// Rejects denied scope, invalid references, and unavailable bytes.
    pub async fn export_execution_watch_payload(
        &mut self,
        request: bcode_xray_models::execution_watch::ExportExecutionWatchPayloadRequest,
    ) -> Result<bcode_xray_models::XrayPayloadRange, ClientError> {
        match self
            .send_request(Request::ExportXrayExecutionWatch { request })
            .await?
        {
            ResponsePayload::ExportXrayExecutionWatch { chunk } => Ok(chunk),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Revoke diagnostics and release retention without cancelling execution.
    /// # Errors
    /// Rejects unknown or foreign watches and unavailable capture.
    pub async fn revoke_execution_watch(
        &mut self,
        request: bcode_xray_models::execution_watch::RevokeExecutionWatchRequest,
    ) -> Result<bcode_xray_models::execution_watch::ExecutionWatchRevoked, ClientError> {
        match self
            .send_request(Request::RevokeXrayExecutionWatch { request })
            .await?
        {
            ResponsePayload::RevokeXrayExecutionWatch { revoked } => Ok(revoked),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Open a session-scoped local diagnostic capability on this authenticated connection.
    /// Retain this connection for revocation; a fresh connection has a different client identity.
    ///
    /// # Errors
    /// Rejects authorization/admission failures and inconsistent response scope or version.
    pub async fn open_xray_endpoint(
        &mut self,
        session_id: SessionId,
        deep_capture: bool,
    ) -> Result<bcode_ipc::XrayEndpointInfo, ClientError> {
        self.open_xray_endpoint_with_origin(session_id, deep_capture, None)
            .await
    }

    /// Open a capability with an explicit, expiring browser Origin grant.
    ///
    /// # Errors
    /// Rejects invalid grants, authorization failures, and inconsistent responses.
    pub async fn open_xray_endpoint_with_origin(
        &mut self,
        session_id: SessionId,
        deep_capture: bool,
        origin_grant: Option<bcode_ipc::XrayOriginGrantRequest>,
    ) -> Result<bcode_ipc::XrayEndpointInfo, ClientError> {
        match self
            .send_request(Request::OpenXrayEndpoint {
                session_id,
                deep_capture,
                origin_grant,
            })
            .await?
        {
            ResponsePayload::XrayEndpointOpened { endpoint } => {
                if endpoint.schema_version == bcode_xray_models::XRAY_SCHEMA_VERSION
                    && endpoint.session_id == session_id
                    && endpoint.deep_capture == deep_capture
                    && !endpoint.endpoint_id.is_empty()
                    && endpoint.credential_file.is_absolute()
                {
                    Ok(endpoint)
                } else {
                    // The same connection may revoke its own rejected capability only.
                    if !endpoint.endpoint_id.is_empty() {
                        let _ = self.close_xray_endpoint(&endpoint.endpoint_id).await;
                    }
                    Err(ClientError::UnexpectedResponse)
                }
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Revoke this connection's diagnostic capability. Never deletes caller-provided files.
    ///
    /// # Errors
    /// Reports rejected/ambiguous revocation or unavailable transport.
    pub async fn close_xray_endpoint(&mut self, endpoint_id: &str) -> Result<(), ClientError> {
        match self
            .send_request(Request::CloseXrayEndpoint {
                endpoint_id: endpoint_id.to_owned(),
            })
            .await?
        {
            ResponsePayload::XrayEndpointClosed => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Resolve lifecycle records referenced by one bounded history window.
    /// # Errors
    /// Returns lookup errors, or rejects windows exceeding the bounded lookup budget.
    pub async fn submissions_for_history(
        &mut self,
        session_id: SessionId,
        events: &[SessionEvent],
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, ClientError> {
        let mut ids = std::collections::BTreeSet::new();
        for event in events {
            match &event.kind {
                SessionEventKind::SubmissionAccepted { submission } => {
                    ids.insert(submission.id.clone());
                }
                SessionEventKind::SubmissionCancelled { submission_id }
                | SessionEventKind::SubmissionContextObserved { submission_id, .. } => {
                    ids.insert(submission_id.clone());
                }
                _ => {}
            }
            if ids.len() > 256 {
                return Err(ClientError::Protocol("submission hydration window exceeds 256 identities; request a smaller history window".to_owned()));
            }
        }
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            let record = self.get_submission(session_id, id).await?.ok_or_else(|| {
                ClientError::Protocol(
                    "canonical submission referenced by history is unavailable".to_owned(),
                )
            })?;
            records.push(record);
        }
        Ok(records)
    }

    /// Read one retained submission without replaying session history.
    /// # Errors
    /// Returns transport, unavailable-projection, or unexpected-response errors.
    pub async fn get_submission(
        &mut self,
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
    ) -> Result<Option<bcode_session_models::SubmissionRecord>, ClientError> {
        match self
            .send_request(Request::GetSubmission {
                session_id,
                submission_id,
            })
            .await?
        {
            ResponsePayload::Submission { record } => Ok(record),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Deliver input on this connection, retaining its invocation-control identity.
    ///
    /// # Errors
    /// Returns a transport, ownership, or input-routing error. Input is not replayed automatically.
    pub async fn send_invocation_input(
        &mut self,
        session_id: SessionId,
        input: bcode_tool::ToolInvocationInput,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::InvocationInput { session_id, input })
            .await?
        {
            ResponsePayload::InvocationInputAccepted => Ok(()),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return the server-assigned client identifier.
    #[must_use]
    pub const fn client_id(&self) -> Option<ClientId> {
        self.client_id
    }

    /// Replace the runtime context attached to this long-lived connection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn update_runtime_context(
        &mut self,
        runtime_context: Option<ClientRuntimeContext>,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::UpdateClientRuntimeContext {
                runtime_context: runtime_context.clone(),
            })
            .await?
        {
            ResponsePayload::ClientRuntimeContextUpdated => {
                self.restore_state.runtime_context = runtime_context;
                Ok(())
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Refresh this long-lived connection's runtime context from the current process.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn refresh_runtime_context(&mut self) -> Result<(), ClientError> {
        self.update_runtime_context(Some(current_runtime_context()?))
            .await
    }

    /// Subscribe this connection to catalog update events.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn subscribe_catalog_updates(&mut self) -> Result<(), ClientError> {
        match self.send_request(Request::SubscribeCatalogUpdates).await? {
            ResponsePayload::CatalogUpdatesSubscribed => {
                self.restore_state.catalog_updates = true;
                Ok(())
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Return a bounded page of workflow live notifications after one global sequence.
    ///
    /// A page marked `resync_required` must be replaced with bounded catalog/run snapshots rather
    /// than repeatedly paging and claiming durable stream resume.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the bounded request.
    pub async fn workflow_live_event_catch_up(
        &mut self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<bcode_workflow_view_models::WorkflowLiveEventPage, ClientError> {
        match self
            .send_request(Request::WorkflowLiveEventCatchUp {
                after_sequence,
                limit,
            })
            .await?
        {
            ResponsePayload::WorkflowLiveEventCatchUp { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Subscribe this connection to workflow-run canonical-state notifications.
    ///
    /// The stream is live-only and does not imply durable resume. Obtain bounded snapshots through
    /// [`Self::workflow_catalog_view`] and [`Self::workflow_run_view`].
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn subscribe_workflow_runs(&mut self) -> Result<u64, ClientError> {
        match self.send_request(Request::SubscribeWorkflowRuns).await? {
            ResponsePayload::WorkflowRunsSubscribed { after_sequence } => {
                self.restore_state.workflow_runs = true;
                Ok(after_sequence)
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Subscribe this connection to runtime-work events for one session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn subscribe_runtime_work(
        &mut self,
        session_id: SessionId,
    ) -> Result<(), ClientError> {
        match self
            .send_request(Request::SubscribeRuntimeWork { session_id })
            .await?
        {
            ResponsePayload::RuntimeWorkSubscribed => {
                self.restore_state.runtime_work_sessions.insert(session_id);
                Ok(())
            }
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List sessions for the current working directory on this connection.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_sessions_with_status(&mut self) -> Result<SessionList, ClientError> {
        self.list_sessions_in_working_directory(current_working_directory())
            .await
    }

    /// List a scoped catalog window. Global callers should use the page API to continue.
    ///
    /// # Errors
    /// Returns transport, selection, or daemon errors.
    pub async fn list_sessions_with_scope(
        &mut self,
        scope: SessionDiscoveryScope,
    ) -> Result<SessionList, ClientError> {
        let scope = normalize_discovery_scope(scope)?;
        decode_scoped_session_list(
            self.send_request(Request::ListSessionsWithScope { scope })
                .await?,
        )
    }

    /// Read a bounded candidate page. Empty filtered pages can have a continuation.
    ///
    /// # Errors
    /// Returns transport errors or rejects stale/mismatched cursors and invalid limits.
    pub async fn list_sessions_page_with_scope(
        &mut self,
        scope: SessionDiscoveryScope,
        query: SessionCatalogQuery,
        cursor: Option<SessionCatalogCursor>,
        limit: usize,
    ) -> Result<SessionCatalogPage, ClientError> {
        let scope = normalize_discovery_scope(scope)?;
        match self
            .send_request(Request::ListSessionsPageWithScope {
                scope,
                query,
                cursor,
                limit,
            })
            .await?
        {
            ResponsePayload::SessionCatalogPage { page } => Ok(page),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List sessions and catalog status for an explicit working directory on this connection.
    ///
    /// This selects discovery scope only; it does not confer authority over returned sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn list_sessions_in_working_directory(
        &mut self,
        working_directory: PathBuf,
    ) -> Result<SessionList, ClientError> {
        let working_directory = std::path::absolute(working_directory).map_err(|_| {
            ClientError::Protocol("cannot resolve catalog working directory".into())
        })?;
        match self
            .send_request(Request::ListSessions { working_directory })
            .await?
        {
            ResponsePayload::SessionList {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            } => Ok(SessionList {
                sessions,
                catalog_status,
                catalog_sources,
                catalog_revision,
            }),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Read one bounded, non-mutating session compatibility inventory page.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn session_compatibility_inventory(
        &mut self,
        request: SessionCompatibilityInventoryRequest,
    ) -> Result<SessionCompatibilityInventoryResponse, ClientError> {
        match self
            .send_request(Request::SessionCompatibilityInventory { request })
            .await?
        {
            ResponsePayload::SessionCompatibilityInventory { response } => Ok(response),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Attach to a session and return replayed history.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn attach_session(
        &mut self,
        session_id: SessionId,
    ) -> Result<Vec<SessionEvent>, ClientError> {
        self.attach_session_with_input_history(session_id)
            .await
            .map(|attached| attached.history)
    }

    /// Attach to a session and return replayed history plus input-history entries.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn attach_session_with_input_history(
        &mut self,
        session_id: SessionId,
    ) -> Result<AttachedSessionHistory, ClientError> {
        let mut attached = match self
            .send_request(Request::AttachSession { session_id })
            .await?
        {
            ResponsePayload::Attached {
                history,
                input_history,
                usage_summary,
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
                session,
                ..
            } => AttachedSessionHistory {
                submissions: Vec::new(),
                session,
                history,
                input_history,
                usage_summary: usage_summary.map_or_else(
                    bcode_session_models::SessionUsageSummary::default,
                    |summary| *summary,
                ),
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
            },
            _ => return Err(ClientError::UnexpectedResponse),
        };
        self.restore_state.attached_session = Some(SessionRestoreAttachment::Full { session_id });
        attached.submissions = self
            .submissions_for_history(attached.session.id, &attached.history)
            .await?;
        Ok(attached)
    }

    /// Classify session storage and start or join legacy migration when required.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects preparation.
    pub async fn prepare_session_open(
        &mut self,
        session_id: SessionId,
    ) -> Result<bcode_session_models::SessionOpenOperationSnapshot, ClientError> {
        match self
            .send_request(Request::PrepareSessionOpen { session_id })
            .await?
        {
            ResponsePayload::SessionOpenPrepared { snapshot } => Ok(snapshot),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Wait for a newer session-open snapshot or a bounded server timeout.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, the operation identity is stale, or
    /// the request is rejected.
    pub async fn wait_session_open_progress(
        &mut self,
        session_id: SessionId,
        operation_id: bcode_session_models::SessionOpenOperationId,
        after_revision: u64,
        timeout: Duration,
    ) -> Result<bcode_session_models::SessionOpenOperationSnapshot, ClientError> {
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        match self
            .send_request(Request::WaitSessionOpenProgress {
                session_id,
                operation_id,
                after_revision,
                timeout_ms,
            })
            .await?
        {
            ResponsePayload::SessionOpenPrepared { snapshot } => Ok(snapshot),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Prepare a session until it reaches a terminal state, invoking `on_progress` for every
    /// observed snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when preparation or progress observation fails.
    pub async fn prepare_session_open_until_terminal<F>(
        &mut self,
        session_id: SessionId,
        mut on_progress: F,
    ) -> Result<bcode_session_models::SessionOpenOperationSnapshot, ClientError>
    where
        F: FnMut(&bcode_session_models::SessionOpenOperationSnapshot),
    {
        self.prepare_session_open_while(session_id, |snapshot| {
            on_progress(snapshot);
            true
        })
        .await
    }

    async fn prepare_session_open_while<F>(
        &mut self,
        session_id: SessionId,
        mut on_progress: F,
    ) -> Result<bcode_session_models::SessionOpenOperationSnapshot, ClientError>
    where
        F: FnMut(&bcode_session_models::SessionOpenOperationSnapshot) -> bool,
    {
        let mut snapshot = self.prepare_session_open(session_id).await?;
        if !on_progress(&snapshot) {
            return Ok(snapshot);
        }
        let mut reconnect_attempts = 0_u8;
        while snapshot.outcome.is_none() {
            match self
                .wait_session_open_progress(
                    session_id,
                    snapshot.operation_id,
                    snapshot.revision,
                    Duration::from_secs(5),
                )
                .await
            {
                Ok(next) => {
                    snapshot = next;
                    if !on_progress(&snapshot) {
                        return Ok(snapshot);
                    }
                }
                Err(error)
                    if error.is_daemon_unavailable()
                        && reconnect_attempts < 3
                        && self.reconnect_client.is_some() =>
                {
                    reconnect_attempts = reconnect_attempts.saturating_add(1);
                    self.reconnect_for_session_open().await?;
                    snapshot = match self
                        .wait_session_open_progress(
                            session_id,
                            snapshot.operation_id,
                            snapshot.revision,
                            Duration::ZERO,
                        )
                        .await
                    {
                        Ok(recovered) => recovered,
                        Err(ClientError::Server { code, .. })
                            if code == "session_open_operation_not_found" =>
                        {
                            self.prepare_session_open(session_id).await?
                        }
                        Err(error) => return Err(error),
                    };
                    if !on_progress(&snapshot) {
                        return Ok(snapshot);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(snapshot)
    }

    async fn reconnect_for_session_open(&mut self) -> Result<(), ClientError> {
        self.reconnect_and_restore().await
    }

    async fn reconnect_and_restore(&mut self) -> Result<(), ClientError> {
        let client = self
            .reconnect_client
            .clone()
            .ok_or(ClientError::UnexpectedResponse)?;
        // A daemon that stopped is not replaced from here: this waits, idle, until real work
        // starts it again.
        client.daemon_live().await;
        let restore_state = self.restore_state.clone();
        let mut delay = Duration::from_millis(25);
        let mut attempts = 0_u32;
        let mut replacement = loop {
            match client.connect(&self.reconnect_name).await {
                Ok(connection) => break connection,
                // Bounded: a daemon that cannot be reached or started is reported, not retried
                // forever (each attempt may try to start one).
                Err(error) if error.is_daemon_unavailable() && attempts < RECONNECT_ATTEMPTS => {
                    attempts += 1;
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2).min(Duration::from_secs(2));
                }
                Err(error) => return Err(error),
            }
        };
        replacement.restore_connection_state(&restore_state).await?;
        let mut pending_events = std::mem::take(&mut self.pending_events);
        pending_events.append(&mut replacement.pending_events);
        if let Some(attachment) = &restore_state.attached_session {
            pending_events.push_back(Event::SessionViewResyncRequired {
                session_id: attachment.session_id(),
            });
        }
        replacement.pending_events = pending_events;
        *self = replacement;
        Ok(())
    }

    async fn restore_connection_state(
        &mut self,
        restore: &ConnectionRestoreState,
    ) -> Result<(), ClientError> {
        if self.restore_state.runtime_context != restore.runtime_context {
            match self
                .send_request(Request::UpdateClientRuntimeContext {
                    runtime_context: restore.runtime_context.clone(),
                })
                .await?
            {
                ResponsePayload::ClientRuntimeContextUpdated => {}
                _ => return Err(ClientError::UnexpectedResponse),
            }
        }
        if let Some(attachment) = &restore.attached_session {
            let request = match attachment {
                SessionRestoreAttachment::Full { session_id } => Request::AttachSession {
                    session_id: *session_id,
                },
                SessionRestoreAttachment::Recent { session_id, limit } => {
                    Request::AttachSessionRecent {
                        session_id: *session_id,
                        limit: *limit,
                    }
                }
                SessionRestoreAttachment::Projection {
                    session_id,
                    request,
                } => Request::AttachSessionProjectionWindow {
                    session_id: *session_id,
                    request: request.clone(),
                },
            };
            if !matches!(
                self.send_request(request).await?,
                ResponsePayload::Attached { .. }
            ) {
                return Err(ClientError::UnexpectedResponse);
            }
        }
        if restore.catalog_updates
            && !matches!(
                self.send_request(Request::SubscribeCatalogUpdates).await?,
                ResponsePayload::CatalogUpdatesSubscribed
            )
        {
            return Err(ClientError::UnexpectedResponse);
        }
        if restore.workflow_runs
            && !matches!(
                self.send_request(Request::SubscribeWorkflowRuns).await?,
                ResponsePayload::WorkflowRunsSubscribed { .. }
            )
        {
            return Err(ClientError::UnexpectedResponse);
        }
        for session_id in &restore.runtime_work_sessions {
            if !matches!(
                self.send_request(Request::SubscribeRuntimeWork {
                    session_id: *session_id,
                })
                .await?,
                ResponsePayload::RuntimeWorkSubscribed
            ) {
                return Err(ClientError::UnexpectedResponse);
            }
        }
        self.restore_state = restore.clone();
        Ok(())
    }

    /// Attach to a session and return a recent history window.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn attach_session_recent(
        &mut self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<Vec<SessionEvent>, ClientError> {
        self.attach_session_recent_with_input_history(session_id, limit)
            .await
            .map(|attached| attached.history)
    }

    /// Attach to a session and return a recent history window plus input-history entries.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn attach_session_recent_with_input_history(
        &mut self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<AttachedSessionHistory, ClientError> {
        let mut attached = match self
            .send_request(Request::AttachSessionRecent { session_id, limit })
            .await?
        {
            ResponsePayload::Attached {
                history,
                input_history,
                usage_summary,
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
                session,
                ..
            } => AttachedSessionHistory {
                submissions: Vec::new(),
                session,
                history,
                input_history,
                usage_summary: usage_summary.map_or_else(
                    bcode_session_models::SessionUsageSummary::default,
                    |summary| *summary,
                ),
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
            },
            _ => return Err(ClientError::UnexpectedResponse),
        };
        self.restore_state.attached_session =
            Some(SessionRestoreAttachment::Recent { session_id, limit });
        attached.submissions = self
            .submissions_for_history(attached.session.id, &attached.history)
            .await?;
        Ok(attached)
    }

    /// Prepare a session to a terminal state, then attach with a bounded projection window.
    ///
    /// # Errors
    ///
    /// Returns an error when preparation fails, reaches a terminal state that cannot be attached,
    /// or attach fails. Ready states use the bounded attach path; degraded/read-only and all other
    /// non-ready terminal states return without attaching.
    pub async fn prepare_then_attach_session_projection_window<F>(
        &mut self,
        session_id: SessionId,
        request: bcode_session_models::ProjectionWindowRequest,
        on_progress: F,
    ) -> Result<AttachedSessionHistory, ClientError>
    where
        F: FnMut(&bcode_session_models::SessionOpenOperationSnapshot),
    {
        let snapshot = self
            .prepare_session_open_until_terminal(session_id, on_progress)
            .await?;
        session_open_attach_readiness(&snapshot)?;
        self.attach_session_projection_window_with_input_history(session_id, request)
            .await
    }

    /// Attach to a session and return a projection-sized history window plus input-history entries.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn attach_session_projection_window_with_input_history(
        &mut self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<AttachedSessionHistory, ClientError> {
        let restore_request = request.clone();
        let mut attached = match self
            .send_request(Request::AttachSessionProjectionWindow {
                session_id,
                request,
            })
            .await?
        {
            ResponsePayload::Attached {
                history,
                input_history,
                usage_summary,
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
                session,
                ..
            } => AttachedSessionHistory {
                submissions: Vec::new(),
                session,
                history,
                input_history,
                usage_summary: usage_summary.map_or_else(
                    bcode_session_models::SessionUsageSummary::default,
                    |summary| *summary,
                ),
                import_warnings,
                draft,
                runtime_selection,
                projection_window,
            },
            _ => return Err(ClientError::UnexpectedResponse),
        };
        self.restore_state.attached_session = Some(SessionRestoreAttachment::Projection {
            session_id,
            request: restore_request,
        });
        attached.submissions = self
            .submissions_for_history(attached.session.id, &attached.history)
            .await?;
        Ok(attached)
    }

    /// Send a user message to a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn send_user_message(
        &mut self,
        session_id: SessionId,
        text: String,
        placement: bcode_session_models::PromptPlacement,
    ) -> Result<MessageAcceptance, ClientError> {
        decode_message_acceptance(
            &self
                .send_request(Request::SendUserMessageWithPlacement {
                    session_id,
                    text,
                    placement,
                })
                .await?,
        )
    }

    /// Receive without implicit reconnection, allowing the caller to expose continuity loss.
    ///
    /// # Errors
    /// Returns transport or decoding errors. Keep the future alive until completion;
    /// cancelling a partial envelope read requires discarding this connection.
    pub async fn recv_event_without_reconnect(&mut self) -> Result<Event, ClientError> {
        loop {
            let event = if let Some(event) = self.pending_events.pop_front() {
                event
            } else {
                let envelope = recv_envelope(&mut self.stream).await?;
                if envelope.kind != EnvelopeKind::Event {
                    continue;
                }
                decode_event(&envelope.payload)?
            };
            return self.observe_event(event);
        }
    }

    /// The daemon's shutdown announcement is the connection's end, not an event to deliver:
    /// it makes the client dormant and surfaces as [`ClientError::DaemonStopped`].
    fn observe_event(&self, event: Event) -> Result<Event, ClientError> {
        match event {
            Event::DaemonShutdown { reason } => {
                self.presence.stopped(reason);
                Err(ClientError::DaemonStopped { reason })
            }
            event => Ok(event),
        }
    }

    /// Receive the next server event.
    ///
    /// When the daemon stops, this waits, sending nothing and starting nothing, until real work
    /// starts it again (here or in another process of this build); then it reconnects, restores
    /// the connection's subscriptions and attachment, and delivers a resync. A daemon lost
    /// without saying so is replaced, as a crash during work needs.
    ///
    /// # Errors
    ///
    /// Returns an error when replacement/reconnection fails or an event cannot be decoded.
    pub async fn recv_event(&mut self) -> Result<Event, ClientError> {
        loop {
            let received = match self.pending_events.pop_front() {
                Some(event) => Ok(event),
                None => match recv_envelope(&mut self.stream).await {
                    Ok(envelope) if envelope.kind != EnvelopeKind::Event => continue,
                    Ok(envelope) => decode_event(&envelope.payload).map_err(ClientError::from),
                    Err(error) => Err(ClientError::from(error)),
                },
            };
            let error = match received.and_then(|event| self.observe_event(event)) {
                Ok(event) => return Ok(event),
                Err(error) => error,
            };
            let recoverable = error.is_daemon_unavailable() || error.is_daemon_stopped();
            if !recoverable || self.reconnect_client.is_none() {
                return Err(error);
            }
            self.reconnect_and_restore().await?;
        }
    }

    async fn send_request(&mut self, request: Request) -> Result<ResponsePayload, ClientError> {
        self.send_request_ref(&request).await
    }

    async fn send_request_ref(
        &mut self,
        request: &Request,
    ) -> Result<ResponsePayload, ClientError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let hello = matches!(request, Request::Hello { .. });
        let encoding = hello.then(|| bcode_metrics::startup::phase("client.hello.encode"));
        let envelope = request_envelope(request_id, request)?;
        if let Some(phase) = encoding {
            phase.finish();
        }
        let sending = hello.then(|| bcode_metrics::startup::phase("client.hello.send"));
        send_envelope(&mut self.stream, &envelope).await?;
        if let Some(phase) = sending {
            phase.finish();
        }
        let waiting = hello.then(|| bcode_metrics::startup::phase("client.hello.response"));

        let mut compaction_accepted = false;
        loop {
            // The deadline covers admission, not queued/provider execution. Transport loss
            // still terminates the wait; never retry potentially accepted work here.
            let envelope = if compaction_accepted {
                recv_envelope(&mut self.stream).await?
            } else {
                tokio::time::timeout(self.request_timeout, recv_envelope(&mut self.stream))
                    .await
                    .map_err(|_| ClientError::RequestTimeout {
                        timeout: self.request_timeout,
                    })??
            };
            if envelope.kind == EnvelopeKind::Event {
                let event = decode_event(&envelope.payload).map_err(ClientError::from)?;
                if let Event::DaemonShutdown { reason } = &event {
                    self.presence.stopped(*reason);
                }
                self.pending_events.push_back(event);
                continue;
            }
            if envelope.kind != EnvelopeKind::Response || envelope.request_id != request_id {
                continue;
            }
            let response: Response = decode_response(&envelope.payload)?;
            if matches!(
                response,
                Response::Ok(ResponsePayload::SessionCompactionAccepted)
            ) {
                if !matches!(request, Request::CompactSession { .. }) || compaction_accepted {
                    return Err(ClientError::UnexpectedResponse);
                }
                compaction_accepted = true;
                continue;
            }
            if let Some(phase) = waiting {
                phase.finish();
            }
            return match response {
                Response::Ok(payload) => Ok(payload),
                Response::Err(error) => Err(error.into()),
            };
        }
    }
}

fn session_open_attach_readiness(
    snapshot: &bcode_session_models::SessionOpenOperationSnapshot,
) -> Result<(), ClientError> {
    let session_id = snapshot.session_id;
    let stage_message = &snapshot.progress.message;
    let verified_backup_path = snapshot.backup_path.as_deref();
    match &snapshot.outcome {
        Some(bcode_session_models::SessionOpenTerminalOutcome::Ready) => Ok(()),
        Some(bcode_session_models::SessionOpenTerminalOutcome::DegradedReadOnly {
            issue_count,
            reason,
        }) => Err(ClientError::Server {
            code: "session_degraded_read_only".to_owned(),
            message: reason.as_ref().map_or_else(
                || format!(
                    "session contains {issue_count} unsupported persisted event(s); bounded history remains inspectable but writable attach is disabled"
                ),
                |reason| format!(
                    "{reason}; bounded history remains inspectable but writable attach is disabled"
                ),
            ),
        }),
        Some(bcode_session_models::SessionOpenTerminalOutcome::WriterIncompatible {
            actual,
            expected,
        }) => Err(ClientError::Server {
            code: "session_writer_incompatible".to_owned(),
            message: terminal_session_open_error_message(
                session_id,
                stage_message,
                &format!(
                    "session writer epoch {actual:?} is incompatible with expected epoch {expected}"
                ),
                verified_backup_path,
            ),
        }),
        Some(bcode_session_models::SessionOpenTerminalOutcome::RepairRequired { reason }) => {
            Err(ClientError::Server {
                code: "session_repair_required".to_owned(),
                message: terminal_session_open_error_message(
                    session_id,
                    stage_message,
                    reason,
                    verified_backup_path,
                ),
            })
        }
        Some(bcode_session_models::SessionOpenTerminalOutcome::Failed {
            kind,
            message,
            backup_path,
        }) => Err(ClientError::Server {
            code: session_open_failure_code(*kind).to_owned(),
            message: terminal_session_open_error_message(
                session_id,
                stage_message,
                message,
                backup_path.as_deref().or(verified_backup_path),
            ),
        }),
        None => Err(ClientError::UnexpectedResponse),
    }
}

fn validate_bounded_long_poll_timeout(
    operation: &'static str,
    timeout_ms: u64,
) -> Result<(), ClientError> {
    if timeout_ms == 0 || timeout_ms > 30_000 {
        return Err(ClientError::Protocol(format!(
            "{operation} wait timeout must be between 1 and 30000 milliseconds"
        )));
    }
    Ok(())
}

fn validate_session_search_backfill_wait_timeout(timeout_ms: u64) -> Result<(), ClientError> {
    validate_bounded_long_poll_timeout("backfill", timeout_ms)
}

fn validate_session_bulk_migration_wait_timeout(timeout_ms: u64) -> Result<(), ClientError> {
    validate_bounded_long_poll_timeout("bulk migration", timeout_ms)
}

fn terminal_session_open_error_message(
    session_id: SessionId,
    stage_message: &str,
    reason: &str,
    backup_path: Option<&std::path::Path>,
) -> String {
    let backup = backup_path.map_or_else(String::new, |path| {
        format!(" Retained backup: {}.", path.display())
    });
    format!(
        "session preparation failed during {stage_message}: {reason}.{backup} Diagnose with `bcode session diagnose {session_id}`."
    )
}

const fn session_open_failure_code(
    kind: bcode_session_models::SessionOpenFailureKind,
) -> &'static str {
    match kind {
        bcode_session_models::SessionOpenFailureKind::OwnedByOtherDaemon => {
            "session_active_elsewhere"
        }
        bcode_session_models::SessionOpenFailureKind::WriterIncompatible => {
            "session_writer_incompatible"
        }
        bcode_session_models::SessionOpenFailureKind::ProjectionStale => "projection_stale",
        bcode_session_models::SessionOpenFailureKind::RepairRequired => "session_repair_required",
        bcode_session_models::SessionOpenFailureKind::BackupFailed => {
            "session_migration_backup_failed"
        }
        bcode_session_models::SessionOpenFailureKind::MigrationFailed => "session_migration_failed",
        bcode_session_models::SessionOpenFailureKind::NotFound => "session_not_found",
        bcode_session_models::SessionOpenFailureKind::RequiresStorageFeatures => {
            "session_requires_features"
        }
    }
}

#[cfg(test)]
mod ipc_test_support;

#[cfg(all(test, unix))]
mod turn_observation_tests;

#[cfg(test)]
mod message_acceptance_tests {
    use super::*;
    use bcode_session_models::MessageAcceptanceDisposition as Disposition;

    #[test]
    fn outcome_matching_requires_exact_terminal_turn_identity() {
        use bcode_session_models::{ModelTurnOutcome, SessionEventKind};
        let mut event = SessionEvent {
            schema_version: 1,
            sequence: 1,
            timestamp_ms: 0,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ModelTurnStarted {
                turn_id: "wanted".to_string(),
            },
        };
        assert_eq!(matching_turn_outcome(&event, "wanted"), None);
        for outcome in [
            ModelTurnOutcome::Completed,
            ModelTurnOutcome::Cancelled,
            ModelTurnOutcome::Error,
            ModelTurnOutcome::IdleTimeout,
            ModelTurnOutcome::ToolRoundLimitReached,
            ModelTurnOutcome::ProviderUnavailable,
        ] {
            event.kind = SessionEventKind::ModelTurnFinished {
                turn_id: "wanted".to_string(),
                outcome,
                message: None,
            };
            assert_eq!(matching_turn_outcome(&event, "other"), None);
            assert_eq!(matching_turn_outcome(&event, "wanted"), Some(outcome));
        }
    }

    #[test]
    fn acceptance_decoder_preserves_all_reported_fields() {
        for disposition in [
            Disposition::StartedTurn,
            Disposition::AppliedSteering,
            Disposition::QueuedFollowUp,
            Disposition::QueuedTurn,
        ] {
            for queued in [false, true] {
                for queue_position in [None, Some(0), Some(u32::MAX)] {
                    let result = decode_message_acceptance(
                        &ResponsePayload::MessageAcceptedWithDisposition {
                            queued,
                            queue_position,
                            disposition,
                        },
                    )
                    .expect("acceptance");
                    assert_eq!(
                        result,
                        MessageAcceptance {
                            queued,
                            queue_position,
                            disposition
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn acceptance_decoder_preserves_compatibility_and_rejects_unrelated_responses() {
        assert_eq!(
            decode_message_acceptance(&ResponsePayload::MessageSent).unwrap(),
            MessageAcceptance::sent()
        );
        for queued in [false, true] {
            for queue_position in [None, Some(0), Some(u32::MAX)] {
                assert_eq!(
                    decode_message_acceptance(&ResponsePayload::MessageAccepted {
                        queued,
                        queue_position
                    })
                    .unwrap(),
                    MessageAcceptance {
                        queued,
                        queue_position,
                        disposition: Disposition::StartedTurn,
                    }
                );
            }
        }
        assert!(matches!(
            decode_message_acceptance(&ResponsePayload::ComposerDraftSet),
            Err(ClientError::UnexpectedResponse)
        ));
    }
}

fn select_pending_tool_exchange(
    exchanges: Vec<PendingToolExchangeSummary>,
    exchange_id: &str,
) -> Result<Option<PendingToolExchangeSummary>, ClientError> {
    let mut matches = exchanges
        .into_iter()
        .filter(|exchange| exchange.request.exchange_id == exchange_id);
    let exchange = matches.next();
    if matches.next().is_some() {
        return Err(ClientError::Protocol(
            "ambiguous pending interaction identifier".to_owned(),
        ));
    }
    Ok(exchange)
}

#[cfg(test)]
mod session_progress_tests {
    use super::*;
    use bcode_workflow_view_models::{
        SESSION_PROGRESS_VERSION, SessionProgressObservation, SessionProgressUnavailableReason,
    };

    fn snapshot(id: SessionId) -> SessionProgressSnapshot {
        SessionProgressSnapshot {
            version: SESSION_PROGRESS_VERSION,
            session_id: id.to_string(),
            observation: SessionProgressObservation::Available {
                epoch: "public-epoch".into(),
                counter: 7,
                last_progress_at_ms: Some(123),
            },
        }
    }

    fn wire_decode(value: SessionProgressSnapshot) -> ResponsePayload {
        let response = Response::Ok(ResponsePayload::SessionProgressSnapshot { snapshot: value });
        let envelope = bcode_ipc::response_envelope(1, &response).unwrap();
        match decode_response(&envelope.payload).unwrap() {
            Response::Ok(payload) => payload,
            Response::Err(_) => panic!("expected successful progress response"),
        }
    }

    #[test]
    fn decodes_exact_content_free_public_snapshot_through_the_wire() {
        let id = SessionId::new();
        let expected = snapshot(id);
        let decoded = decode_session_progress_response(wire_decode(expected.clone()), id).unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::json!({
                "version": SESSION_PROGRESS_VERSION,
                "session_id": id.to_string(),
                "observation": {
                    "status": "available", "epoch": "public-epoch", "counter": 7,
                    "last_progress_at_ms": 123
                }
            })
        );
        let request =
            bcode_ipc::request_envelope(1, &Request::SessionProgressSnapshot { session_id: id })
                .unwrap();
        assert!(matches!(
            bcode_ipc::decode_request(&request.payload).unwrap(),
            Request::SessionProgressSnapshot { session_id } if session_id == id
        ));
    }

    #[test]
    fn preserves_unavailable_coverage_without_inventing_a_counter() {
        let id = SessionId::new();
        let expected = SessionProgressSnapshot {
            observation: SessionProgressObservation::Unavailable {
                reason: SessionProgressUnavailableReason::CoverageUnavailable,
            },
            ..snapshot(id)
        };
        let decoded = decode_session_progress_response(wire_decode(expected.clone()), id).unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(decoded.advanced_since(&snapshot(id)), None);
    }

    #[test]
    fn workflow_activity_request_roundtrips_retained_scan_coordinates() {
        let request = Request::WorkflowActivityPage {
            request: bcode_workflow_view_models::WorkflowActivityPageRequest {
                version: bcode_workflow_view_models::WORKFLOW_ACTIVITY_VERSION,
                scan_id: Some("opaque-scan".into()),
                root_run_id: "root".into(),
                run_id: "child".into(),
                expected_revision: Some(3),
                section: bcode_workflow_view_models::WorkflowActivitySection::Children,
                cursor: Some("opaque-cursor".into()),
                limit: 100,
            },
        };
        let encoded = bcode_ipc::request_envelope(1, &request).unwrap();
        let decoded = bcode_ipc::decode_request(&encoded.payload).unwrap();
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            serde_json::to_value(request).unwrap()
        );
        let response = Response::Ok(ResponsePayload::WorkflowActivityClosed);
        let encoded = bcode_ipc::response_envelope(1, &response).unwrap();
        assert!(matches!(
            decode_response(&encoded.payload).unwrap(),
            Response::Ok(ResponsePayload::WorkflowActivityClosed)
        ));
    }

    #[test]
    fn workflow_activity_response_preserves_asof_coverage_and_unavailable_progress() {
        let page = bcode_workflow_view_models::WorkflowActivityPage {
            version: bcode_workflow_view_models::WORKFLOW_ACTIVITY_VERSION,
            scan_id: "scan".into(),
            root_run_id: "root".into(),
            snapshot_started_at_ms: 123,
            snapshot_age_ms: 5,
            scan_lifetime_ms: 120_000,
            current_idle_eligible: false,
            run_id: "root".into(),
            revision: 2,
            section: bcode_workflow_view_models::WorkflowActivitySection::Attempts,
            attempts: vec![bcode_workflow_view_models::WorkflowActivityAttempt {
                dispatch_identity: "dispatch".into(),
                node_id: "node".into(),
                activation_id: "activation".into(),
                attempt: 1,
                terminal: false,
                session_id: Some("session".into()),
                observation: bcode_workflow_view_models::AttemptObservation::Unavailable {
                    reason: bcode_workflow_view_models::WorkflowAttemptUnavailableReason::UnknownDispatchSource,
                },
                progress: Some(SessionProgressSnapshot {
                    version: SESSION_PROGRESS_VERSION,
                    session_id: "session".into(),
                    observation: SessionProgressObservation::Unavailable {
                        reason: SessionProgressUnavailableReason::CoverageUnavailable,
                    },
                }),
            }],
            children: vec![],
            next_cursor: None,
            inventory_exhausted: true,
            subtree_coverage_complete: true,
            issues: vec!["live coverage unavailable".into()],
        };
        let encoded = bcode_ipc::response_envelope(
            1,
            &Response::Ok(ResponsePayload::WorkflowActivityPage { page: page.clone() }),
        )
        .unwrap();
        match decode_response(&encoded.payload).unwrap() {
            Response::Ok(ResponsePayload::WorkflowActivityPage { page: decoded }) => {
                assert_eq!(decoded, page);
                assert!(decoded.subtree_coverage_complete);
                assert!(!decoded.current_idle_eligible);
                assert_eq!(
                    decoded.attempts[0]
                        .progress
                        .as_ref()
                        .unwrap()
                        .advanced_since(decoded.attempts[0].progress.as_ref().unwrap()),
                    None
                );
            }
            _ => panic!("expected typed workflow activity page"),
        }
    }

    #[test]
    fn rejects_wrong_identity_future_versions_and_unexpected_payloads() {
        let id = SessionId::new();
        assert!(matches!(
            decode_session_progress_response(wire_decode(snapshot(SessionId::new())), id),
            Err(ClientError::Protocol(_))
        ));
        let mut legacy = snapshot(id);
        legacy.version = 1;
        assert!(matches!(
            decode_session_progress_response(wire_decode(legacy), id),
            Err(ClientError::Protocol(_))
        ));
        let mut future = snapshot(id);
        future.version += 1;
        assert!(matches!(
            decode_session_progress_response(wire_decode(future), id),
            Err(ClientError::Protocol(_))
        ));
        assert!(matches!(
            decode_session_progress_response(ResponsePayload::PresentationNoteAppended, id),
            Err(ClientError::UnexpectedResponse)
        ));
    }
}

#[cfg(test)]
mod client_timeout_tests {
    #[test]
    fn pending_exchange_selection_preserves_schema_and_rejects_ambiguity() {
        let exchange = bcode_session_models::PendingToolExchangeSummary {
            interaction_route: None,
            session_id: bcode_session_models::SessionId::new(),
            request: bcode_session_models::ToolExchangeRequest {
                invocation_id: "invocation".to_owned(),
                exchange_id: "target".to_owned(),
                producer_id: "producer".to_owned(),
                schema: "future.schema".to_owned(),
                schema_version: u32::MAX,
                payload: serde_json::json!({ "opaque": [1, "value"] }),
                response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
            },
        };
        let mut other = exchange.clone();
        other.request.exchange_id = "other".to_owned();
        let selected = super::select_pending_tool_exchange(vec![other, exchange.clone()], "target")
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(selected).unwrap(),
            serde_json::to_value(exchange.clone()).unwrap()
        );
        for conflicting_session in [false, true] {
            let mut duplicate = exchange.clone();
            if conflicting_session {
                duplicate.session_id = bcode_session_models::SessionId::new();
                duplicate.request.payload = serde_json::json!({ "secret": "must-not-leak" });
            }
            let error =
                super::select_pending_tool_exchange(vec![exchange.clone(), duplicate], "target")
                    .unwrap_err();
            assert!(matches!(error, super::ClientError::Protocol(ref message)
                if message == "ambiguous pending interaction identifier"));
        }
        assert!(
            super::select_pending_tool_exchange(vec![exchange], "missing")
                .unwrap()
                .is_none()
        );
        assert!(
            super::select_pending_tool_exchange(vec![], "target")
                .unwrap()
                .is_none()
        );
    }

    use super::{
        BcodeClient, ClientError, resolve_path_from, session_open_attach_readiness,
        terminal_session_open_error_message,
    };
    use bcode_session_models::{
        SessionId, SessionMigrationProgress, SessionMigrationStage, SessionOpenOperationId,
        SessionOpenOperationSnapshot, SessionOpenTerminalOutcome,
    };
    use std::path::Path;
    use std::time::Duration;

    #[cfg(unix)]
    #[tokio::test]
    async fn typed_definition_inspection_rejects_untrusted_responses() {
        use bcode_workflow::WorkflowAuthoringApplication as _;
        for (identity, version) in [("requested", 1), ("wrong", 1), ("requested", 2)] {
            let workflow = bcode_workflow::WorkflowBuilder::new(
                "requested",
                bcode_workflow::Step::task("node", |value: u32, _context| async move { Ok(value) }),
            )
            .build()
            .expect("valid workflow");
            let value = serde_json::to_value(workflow.definition()).expect("definition value");
            let mut definition = bcode_workflow::StoredWorkflowDefinition {
                definition_id: identity.to_string(),
                version,
                checksum_sha256: bcode_workflow::workflow_canonical_value_sha256(&value)
                    .expect("checksum"),
                definition_json: serde_json::to_string(&value).expect("definition JSON"),
            };
            assert!(
                definition.definition().is_ok(),
                "mismatch fixtures must otherwise validate"
            );
            if identity == "requested" && version == 1 {
                definition.definition_json = "private malformed content".to_string();
            }
            let directory =
                std::path::PathBuf::from(format!("/tmp/bci-{}", SessionOpenOperationId::new()));
            crate::ipc_test_support::create_socket_directory(&directory).expect("socket directory");
            let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("inspect.sock"));
            let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
            let server = tokio::spawn(async move {
                let mut stream = listener.accept().await.expect("accept");
                let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response)
                        .expect("hello envelope"),
                )
                .await
                .expect("hello reply");
                let request = bcode_ipc::recv_envelope(&mut stream)
                    .await
                    .expect("inspect request");
                let response = bcode_ipc::Response::Ok(
                    bcode_ipc::ResponsePayload::WorkflowDefinitionDescription {
                        definition: Some(definition),
                    },
                );
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response)
                        .expect("response envelope"),
                )
                .await
                .expect("reply");
            });
            let error = BcodeClient::new(endpoint)
                .inspect_workflow_definition("requested".to_string(), 1)
                .await
                .expect_err("reject untrusted content");
            let failure = bcode_workflow::WorkflowAuthoringFailure::StateUnavailable;
            assert!(
                matches!(error, ClientError::Server { code, message } if code == failure.code() && message == failure.to_string())
            );
            server.await.expect("server");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn typed_command_transport_loss_is_unknown_without_automatic_replay() {
        use bcode_command::application::{
            CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
        };
        let directory = tempfile::tempdir().unwrap();
        let socket_directory = directory.path().join("ipc");
        crate::ipc_test_support::create_socket_directory(&socket_directory).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_directory.join("command.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon: matching_daemon_status(),
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
            let invoke = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            assert!(matches!(
                bcode_ipc::decode_request(&invoke.payload).unwrap(),
                bcode_ipc::Request::InvokeApplicationCommand { .. }
            ));
            // The owner could have committed effects here; deliberately lose its response.
            drop(stream);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "uncertain commands must not be replayed automatically"
            );
        });
        let client = BcodeClient::new(endpoint).with_runtime_context(None);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            client.invoke_command(CommandInvocationRequest {
                plugin_id: "test.command".into(),
                invocation_id: "lost-response".into(),
                agent_id: None,
                launch_root: None,
                deadline_ms: 1000,
                command: bcode_command::InvokeCommandRequest {
                    command_id: "effect".into(),
                    args: std::collections::BTreeMap::new(),
                    context: None,
                },
            }),
        )
        .await
        .unwrap();
        assert_eq!(result.invocation_id, "lost-response");
        assert!(matches!(
            result.outcome,
            CommandInvocationOutcome::Unknown(_)
        ));
        assert!(
            !client
                .cancel_command("lost-response".into())
                .await
                .unwrap()
                .accepted
        );
        server.await.unwrap();
    }

    pub fn matching_daemon_status() -> bcode_ipc::DaemonStatus {
        let (_path, digest) = bcode_daemon_lifecycle::current_executable_identity()
            .expect("current executable identity");
        bcode_ipc::DaemonStatus {
            namespace: bcode_ipc::daemon_namespace(),
            protocol_version: u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION),
            artifact_id: Some(bcode_ipc::ArtifactId::current()),
            build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.to_owned(),
            executable_digest: Some(digest),
            storage_writer_epoch: Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            state_location_id: Some(bcode_ipc::state_location_id()),
            ..bcode_ipc::DaemonStatus::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_validation_transmits_normalized_payload_on_both_dispatch_paths() {
        use super::{
            ClientRuntimeContext, PluginServiceResponse, Request, Response, ResponsePayload,
        };
        use std::collections::BTreeMap;

        let context = ClientRuntimeContext {
            selected_provider_plugin_id: Some("bcode.fake-provider".to_owned()),
            provider_context: bcode_model::ProviderRequestContext {
                auth_profile: Some("fixture-account".to_owned()),
                settings: BTreeMap::from([("fixture".to_owned(), "advanced-chat".to_owned())]),
                env: BTreeMap::from([(
                    "FIXTURE_TOKEN".to_owned(),
                    "synthetic-test-token".to_owned(),
                )]),
                ..Default::default()
            },
            ..Default::default()
        };
        for provider in [Some("bcode.fake-provider".to_owned()), None] {
            let directory =
                std::path::PathBuf::from(format!("/tmp/bcv-{}", SessionOpenOperationId::new()));
            crate::ipc_test_support::create_socket_directory(&directory).unwrap();
            let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("validation.sock"));
            let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
            let expected_provider = provider.clone();
            let expected_context = context.provider_context.clone();
            let server = tokio::spawn(async move {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = Response::Ok(ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let (interface_id, operation, payload) =
                    match bcode_ipc::decode_request(&envelope.payload).unwrap() {
                        Request::InvokePluginService {
                            plugin_id,
                            interface_id,
                            operation,
                            payload,
                        } => {
                            assert_eq!(Some(plugin_id), expected_provider);
                            (interface_id, operation, payload)
                        }
                        Request::CallPluginService {
                            interface_id,
                            operation,
                            payload,
                        } => {
                            assert!(expected_provider.is_none());
                            (interface_id, operation, payload)
                        }
                        other => panic!("unexpected request: {other:?}"),
                    };
                assert_eq!(interface_id, bcode_model::MODEL_PROVIDER_INTERFACE_ID);
                assert_eq!(operation, bcode_model::OP_VALIDATE_CONFIG);
                let request: bcode_model::ValidateConfigRequest =
                    serde_json::from_slice(&payload).unwrap();
                assert_eq!(request.provider_context, expected_context);
                assert!(request.config.is_empty());
                assert!(request.profile.is_none());
                let response = Response::Ok(ResponsePayload::PluginServiceResult {
                    response: PluginServiceResponse {
                        payload: br#"{"valid":true}"#.to_vec(),
                        error: None,
                    },
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(envelope.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            });
            let validation = BcodeClient::new(endpoint)
                .with_runtime_context(Some(context.clone()))
                .validate_model_config(provider)
                .await
                .unwrap();
            assert!(validation.valid);
            server.await.unwrap();
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn daemon_identity_rejects_same_artifact_with_different_executable_digest() {
        let matching = matching_daemon_status();
        let resigned = bcode_ipc::DaemonStatus {
            executable_digest: Some("different-signed-executable-digest".to_owned()),
            ..matching
        };

        assert!(BcodeClient::verify_daemon_identity(&resigned).is_err());
    }

    #[test]
    fn daemon_identity_matrix_rejects_every_incompatible_capability() {
        let matching = matching_daemon_status();
        BcodeClient::verify_daemon_identity(&matching).expect("matching daemon");

        let cases = [
            bcode_ipc::DaemonStatus {
                artifact_id: Some(
                    bcode_ipc::ArtifactId::parse("other-artifact")
                        .expect("other artifact identity"),
                ),
                ..matching.clone()
            },
            bcode_ipc::DaemonStatus {
                protocol_version: matching.protocol_version.saturating_add(1),
                ..matching.clone()
            },
            bcode_ipc::DaemonStatus {
                build_fingerprint: "other-build".to_owned(),
                ..matching.clone()
            },
            bcode_ipc::DaemonStatus {
                storage_writer_epoch: matching.storage_writer_epoch.map(|value| value + 1),
                ..matching.clone()
            },
            // A daemon serving a different state location must be refused: connecting
            // would let this client mutate another location's canonical session storage.
            bcode_ipc::DaemonStatus {
                state_location_id: Some("other-state-location".to_owned()),
                ..matching.clone()
            },
            // A daemon that advertises no state location is unverifiable, not assumed local.
            bcode_ipc::DaemonStatus {
                state_location_id: None,
                ..matching.clone()
            },
            bcode_ipc::DaemonStatus {
                session_event_schema_version: matching
                    .session_event_schema_version
                    .map(|value| value + 1),
                ..matching.clone()
            },
            bcode_ipc::DaemonStatus {
                storage_writer_epoch: None,
                session_event_schema_version: None,
                ..matching
            },
        ];
        for daemon in cases {
            let error = BcodeClient::verify_daemon_identity(&daemon)
                .expect_err("incompatible capability must fail before requests");
            let ClientError::IncompatibleDaemon { message } = error else {
                panic!("expected incompatible daemon");
            };
            assert!(message.contains("artifact="));
            assert!(message.contains("session_event_schema="));
            assert!(message.contains("storage_writer_epoch="));
            assert!(message.contains("protocol="));
            assert!(message.contains("build="));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_dispatched_page_cancels_successor_before_returning() {
        for final_page in [false, true] {
            interrupted_page_successor(final_page).await;
        }
    }

    #[cfg(unix)]
    async fn interrupted_page_successor(final_page: bool) {
        let dir = std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(dir.join("catalog.sock"));
        let listener = crate::ipc_test_support::SocketListener::bind(&endpoint).unwrap();
        let (dispatched, interrupted) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut signal = Some(dispatched);
            let mut held_page = None;
            for step in 0..3 {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion::current(),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let operation = bcode_ipc::decode_request(&request.payload).unwrap();
                if step == 0 {
                    assert!(matches!(
                        operation,
                        bcode_ipc::Request::WorkflowLaunchCatalog(_)
                    ));
                    held_page = Some((stream, request.request_id));
                    signal.take().unwrap().send(()).unwrap();
                    continue;
                }
                let expected = if step == 1 { "previous" } else { "successor" };
                assert!(
                    matches!(operation, bcode_ipc::Request::CancelWorkflowDiscovery { token } if token == expected)
                );
                let response = bcode_ipc::Response::Ok(
                    bcode_ipc::ResponsePayload::WorkflowDiscoveryCancelled {
                        released: step == 2,
                    },
                );
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                if step == 1 {
                    let (mut page_stream, id) = held_page.take().unwrap();
                    let response = bcode_ipc::Response::Ok(
                        bcode_ipc::ResponsePayload::WorkflowLaunchCatalog {
                            page: bcode_workflow::WorkflowLaunchCatalogPage {
                                detail_token: final_page.then(|| "successor".into()),
                                version: bcode_workflow::WORKFLOW_LAUNCH_CATALOG_VERSION,
                                items: vec![],
                                diagnostics: vec![],
                                discovery_token: None,
                                next_cursor: (!final_page).then(|| {
                                    bcode_workflow::WorkflowLaunchCatalogCursor {
                                        title: "next".into(),
                                        source_key: "next".into(),
                                        result_token: Some("successor".into()),
                                    }
                                }),
                            },
                        },
                    );
                    bcode_ipc::send_envelope(
                        &mut page_stream,
                        &bcode_ipc::response_envelope(id, &response).unwrap(),
                    )
                    .await
                    .unwrap();
                }
            }
        });
        let client = BcodeClient::new(endpoint);
        let request = serde_json::from_value(serde_json::json!({
            "version": bcode_workflow::WORKFLOW_LAUNCH_CATALOG_VERSION, "workspace": ".", "limit": 1,
            "cursor": {"title": "previous", "source_key": "previous", "result_token": "previous"}
        })).unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Box::pin(client.workflow_launch_catalog_until(request, async {
                interrupted.await.unwrap();
            })),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.is_none());
        server.await.unwrap();
        assert!(!dir.join("catalog.sock").exists());
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_retained_page_does_not_dispatch_after_cancellation() {
        let dir = std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(dir.join("catalog.sock"));
        let listener = crate::ipc_test_support::SocketListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion::current(),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let operation = bcode_ipc::decode_request(&request.payload).unwrap();
                assert!(
                    matches!(operation, bcode_ipc::Request::CancelWorkflowDiscovery { token } if token == "previous")
                );
                let payload =
                    bcode_ipc::ResponsePayload::WorkflowDiscoveryCancelled { released: true };
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(
                        request.request_id,
                        &bcode_ipc::Response::Ok(payload),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            }
        });
        let client = BcodeClient::new(endpoint);
        let request = serde_json::from_value(serde_json::json!({
            "version": bcode_workflow::WORKFLOW_LAUNCH_CATALOG_VERSION, "workspace": ".", "limit": 1,
            "cursor": {"title": "previous", "source_key": "previous", "result_token": "previous"}
        })).unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Box::pin(client.workflow_launch_catalog_until(request, std::future::ready(()))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.is_none());
        server.await.unwrap();
        assert!(!dir.join("catalog.sock").exists());
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_catalog_admission_releases_token_without_discovery() {
        let dir = std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(dir.join("catalog.sock"));
        let listener = crate::ipc_test_support::SocketListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            for admission in [true, false] {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion::current(),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let operation = bcode_ipc::decode_request(&request.payload).unwrap();
                let payload = if admission {
                    assert!(
                        matches!(operation, bcode_ipc::Request::WorkflowLaunchCatalog(ref request)
                        if request.incremental && request.discovery_token.is_none())
                    );
                    bcode_ipc::ResponsePayload::WorkflowLaunchCatalog {
                        page: bcode_workflow::WorkflowLaunchCatalogPage {
                            detail_token: None,
                            version: bcode_workflow::WORKFLOW_LAUNCH_CATALOG_VERSION,
                            discovery_token: Some("admitted".to_string()),
                            items: vec![],
                            diagnostics: vec![],
                            next_cursor: None,
                        },
                    }
                } else {
                    assert!(
                        matches!(operation, bcode_ipc::Request::CancelWorkflowDiscovery { token } if token == "admitted")
                    );
                    bcode_ipc::ResponsePayload::WorkflowDiscoveryCancelled { released: true }
                };
                let response = bcode_ipc::Response::Ok(payload);
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            }
        });
        let client = BcodeClient::new(endpoint);
        let request = serde_json::from_value(serde_json::json!({
            "version": bcode_workflow::WORKFLOW_LAUNCH_CATALOG_VERSION,
            "workspace": ".", "limit": 1,
        }))
        .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Box::pin(client.workflow_launch_catalog_until(request, std::future::ready(()))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.is_none());
        server.await.unwrap();
        assert!(!dir.join("catalog.sock").exists());
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_endpoint_warm_handshake_uses_one_connection_without_startup() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcw-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("warm.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let expected_client_id = bcode_session_models::ClientId::new();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("receive hello");
            assert!(matches!(
                bcode_ipc::decode_request(&hello.payload).expect("decode hello"),
                bcode_ipc::Request::Hello { artifact_id: Some(artifact_id), .. }
                    if artifact_id == bcode_ipc::ArtifactId::current()
            ));
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: expected_client_id,
                daemon: matching_daemon_status(),
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");
        });
        let client = BcodeClient::new(endpoint);

        let connection = client
            .connect("custom-warm-test")
            .await
            .expect("warm connect");
        assert_eq!(connection.client_id(), Some(expected_client_id));

        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_custom_endpoint_requires_running_without_auto_start() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcm-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let socket_path = socket_dir.join("missing.sock");
        let client = BcodeClient::new(bcode_ipc::IpcEndpoint::unix_socket(socket_path.clone()));

        let error = client
            .connect("custom-missing-test")
            .await
            .expect_err("custom endpoint must require a running daemon");
        assert!(error.is_daemon_unavailable());
        assert!(!socket_path.exists());

        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connection_timeout_is_distinct_and_does_not_trigger_auto_start() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("connect-timeout.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let _hello = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("receive hello");
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let client = BcodeClient::new(endpoint)
            .with_daemon_availability(super::DaemonAvailability::AutoStart)
            .with_connect_timeout(Duration::from_millis(10))
            .with_request_timeout(Duration::from_secs(1));

        let error = client
            .connect("connect-timeout-test")
            .await
            .expect_err("unresponsive reachable endpoint must time out");
        assert!(matches!(
            error,
            ClientError::ConnectTimeout { timeout } if timeout == Duration::from_millis(10)
        ));
        assert!(!error.is_daemon_unavailable());

        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mismatched_artifact_hello_is_rejected_explicitly() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bci-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("artifact.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("hello request");
            let daemon = bcode_ipc::DaemonStatus {
                artifact_id: Some(
                    bcode_ipc::ArtifactId::parse("foreign-artifact")
                        .expect("foreign artifact identity"),
                ),
                ..matching_daemon_status()
            };
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope = bcode_ipc::response_envelope(hello.request_id, &response)
                .expect("hello response envelope");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello response");
        });

        let client = BcodeClient::new(endpoint)
            .with_daemon_availability(super::DaemonAvailability::RequireRunning);
        let error = client
            .connect("artifact-mismatch-test")
            .await
            .expect_err("foreign artifact must be rejected");
        assert!(matches!(error, ClientError::IncompatibleDaemon { .. }));
        assert!(error.to_string().contains("foreign-artifact"));

        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_compaction_outlives_request_deadline() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("client.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("request");
            for payload in [
                bcode_ipc::ResponsePayload::SessionCompactionAccepted,
                bcode_ipc::ResponsePayload::SessionCompacted {
                    compacted: true,
                    message: "compacted".to_owned(),
                },
            ] {
                let terminal =
                    matches!(payload, bcode_ipc::ResponsePayload::SessionCompacted { .. });
                if terminal {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let envelope = bcode_ipc::response_envelope(
                    request.request_id,
                    &bcode_ipc::Response::Ok(payload),
                )
                .expect("response");
                bcode_ipc::send_envelope(&mut stream, &envelope)
                    .await
                    .expect("send");
            }
        });
        let stream = bcode_ipc::LocalIpcStream::connect(&endpoint)
            .await
            .expect("connect");
        let mut connection = super::ClientConnection {
            stream,
            next_request_id: 1,
            client_id: None,
            verified_daemon: None,
            pending_events: std::collections::VecDeque::new(),
            request_timeout: Duration::from_millis(50),
            reconnect_client: None,
            reconnect_name: std::sync::Arc::from(""),
            restore_state: super::ConnectionRestoreState::default(),
            presence: super::presence::Presence::default(),
        };
        assert!(matches!(
            connection
                .send_request(bcode_ipc::Request::CompactSession {
                    session_id: SessionId::new(),
                })
                .await,
            Ok(bcode_ipc::ResponsePayload::SessionCompacted {
                compacted: true,
                ..
            })
        ));
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrelated_events_remain_buffered_in_fifo_order_during_requests() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bce-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("client.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("request envelope");
            for revision in [11, 12] {
                let event = bcode_ipc::Event::SessionCatalogUpdated { revision };
                let envelope = bcode_ipc::event_envelope(&event).expect("event envelope");
                bcode_ipc::send_envelope(&mut stream, &envelope)
                    .await
                    .expect("send event");
            }
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Pong);
            let envelope = bcode_ipc::response_envelope(request.request_id, &response)
                .expect("response envelope");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send response");
        });
        let stream = bcode_ipc::LocalIpcStream::connect(&endpoint)
            .await
            .expect("connect");
        let mut connection = super::ClientConnection {
            stream,
            next_request_id: 1,
            client_id: None,
            verified_daemon: None,
            pending_events: std::collections::VecDeque::new(),
            request_timeout: Duration::from_secs(1),
            reconnect_client: None,
            reconnect_name: std::sync::Arc::from(""),
            restore_state: super::ConnectionRestoreState::default(),
            presence: super::presence::Presence::default(),
        };

        assert!(matches!(
            connection.send_request(bcode_ipc::Request::Ping).await,
            Ok(bcode_ipc::ResponsePayload::Pong)
        ));
        for expected in [11, 12] {
            assert_eq!(
                connection.recv_event().await.expect("buffered event"),
                bcode_ipc::Event::SessionCatalogUpdated { revision: expected }
            );
        }
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("event socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stateless_catalog_requests_preserve_directory_and_sources() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcs-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("catalog.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let expected = std::env::current_dir().unwrap().join("relative-workspace");
        let server = tokio::spawn(async move {
            for refresh in [false, true] {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let decoded = bcode_ipc::decode_request(&request.payload).unwrap();
                let payload = if refresh {
                    match decoded {
                        bcode_ipc::Request::RefreshSessionCatalog {
                            working_directory,
                            sources,
                        } => {
                            assert_eq!(working_directory.as_ref(), Some(&expected));
                            assert_eq!(sources, Some(vec!["local".to_owned()]));
                        }
                        other => panic!("unexpected refresh request: {other:?}"),
                    }
                    bcode_ipc::ResponsePayload::SessionCatalogRefreshed {
                        sessions: vec![],
                        catalog_status: bcode_session_models::SessionCatalogStatus::Loaded,
                        catalog_sources: vec![],
                        catalog_revision: 2,
                    }
                } else {
                    assert!(
                        matches!(decoded, bcode_ipc::Request::ListSessions { working_directory } if working_directory == expected)
                    );
                    bcode_ipc::ResponsePayload::SessionList {
                        sessions: vec![],
                        catalog_status: bcode_session_models::SessionCatalogStatus::Loaded,
                        catalog_sources: vec![],
                        catalog_revision: 1,
                    }
                };
                let response = bcode_ipc::Response::Ok(payload);
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            }
        });
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_secs(5));
        let listed = client
            .list_sessions_in_working_directory("relative-workspace".into())
            .await
            .unwrap();
        assert_eq!(listed.catalog_revision, 1);
        let refreshed = client
            .refresh_session_catalog_in_working_directory(
                "relative-workspace".into(),
                Some(vec!["local".to_owned()]),
            )
            .await
            .unwrap();
        assert_eq!(refreshed.catalog_revision, 2);
        server.await.unwrap();
        std::fs::remove_dir_all(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exact_cancellation_preserves_target_and_acknowledgement_over_ipc() {
        use bcode_ipc::{Request, Response, ResponsePayload};
        use bcode_session_models::ClientId;

        let socket_dir = std::path::PathBuf::from(format!("/tmp/bcc-{}", SessionId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("cancel.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let session_id = SessionId::new();
        let server = tokio::spawn(async move {
            for cancelled in [false, true] {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let response = Response::Ok(ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                assert_eq!(
                    bcode_ipc::decode_request(&request.payload).unwrap(),
                    Request::CancelSessionTurn {
                        session_id,
                        expected_turn_id: Some("turn-具体".to_owned()),
                        clear_queue: false,
                    }
                );
                let response =
                    Response::Ok(ResponsePayload::TurnCancellationRequested { cancelled });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            }
        });
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_secs(5));
        for expected in [false, true] {
            assert_eq!(
                client
                    .cancel_exact_session_turn(session_id, "turn-具体".to_owned())
                    .await
                    .unwrap(),
                expected
            );
        }
        server.await.unwrap();
        std::fs::remove_dir_all(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn catalog_relative_directory_is_resolved_before_transport() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcd-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("catalog.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let expected = std::env::current_dir().unwrap().join("relative-workspace");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let decoded = bcode_ipc::decode_request(&request.payload).unwrap();
            assert!(
                matches!(decoded, bcode_ipc::Request::ListSessions { working_directory } if working_directory == expected)
            );
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::SessionList {
                sessions: vec![],
                catalog_status: bcode_session_models::SessionCatalogStatus::Loaded,
                catalog_sources: vec![],
                catalog_revision: 1,
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
        });
        let stream = bcode_ipc::LocalIpcStream::connect(&endpoint).await.unwrap();
        let mut connection = super::ClientConnection {
            stream,
            next_request_id: 1,
            client_id: None,
            verified_daemon: None,
            pending_events: std::collections::VecDeque::new(),
            request_timeout: Duration::from_secs(5),
            reconnect_client: None,
            reconnect_name: std::sync::Arc::from(""),
            restore_state: super::ConnectionRestoreState::default(),
            presence: super::presence::Presence::default(),
        };
        let result = connection
            .list_sessions_in_working_directory("relative-workspace".into())
            .await
            .unwrap();
        assert_eq!(result.catalog_revision, 1);
        server.await.unwrap();
        std::fs::remove_dir_all(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn catalog_watcher_delivers_queued_completion_and_closes_on_drop() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcw-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("catalog.sock"));
        let listener = crate::ipc_test_support::SocketListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon: matching_daemon_status(),
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
            let subscription = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            assert!(matches!(
                bcode_ipc::decode_request(&subscription.payload).unwrap(),
                bcode_ipc::Request::SubscribeCatalogUpdates
            ));
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(
                    subscription.request_id,
                    &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::CatalogUpdatesSubscribed),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            for revision in [1, 3] {
                let request = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                assert!(matches!(
                    bcode_ipc::decode_request(&request.payload).unwrap(),
                    bcode_ipc::Request::ListSessionsWithScope {
                        scope: bcode_session_models::SessionDiscoveryScope::WorkingDirectory(_)
                    }
                ));
                if revision == 1 {
                    for queued in [1, 3] {
                        bcode_ipc::send_envelope(
                            &mut stream,
                            &bcode_ipc::event_envelope(&bcode_ipc::Event::SessionCatalogUpdated {
                                revision: queued,
                            })
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                    }
                }
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::SessionList {
                    sessions: vec![],
                    catalog_status: if revision == 1 {
                        bcode_session_models::SessionCatalogStatus::Loading
                    } else {
                        bcode_session_models::SessionCatalogStatus::Loaded
                    },
                    catalog_sources: vec![],
                    catalog_revision: revision,
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            }
            assert!(bcode_ipc::recv_envelope(&mut stream).await.is_err());
        });
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_secs(5));
        let mut watcher = client.watch_session_catalog().await.unwrap();
        assert_eq!(
            watcher.initial_snapshot().await.unwrap().catalog_status,
            bcode_session_models::SessionCatalogStatus::Loading
        );
        let completed = tokio::time::timeout(Duration::from_secs(5), watcher.next_snapshot())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.catalog_revision, 3);
        assert_eq!(
            completed.catalog_status,
            bcode_session_models::SessionCatalogStatus::Loaded
        );
        drop(watcher);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert!(!socket_dir.join("catalog.sock").exists());
        std::fs::remove_dir(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_poll_transport_timeout_is_distinct_from_operation_failure() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bct-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("timeout.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let _request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("wait request");
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let stream = bcode_ipc::LocalIpcStream::connect(&endpoint)
            .await
            .expect("connect");
        let mut connection = super::ClientConnection {
            stream,
            next_request_id: 1,
            client_id: None,
            verified_daemon: None,
            pending_events: std::collections::VecDeque::new(),
            request_timeout: Duration::from_millis(10),
            reconnect_client: None,
            reconnect_name: std::sync::Arc::from(""),
            restore_state: super::ConnectionRestoreState::default(),
            presence: super::presence::Presence::default(),
        };
        let session_id = SessionId::new();

        assert!(matches!(
            connection
                .wait_session_open_progress(
                    session_id,
                    SessionOpenOperationId::new(),
                    0,
                    Duration::from_secs(5),
                )
                .await,
            Err(ClientError::RequestTimeout { timeout })
                if timeout == Duration::from_millis(10)
        ));
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("timeout socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn artifact_client_rejects_invalid_lengths_before_connecting() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bca-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("bounds.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_millis(50));
        for length in [
            0,
            bcode_session_models::MAX_SESSION_ARTIFACT_RANGE_BYTES + 1,
            u32::MAX,
        ] {
            let error = client
                .session_artifact_range(
                    SessionId::new(),
                    "private-artifact".into(),
                    "private-reference".into(),
                    0,
                    length,
                )
                .await
                .unwrap_err();
            assert!(matches!(error, ClientError::Protocol(ref message)
                if message == &format!("artifact range length must be between 1 and {} bytes", bcode_session_models::MAX_SESSION_ARTIFACT_RANGE_BYTES)));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        drop(listener);
        std::fs::remove_dir_all(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn artifact_client_validates_binary_and_eof_ranges_over_ipc() {
        for (offset, bytes, valid) in [
            (0, vec![], false),
            (0, vec![0, 255], true),
            (2, vec![], true),
            (3, vec![], false),
            (u64::MAX, vec![], false),
        ] {
            let expected_bytes = bytes.clone();
            let socket_dir =
                std::path::PathBuf::from(format!("/tmp/bca-{}", SessionOpenOperationId::new()));
            crate::ipc_test_support::create_socket_directory(&socket_dir)
                .expect("socket directory");
            let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("range.sock"));
            let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
            let server = tokio::spawn(async move {
                let mut stream = listener.accept().await.expect("accept client");
                let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: matching_daemon_status(),
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response)
                        .expect("hello envelope"),
                )
                .await
                .expect("send hello");
                let request = bcode_ipc::recv_envelope(&mut stream)
                    .await
                    .expect("range request");
                let response =
                    bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::SessionArtifactRange {
                        range: super::SessionArtifactRange {
                            artifact_id: "artifact".to_owned(),
                            reference_key: "reference".to_owned(),
                            content_type: None,
                            offset,
                            total_bytes: 2,
                            reference_bytes: Some(2),
                            reference_revision: 1,
                            finalized: true,
                            finalized_event_seq: Some(1),
                            availability: None,
                            complete: Some(true),
                            checksum_sha256: None,
                            bytes,
                        },
                    });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(request.request_id, &response)
                        .expect("range envelope"),
                )
                .await
                .expect("send range");
            });
            let client = BcodeClient::new(endpoint);
            let result = client
                .session_artifact_range(
                    SessionId::new(),
                    "artifact".to_owned(),
                    "reference".to_owned(),
                    offset,
                    2,
                )
                .await;
            if valid {
                let range = result.expect("valid range");
                assert_eq!(range.bytes, expected_bytes);
                assert_eq!(range.offset, offset);
                assert_eq!(range.next_offset(), 2);
                assert!(range.is_eof());
                assert_eq!(range.finalized_event_seq, Some(1));
            } else {
                assert!(matches!(result, Err(ClientError::Protocol(_))));
            }
            server.await.expect("server task");
            std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconnect_rejects_replacement_executable_before_restoring_session() {
        let directory = std::path::PathBuf::from(format!("/tmp/bcp-{}", SessionId::new()));
        crate::ipc_test_support::create_socket_directory(&directory).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("pin.sock"));
        let listener = crate::ipc_test_support::SocketListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            for replacement in [false, true] {
                let mut stream = listener.accept().await.unwrap();
                let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                let mut daemon = matching_daemon_status();
                if replacement {
                    daemon.executable_digest = Some("replacement".into());
                }
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion::current(),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon,
                });
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
                if replacement {
                    assert!(bcode_ipc::recv_envelope(&mut stream).await.is_err());
                }
            }
        });
        let client = BcodeClient::new(endpoint);
        let mut connection = client.connect("pin-test").await.unwrap();
        assert!(matches!(
            connection.reconnect_and_restore().await,
            Err(ClientError::IncompatibleDaemon { .. })
        ));
        drop(connection);
        server.await.unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workflow_watcher_requests_resync_after_quiet_reconnect() {
        let socket_dir = std::path::PathBuf::from(format!("/tmp/bcw-{}", SessionId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("watch.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let daemon = matching_daemon_status();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            for sequence in [10, 0] {
                let mut stream = listener.accept().await.expect("connection");
                let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: daemon.clone(),
                });
                let envelope = bcode_ipc::response_envelope(hello.request_id, &response)
                    .expect("hello response");
                bcode_ipc::send_envelope(&mut stream, &envelope)
                    .await
                    .expect("send hello");
                let request = bcode_ipc::recv_envelope(&mut stream)
                    .await
                    .expect("subscription");
                let response = bcode_ipc::response_envelope(
                    request.request_id,
                    &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::WorkflowRunsSubscribed {
                        after_sequence: sequence,
                    }),
                )
                .expect("response");
                bcode_ipc::send_envelope(&mut stream, &response)
                    .await
                    .expect("subscribe");
                if sequence == 0 {
                    stopped.await.expect("client observed resync");
                    break;
                }
            }
        });
        let client = BcodeClient::new(endpoint);
        let mut watcher = client.watch_workflow_runs().await.expect("watcher");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), watcher.next_event())
                .await
                .expect("deadline")
                .expect("reconnect"),
            super::WorkflowRunWatchEvent::ResyncRequired
        ));
        assert_eq!(watcher.sequence.last_observed(), Some(0));
        stop.send(()).expect("stop");
        server.await.expect("server");
        std::fs::remove_dir_all(socket_dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_recovers_retained_operation_after_transport_interruption() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcr-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("reconnect.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let session_id = SessionId::new();
        let operation_id = SessionOpenOperationId::new();
        let snapshot = |revision, terminal| SessionOpenOperationSnapshot {
            operation_id,
            revision,
            session_id,
            source_writer_epoch: Some(3),
            target_writer_epoch: 4,
            progress: SessionMigrationProgress {
                stage: if terminal {
                    SessionMigrationStage::Complete
                } else {
                    SessionMigrationStage::CopyingBackup
                },
                completed_units: Some(revision),
                total_units: Some(2),
                unit: Some(bcode_session_models::SessionMigrationProgressUnit::Files),
                message: "migration".to_owned(),
            },
            outcome: terminal.then_some(SessionOpenTerminalOutcome::Ready),
            backup_path: None,
        };
        let initial = snapshot(1, false);
        let terminal = snapshot(2, true);
        let server_terminal = terminal.clone();
        let daemon = matching_daemon_status();
        let server = tokio::spawn(async move {
            for (connection_index, prepared) in [initial, server_terminal].into_iter().enumerate() {
                let mut stream = listener.accept().await.expect("accept client");
                let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
                let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                    protocol_version: bcode_ipc::ProtocolVersion(
                        bcode_ipc::CURRENT_PROTOCOL_VERSION,
                    ),
                    client_id: bcode_session_models::ClientId::new(),
                    daemon: daemon.clone(),
                });
                let envelope = bcode_ipc::response_envelope(hello.request_id, &response)
                    .expect("hello response");
                bcode_ipc::send_envelope(&mut stream, &envelope)
                    .await
                    .expect("send hello");

                let request = bcode_ipc::recv_envelope(&mut stream)
                    .await
                    .expect("preparation request");
                let response =
                    bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::SessionOpenPrepared {
                        snapshot: prepared,
                    });
                let envelope = bcode_ipc::response_envelope(request.request_id, &response)
                    .expect("preparation response");
                bcode_ipc::send_envelope(&mut stream, &envelope)
                    .await
                    .expect("send preparation");
                if connection_index == 0 {
                    let _wait = bcode_ipc::recv_envelope(&mut stream)
                        .await
                        .expect("wait request before disconnect");
                }
            }
        });
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_secs(1));
        let mut connection = client.connect("reconnect-test").await.expect("connect");
        let mut revisions = Vec::new();

        let recovered = connection
            .prepare_session_open_until_terminal(session_id, |snapshot| {
                revisions.push(snapshot.revision);
            })
            .await
            .expect("recover preparation");

        assert_eq!(recovered, terminal);
        assert_eq!(revisions, vec![1, 2]);
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_progress_receiver_stops_client_observation_cleanly() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcd-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("drop.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let session_id = SessionId::new();
        let snapshot = SessionOpenOperationSnapshot {
            operation_id: SessionOpenOperationId::new(),
            revision: 1,
            session_id,
            source_writer_epoch: Some(3),
            target_writer_epoch: 4,
            progress: SessionMigrationProgress {
                stage: SessionMigrationStage::CopyingBackup,
                completed_units: Some(1),
                total_units: Some(2),
                unit: Some(bcode_session_models::SessionMigrationProgressUnit::Files),
                message: "migration".to_owned(),
            },
            outcome: None,
            backup_path: None,
        };
        let daemon = matching_daemon_status();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");
            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("prepare request");
            let response =
                bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::SessionOpenPrepared {
                    snapshot,
                });
            let envelope = bcode_ipc::response_envelope(request.request_id, &response)
                .expect("prepare response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send prepare");
            let first = tokio::time::timeout(
                Duration::from_millis(250),
                bcode_ipc::recv_envelope(&mut stream),
            )
            .await;
            if first.as_ref().is_ok_and(Result::is_ok) {
                tokio::time::timeout(
                    Duration::from_millis(250),
                    bcode_ipc::recv_envelope(&mut stream),
                )
                .await
            } else {
                first
            }
        });
        let client = BcodeClient::new(endpoint).with_request_timeout(Duration::from_secs(1));
        let mut observer = client.observe_session_open(session_id);
        let first = observer.receiver.recv().await.expect("initial progress");
        assert_eq!(first.revision, 1);
        drop(observer.receiver);
        assert!(observer.task.await.expect("observer task").is_ok());
        let next_request = server.await.expect("server task");
        assert!(
            next_request.is_ok_and(|request| request.is_err()),
            "observer sent another wait request after receiver drop"
        );
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn application_request_is_not_replayed_after_response_eof() {
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcd-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("single-send.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let daemon = matching_daemon_status();
        let session_id = SessionId::new();
        let input = bcode_tool::ToolInvocationInput {
            invocation_id: "call".into(),
            input_id: "input".into(),
            producer_id: "plugin".into(),
            schema: "plugin.input".into(),
            schema_version: 1,
            payload: serde_json::json!({"opaque": "λ"}),
        };
        let expected_input = input.clone();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");
            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("application request");
            assert!(matches!(
                bcode_ipc::decode_request(&request.payload).expect("decode request"),
                bcode_ipc::Request::InvocationInput { session_id: actual, input }
                    if actual == session_id && input == expected_input
            ));
            drop(stream);
            assert!(
                tokio::time::timeout(Duration::from_millis(250), listener.accept())
                    .await
                    .is_err(),
                "uncertain input must not be replayed on a second connection"
            );
        });

        let client = BcodeClient::new(endpoint)
            .with_daemon_availability(super::DaemonAvailability::AutoStart)
            .with_request_timeout(Duration::from_secs(1));
        let error = client
            .send_invocation_input(session_id, input)
            .await
            .expect_err("response EOF must fail");
        assert!(matches!(error, ClientError::Codec(_)));
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[test]
    fn only_ready_terminal_outcome_allows_writable_attach() {
        let session_id = SessionId::new();
        let snapshot = |outcome| SessionOpenOperationSnapshot {
            operation_id: SessionOpenOperationId::new(),
            revision: 1,
            session_id,
            source_writer_epoch: Some(3),
            target_writer_epoch: 4,
            progress: SessionMigrationProgress {
                stage: SessionMigrationStage::Failed,
                completed_units: None,
                total_units: None,
                unit: None,
                message: "Classifying session".to_owned(),
            },
            outcome: Some(outcome),
            backup_path: Some("/tmp/backup".into()),
        };

        assert!(
            session_open_attach_readiness(&snapshot(SessionOpenTerminalOutcome::Ready)).is_ok()
        );
        for (outcome, expected_code) in [
            (
                SessionOpenTerminalOutcome::DegradedReadOnly {
                    issue_count: 1,
                    reason: None,
                },
                "session_degraded_read_only",
            ),
            (
                SessionOpenTerminalOutcome::WriterIncompatible {
                    actual: Some(5),
                    expected: 4,
                },
                "session_writer_incompatible",
            ),
            (
                SessionOpenTerminalOutcome::RepairRequired {
                    reason: "damaged tail".to_owned(),
                },
                "session_repair_required",
            ),
            (
                SessionOpenTerminalOutcome::Failed {
                    kind: bcode_session_models::SessionOpenFailureKind::BackupFailed,
                    message: "backup failed".to_owned(),
                    backup_path: Some("/tmp/failed-backup".into()),
                },
                "session_migration_backup_failed",
            ),
        ] {
            assert!(matches!(
                session_open_attach_readiness(&snapshot(outcome)),
                Err(ClientError::Server { code, .. }) if code == expected_code
            ));
        }
    }

    #[test]
    fn terminal_session_open_error_preserves_recovery_context() {
        let session_id = SessionId::new();
        let message = terminal_session_open_error_message(
            session_id,
            "Verifying retained backup",
            "hash mismatch",
            Some(std::path::Path::new("/tmp/session-backup")),
        );

        assert!(message.contains("Verifying retained backup"));
        assert!(message.contains("hash mismatch"));
        assert!(message.contains("/tmp/session-backup"));
        assert!(message.contains(&format!("bcode session diagnose {session_id}")));
    }

    #[test]
    fn caller_paths_are_absolute_and_relative_paths_use_the_caller_cwd() {
        let caller_cwd = Path::new("/tmp/bcode-client-cwd");

        assert_eq!(
            resolve_path_from(None, caller_cwd),
            caller_cwd.to_path_buf()
        );
        assert_eq!(
            resolve_path_from(Some("nested".into()), caller_cwd),
            caller_cwd.join("nested")
        );
        assert_eq!(
            resolve_path_from(Some("/tmp/explicit".into()), caller_cwd),
            Path::new("/tmp/explicit")
        );
    }

    #[test]
    fn default_endpoint_honors_process_config_override() {
        let guard = bcode_config::push_process_config_overrides(
            bcode_config::ConfigLoadOverrides::from_env_with_cli(
                None,
                Some("[client]\nrequest_timeout_secs = 23\n".to_owned()),
            ),
        );

        let client = BcodeClient::default_endpoint();

        assert_eq!(client.request_timeout(), Duration::from_secs(23));
        drop(guard);
    }

    #[test]
    fn bounded_long_poll_timeouts_use_server_bound_plus_transport_grace() {
        let client =
            BcodeClient::default_endpoint().with_request_timeout(Duration::from_millis(10));
        let response_timeout = client
            .request_timeout()
            .max(Duration::from_secs(30).saturating_add(super::LONG_POLL_TRANSPORT_GRACE));

        assert_eq!(response_timeout, Duration::from_secs(35));
        assert!(super::validate_session_search_backfill_wait_timeout(1).is_ok());
        assert!(super::validate_session_search_backfill_wait_timeout(30_000).is_ok());
        assert!(matches!(
            super::validate_session_search_backfill_wait_timeout(30_001),
            Err(ClientError::Protocol(_))
        ));
        assert!(super::validate_session_bulk_migration_wait_timeout(1).is_ok());
        assert!(super::validate_session_bulk_migration_wait_timeout(30_000).is_ok());
        assert!(matches!(
            super::validate_session_bulk_migration_wait_timeout(30_001),
            Err(ClientError::Protocol(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backfill_wait_longer_than_default_request_timeout_receives_quiet_response() {
        use bcode_session_search::{
            SessionSearchBackfillOperationState, SessionSearchBackfillOperationStatus,
        };
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcl-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("long-poll.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let operation_id = "quiet-backfill".to_owned();
        let expected_operation_id = operation_id.clone();
        let daemon = matching_daemon_status();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");

            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("wait request");
            assert!(matches!(
                bcode_ipc::decode_request(&request.payload).expect("decode wait request"),
                bcode_ipc::Request::SessionSearchBackfillWait {
                    operation_id,
                    after_revision: 1,
                    timeout_ms: 80,
                } if operation_id == expected_operation_id
            ));
            tokio::time::sleep(Duration::from_millis(40)).await;
            let response = bcode_ipc::Response::Ok(
                bcode_ipc::ResponsePayload::SessionSearchBackfillOperation {
                    status: SessionSearchBackfillOperationStatus {
                        operation_id: expected_operation_id,
                        provider_id: "bcode.test-search".to_owned(),
                        revision: 1,
                        state: SessionSearchBackfillOperationState::Running,
                        response: None,
                        complete_progress: None,
                        complete_response: None,
                        error: None,
                    },
                },
            );
            let envelope =
                bcode_ipc::response_envelope(request.request_id, &response).expect("wait response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send wait response");
        });
        let client = BcodeClient::new(endpoint)
            .with_daemon_availability(super::DaemonAvailability::RequireRunning)
            .with_request_timeout(Duration::from_millis(10));

        let status = client
            .session_search_backfill_wait(operation_id, 1, 80)
            .await
            .expect("long poll must outlive generic request timeout");

        assert_eq!(status.revision, 1);
        assert_eq!(status.state, SessionSearchBackfillOperationState::Running);
        server.await.expect("server task");
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[tokio::test(start_paused = true)]
    async fn startup_budget_includes_waiting_for_another_callers_gate() {
        let client = BcodeClient::default_endpoint().with_startup_timeout(Duration::from_secs(3));
        let gate = client.startup_gate.lock().await;
        let acquisition = client.ensure_daemon_available();
        tokio::pin!(acquisition);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(acquisition.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(matches!(
            acquisition.await,
            Err(super::ClientError::DaemonStartupTimeout { timeout })
                if timeout == Duration::from_secs(3)
        ));
        drop(gate);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_startup_gate_wait_does_not_take_ownership_from_its_holder() {
        let client = BcodeClient::default_endpoint();
        let gate = client.startup_gate.lock().await;
        let mut acquisition = Box::pin(client.ensure_daemon_available());
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(acquisition.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(acquisition);
        assert!(client.startup_gate.try_lock().is_err());
        drop(gate);
        assert!(client.startup_gate.try_lock().is_ok());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn bulk_migration_wait_longer_than_default_request_timeout_receives_quiet_response() {
        // Keep a task runnable so paused time cannot auto-advance to the Hello
        // deadline while the real socket waits for readiness. Only this test
        // advances time, after the server has received the long-poll request.
        let clock_guard = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        let (poll_received, poll_ready) = tokio::sync::oneshot::channel();
        let (respond, response_allowed) = tokio::sync::oneshot::channel();
        let socket_dir =
            std::path::PathBuf::from(format!("/tmp/bcmw-{}", SessionOpenOperationId::new()));
        crate::ipc_test_support::create_socket_directory(&socket_dir).expect("socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.join("migration-wait.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let operation_id = "quiet-migration".to_owned();
        let expected_operation_id = operation_id.clone();
        let daemon = matching_daemon_status();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");

            let request = bcode_ipc::recv_envelope(&mut stream)
                .await
                .expect("wait request");
            assert!(matches!(
                bcode_ipc::decode_request(&request.payload).expect("decode wait request"),
                bcode_ipc::Request::SessionBulkMigrationWait {
                    operation_id,
                    after_revision: 2,
                    timeout_ms: 80,
                } if operation_id == expected_operation_id
            ));
            poll_received
                .send(tokio::time::Instant::now())
                .expect("signal poll phase");
            response_allowed.await.expect("allow quiet response");
            let response = bcode_ipc::Response::Ok(
                bcode_ipc::ResponsePayload::SessionBulkMigrationOperation {
                    status: bcode_ipc::SessionBulkMigrationOperationStatus {
                        operation_id: expected_operation_id,
                        revision: 2,
                        state: bcode_ipc::SessionBulkMigrationState::Running,
                        mode: bcode_ipc::SessionBulkMigrationMode::Inventory,
                        selected: 0,
                        visited: 0,
                        migrated: 0,
                        blocked: 0,
                        failed: 0,
                        current_session_id: None,
                        outcomes: Vec::new(),
                    },
                },
            );
            let envelope =
                bcode_ipc::response_envelope(request.request_id, &response).expect("wait response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send wait response");
        });
        let client = BcodeClient::new(endpoint)
            .with_daemon_availability(super::DaemonAvailability::RequireRunning)
            .with_request_timeout(Duration::from_millis(10));

        let poll = client.wait_session_bulk_migration(operation_id, 2, 80);
        tokio::pin!(poll);
        let poll_started = tokio::select! {
            ready = poll_ready => ready.expect("Hello completed and poll received"),
            result = &mut poll => panic!("wait completed before quiet poll phase: {result:?}"),
        };
        tokio::time::advance(Duration::from_millis(40)).await;
        assert!(poll_started.elapsed() > Duration::from_millis(10));
        // Poll explicitly after advancing time: a generic 10ms timeout must
        // fail here before the server is permitted to make its response ready.
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(poll.as_mut(), cx).is_pending(),
                "poll must remain pending beyond 10ms"
            );
            std::task::Poll::Ready(())
        })
        .await;
        respond.send(()).expect("release quiet response");
        let status = poll
            .await
            .expect("long poll must outlive generic request timeout");

        assert_eq!(status.revision, 2);
        assert_eq!(status.state, bcode_ipc::SessionBulkMigrationState::Running);
        server.await.expect("server task");
        clock_guard.abort();
        let _ = clock_guard.await;
        std::fs::remove_dir_all(socket_dir).expect("socket cleanup");
    }

    #[test]
    fn request_timeout_can_be_overridden() {
        let client = BcodeClient::default_endpoint().with_request_timeout(Duration::from_secs(17));

        assert_eq!(client.request_timeout(), Duration::from_secs(17));
    }
}

impl bcode_session_models::application::RuntimeWorkApplication for BcodeClient {
    async fn runtime_work_page(
        &self,
        request: bcode_session_models::RuntimeWorkPageRequest,
    ) -> Result<
        bcode_session_models::RuntimeWorkPage,
        bcode_session_models::SessionApplicationFailure,
    > {
        match self
            .send_request(Request::RuntimeWorkPage { request })
            .await
            .map_err(session_application_failure)?
        {
            ResponsePayload::RuntimeWorkPage { page } => Ok(page),
            _ => Err(session_application_failure(ClientError::UnexpectedResponse)),
        }
    }

    async fn list_runtime_work(
        &self,
        session_id: SessionId,
    ) -> Result<
        Vec<bcode_session_models::RuntimeWorkSnapshot>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::list_runtime_work(self, session_id)
            .await
            .map_err(session_application_failure)
    }
    async fn runtime_work_history(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<
        Vec<bcode_session_models::SessionEvent>,
        bcode_session_models::SessionApplicationFailure,
    > {
        Self::runtime_work_history(self, session_id, limit)
            .await
            .map_err(session_application_failure)
    }
    async fn cancel_runtime_work(
        &self,
        session_id: SessionId,
        work_id: bcode_session_models::WorkId,
    ) -> Result<bool, bcode_session_models::SessionApplicationFailure> {
        Self::cancel_runtime_work(self, session_id, work_id)
            .await
            .map_err(session_application_failure)
    }
}

impl BcodeClient {
    /// Spawn through the canonical application operation, retaining partial receipts.
    /// # Errors
    /// Returns transport failure without claiming the remote operation had no effects.
    pub async fn spawn_session(
        &self,
        request: bcode_session_models::SessionSpawnRequest,
    ) -> Result<bcode_session_models::SessionSpawnResult, ClientError> {
        match self.send_request(Request::SpawnSession { request }).await? {
            ResponsePayload::SessionSpawned { result } => Ok(result),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }
}

impl bcode_agent_profile::application::AgentApplication for BcodeClient {
    async fn list_agents(
        &self,
    ) -> Result<
        Vec<bcode_agent_profile::AgentInfo>,
        bcode_agent_profile::application::AgentApplicationFailure,
    > {
        Self::list_agents(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_agent_profile::application::AgentApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn agent_policy_status(
        &self,
    ) -> Result<
        bcode_agent_profile::PolicyStatusResponse,
        bcode_agent_profile::application::AgentApplicationFailure,
    > {
        Self::agent_policy_status(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_agent_profile::application::AgentApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
}

impl bcode_skill_models::application::SkillApplication for BcodeClient {
    async fn list_skills(
        &self,
    ) -> Result<
        bcode_skill_models::SkillList,
        bcode_skill_models::application::SkillApplicationFailure,
    > {
        Self::list_skills(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_skill_models::application::SkillApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn describe_skill(
        &self,
        skill_id: bcode_skill_models::SkillId,
    ) -> Result<
        bcode_skill_models::SkillManifest,
        bcode_skill_models::application::SkillApplicationFailure,
    > {
        Self::describe_skill(self, skill_id).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_skill_models::application::SkillApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
}

impl bcode_model_catalog::application::ModelApplication for BcodeClient {
    async fn list_models(
        &self,
        provider_plugin_id: Option<String>,
    ) -> Result<
        bcode_model_catalog::application::ApplicationModelList,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        match self
            .send_request(Request::SessionModelList { provider_plugin_id })
            .await
        {
            Ok(ResponsePayload::SessionModelList {
                provider_plugin_id,
                models,
            }) => Ok(bcode_model_catalog::application::ApplicationModelList {
                provider_plugin_id,
                models,
            }),
            Ok(_) => Err(ClientError::UnexpectedResponse),
            Err(error) => Err(error),
        }
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_model_catalog::application::ModelApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn session_model_list(
        &self,
        session_id: bcode_session_models::SessionId,
        provider_plugin_id: Option<String>,
    ) -> Result<
        bcode_model_catalog::application::ApplicationModelList,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        match self
            .send_request(Request::SessionModelListForSession {
                session_id,
                provider_plugin_id,
            })
            .await
        {
            Ok(ResponsePayload::SessionModelList {
                provider_plugin_id,
                models,
            }) => Ok(bcode_model_catalog::application::ApplicationModelList {
                provider_plugin_id,
                models,
            }),
            Ok(_) => Err(ClientError::UnexpectedResponse),
            Err(error) => Err(error),
        }
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_model_catalog::application::ModelApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn check_models(
        &self,
        request: bcode_model_catalog::application::ApplicationModelCheck,
    ) -> Result<
        bcode_model::ModelCheckReport,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        Self::check_models_with_id(
            self,
            request.check_id,
            request.session_id,
            request.provider_plugin_id,
            request.model_ids,
            request.timeout_seconds,
            request.allow_provider_requests,
        )
        .await
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_model_catalog::application::ModelApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn cancel_model_check(
        &self,
        check_id: String,
    ) -> Result<bool, bcode_model_catalog::application::ModelApplicationFailure> {
        Self::cancel_model_check(self, check_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_model_catalog::application::ModelApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn session_model_status(
        &self,
        session_id: bcode_session_models::SessionId,
    ) -> Result<
        bcode_model::SessionModelStatus,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        Self::session_model_status(self, session_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_model_catalog::application::ModelApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn default_model_status(
        &self,
    ) -> Result<
        bcode_model::SessionModelStatus,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        Self::default_model_status(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_model_catalog::application::ModelApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn model_catalog_snapshot(
        &self,
    ) -> Result<
        bcode_model_catalog_models::CatalogDocument,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        match self.send_request(Request::ModelCatalogSnapshot).await {
            Ok(ResponsePayload::ModelCatalogSnapshot { catalog }) => Ok(*catalog),
            Ok(_) => Err(model_application_failure(ClientError::UnexpectedResponse)),
            Err(error) => Err(model_application_failure(error)),
        }
    }
    async fn refresh_model_catalog(
        &self,
    ) -> Result<
        bcode_model_catalog_models::ModelCatalogDiagnostics,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        match self.send_request(Request::RefreshModelCatalog).await {
            Ok(ResponsePayload::ModelCatalogDiagnostics { diagnostics }) => Ok(diagnostics),
            Ok(_) => Err(model_application_failure(ClientError::UnexpectedResponse)),
            Err(error) => Err(model_application_failure(error)),
        }
    }
    async fn model_catalog_diagnostics(
        &self,
    ) -> Result<
        bcode_model_catalog_models::ModelCatalogDiagnostics,
        bcode_model_catalog::application::ModelApplicationFailure,
    > {
        Self::model_catalog_diagnostics(self)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_model_catalog::application::ModelApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl bcode_plugin_sdk::application::PluginApplication for BcodeClient {
    async fn list_plugin_services(
        &self,
    ) -> Result<
        Vec<bcode_plugin_sdk::application::PluginServiceSummary>,
        bcode_plugin_sdk::application::PluginApplicationFailure,
    > {
        Self::plugin_services(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_plugin_sdk::application::PluginApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn list_plugin_contributions(
        &self,
    ) -> Result<
        bcode_plugin_sdk::PluginContributions,
        bcode_plugin_sdk::application::PluginApplicationFailure,
    > {
        Self::plugin_contributions(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_plugin_sdk::application::PluginApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn invoke_plugin_service(
        &self,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<
        bcode_plugin_sdk::application::PluginServiceResponse,
        bcode_plugin_sdk::application::PluginApplicationFailure,
    > {
        Self::invoke_plugin_service(self, plugin_id, interface_id, operation, payload)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_plugin_sdk::application::PluginApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn call_plugin_service(
        &self,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<
        bcode_plugin_sdk::application::PluginServiceResponse,
        bcode_plugin_sdk::application::PluginApplicationFailure,
    > {
        Self::call_plugin_service(self, interface_id, operation, payload)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_plugin_sdk::application::PluginApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn invoke_plugin_service_contextual(
        &self,
        context: bcode_plugin_sdk::application::PluginServiceContext,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<
        bcode_plugin_sdk::application::PluginServiceResponse,
        bcode_plugin_sdk::application::PluginApplicationFailure,
    > {
        Self::invoke_plugin_service_contextual(
            self,
            context,
            plugin_id,
            interface_id,
            operation,
            payload,
        )
        .await
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_plugin_sdk::application::PluginApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn cancel_plugin_service_invocation(
        &self,
        invocation_id: String,
    ) -> Result<bool, bcode_plugin_sdk::application::PluginApplicationFailure> {
        Self::cancel_plugin_service_invocation(self, invocation_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_plugin_sdk::application::PluginApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn publish_plugin_event(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Result<usize, bcode_plugin_sdk::application::PluginApplicationFailure> {
        Self::publish_plugin_event(self, topic, payload)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_plugin_sdk::application::PluginApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn send_plugin_invocation_input(
        &self,
        session_id: SessionId,
        input: bcode_tool::ToolInvocationInput,
    ) -> Result<(), bcode_plugin_sdk::application::PluginApplicationFailure> {
        Self::send_invocation_input(self, session_id, input)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_plugin_sdk::application::PluginApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

/// Renderer-neutral controller consumer retaining one authenticated connection.
///
/// Connection loss is surfaced; operations are never automatically replayed or rebound
/// to a new caller. Dropping releases ephemeral ownership and durable consumer attachment,
/// never the durable interaction's session-owned execution lifetime.
pub struct InteractionControllerConsumer {
    connection: tokio::sync::Mutex<ClientConnection>,
}

impl BcodeClient {
    /// Connect an explicitly opted-in semantic consumer without claiming renderer adapters.
    /// # Errors
    /// Returns verified connection or runtime-context failure.
    pub async fn interaction_controller_consumer(
        &self,
    ) -> Result<InteractionControllerConsumer, ClientError> {
        let client = self
            .clone()
            .with_interaction_controller_versions(std::collections::BTreeSet::from([1]));
        Ok(InteractionControllerConsumer {
            connection: tokio::sync::Mutex::new(client.connect("bcode-semantic-controller").await?),
        })
    }
}

impl InteractionControllerConsumer {
    /// Discover bounded canonical durable views without inferring producer bindings.
    ///
    /// # Errors
    /// Rejects malformed session identities, invalid bounds, foreign or malformed results,
    /// stale generations and unavailable transport.
    pub async fn durable_controllers(
        &self,
        session_id: String,
        query: bcode_plugin_sdk::interaction_application::DurableInteractionQuery,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionPage,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        bcode_plugin_sdk::interaction_application::InteractionApplication::durable_controllers(
            self, session_id, query,
        )
        .await
    }

    /// Open one pending exchange on this retained caller connection.
    /// # Errors
    /// Returns normalized authorization, compatibility, lifecycle or transport failure.
    pub async fn open(
        &self,
        version: u32,
        exchange_id: &str,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.open_controller(version, exchange_id).await
    }
    /// Read current semantics without reconnecting or replaying history.
    /// # Errors
    /// Returns normalized ownership, lifecycle or transport failure.
    pub async fn snapshot(
        &self,
        exchange_id: &str,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.controller_snapshot(exchange_id).await
    }
    /// Apply typed input with server-owned revision fencing on the same connection.
    /// # Errors
    /// Returns normalized conflicting input, ownership, lifecycle or transport failure.
    pub async fn input(
        &self,
        input: bcode_plugin_sdk::interaction_application::InteractionControllerInput,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.controller_input(input).await
    }

    /// Open a commit-backed durable controller on this verified connection.
    ///
    /// # Errors
    /// Returns explicit unsupported, identity, authorization, bounds or transport failures.
    pub async fn open_durable(
        &self,
        version: u32,
        binding: bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionView,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.open_durable_controller(version, binding).await
    }

    /// Inspect a committed durable view, without reopening or replaying the tool.
    ///
    /// # Errors
    /// Returns explicit unsupported, identity, authorization, bounds or transport failures.
    pub async fn durable_view(
        &self,
        version: u32,
        binding: bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionView,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.durable_controller_view(version, binding).await
    }

    /// Send the original stable operation; retries never allocate replacement identities.
    ///
    /// # Errors
    /// Rejects malformed requests, mismatched receipts, conflicts and transport failure.
    pub async fn durable_input(
        &self,
        input: bcode_plugin_sdk::interaction_application::DurableInteractionInput,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionReceipt,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionApplication as _;
        self.durable_controller_input(input).await
    }
}

impl bcode_plugin_sdk::interaction_application::InteractionApplication
    for InteractionControllerConsumer
{
    async fn pending_exchanges(
        &self,
        session_id: SessionId,
    ) -> Result<
        Vec<bcode_session_models::PendingToolExchangeSummary>,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        match self
            .connection
            .lock()
            .await
            .send_request(Request::ListPendingToolExchanges)
            .await
            .map_err(interaction_application_failure)?
        {
            ResponsePayload::PendingToolExchangeList { exchanges } => Ok(exchanges
                .into_iter()
                .filter(|exchange| exchange.session_id == session_id)
                .collect()),
            _ => Err(
                bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable,
            ),
        }
    }
    async fn pending_permissions(
        &self,
        session_id: SessionId,
    ) -> Result<
        Vec<bcode_session_models::PermissionSummary>,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        match self
            .connection
            .lock()
            .await
            .send_request(Request::ListPermissions)
            .await
            .map_err(interaction_application_failure)?
        {
            ResponsePayload::PermissionList { permissions } => Ok(permissions
                .into_iter()
                .filter(|permission| permission.session_id == session_id)
                .collect()),
            _ => Err(
                bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable,
            ),
        }
    }
    async fn resolve_permission(
        &self,
        session_id: SessionId,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, bcode_plugin_sdk::interaction_application::InteractionControllerError> {
        use bcode_plugin_sdk::interaction_application::InteractionControllerError as Error;
        let mut connection = self.connection.lock().await;
        let ResponsePayload::PermissionList {
            permissions: pending,
        } = connection
            .send_request(Request::ListPermissions)
            .await
            .map_err(interaction_application_failure)?
        else {
            return Err(Error::Unavailable);
        };
        let Some(permission) = pending
            .iter()
            .find(|permission| permission.permission_id == permission_id)
        else {
            return Ok(false);
        };
        if permission.session_id != session_id {
            return Err(Error::Unauthorized);
        }
        match connection
            .send_request(Request::ResolvePermission {
                permission_id: permission_id.into(),
                approved,
                remember,
                remember_scope: None,
            })
            .await
            .map_err(interaction_application_failure)?
        {
            ResponsePayload::PermissionResolved { resolved } => Ok(resolved),
            _ => Err(Error::Unavailable),
        }
    }
    async fn open_controller(
        &self,
        version: u32,
        exchange_id: &str,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        controller_response(
            self.connection
                .lock()
                .await
                .send_request(Request::OpenInteractionController {
                    version,
                    exchange_id: exchange_id.into(),
                })
                .await,
        )
    }
    async fn controller_snapshot(
        &self,
        exchange_id: &str,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        controller_response(
            self.connection
                .lock()
                .await
                .send_request(Request::InteractionControllerSnapshot {
                    exchange_id: exchange_id.into(),
                })
                .await,
        )
    }
    async fn controller_input(
        &self,
        input: bcode_plugin_sdk::interaction_application::InteractionControllerInput,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        controller_response(
            self.connection
                .lock()
                .await
                .send_request(Request::InteractionControllerInput { input })
                .await,
        )
    }
    async fn durable_controllers(
        &self,
        session_id: String,
        query: bcode_plugin_sdk::interaction_application::DurableInteractionQuery,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionPage,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        use bcode_plugin_sdk::interaction_application::InteractionControllerError as Error;
        query.validate()?;
        let canonical_session: SessionId =
            session_id.parse().map_err(|_| Error::InvalidContract)?;
        if canonical_session.to_string() != session_id {
            return Err(Error::InvalidContract);
        }
        let response = self
            .connection
            .lock()
            .await
            .send_request(Request::DurableInteractionControllers {
                session_id: canonical_session,
                query: query.clone(),
            })
            .await;
        durable_page_response(response, &session_id, &query)
    }

    async fn open_durable_controller(
        &self,
        version: u32,
        binding: bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionView,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        validate_durable_open(version, &binding)?;
        let response = self
            .connection
            .lock()
            .await
            .send_request(Request::OpenDurableInteractionController {
                version,
                binding: binding.clone(),
            })
            .await;
        durable_view_response(response, &binding)
    }

    async fn durable_controller_view(
        &self,
        version: u32,
        binding: bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionView,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        validate_durable_open(version, &binding)?;
        let response = self
            .connection
            .lock()
            .await
            .send_request(Request::DurableInteractionControllerView {
                version,
                binding: binding.clone(),
            })
            .await;
        durable_view_response(response, &binding)
    }

    async fn durable_controller_input(
        &self,
        input: bcode_plugin_sdk::interaction_application::DurableInteractionInput,
    ) -> Result<
        bcode_plugin_sdk::interaction_application::DurableInteractionReceipt,
        bcode_plugin_sdk::interaction_application::InteractionControllerError,
    > {
        input.validate()?;
        let response = self
            .connection
            .lock()
            .await
            .send_request(Request::DurableInteractionControllerInput {
                input: input.clone(),
            })
            .await
            .map_err(interaction_application_failure)?;
        durable_receipt_response(response, &input)
    }

    async fn resolve_exchange(
        &self,
        exchange_id: &str,
        resolution: bcode_tool::ToolExchangeResolution,
    ) -> Result<bool, bcode_plugin_sdk::interaction_application::InteractionControllerError> {
        let resolution_json = serde_json::to_value(resolution).map_err(|_| {
            bcode_plugin_sdk::interaction_application::InteractionControllerError::InvalidContract
        })?;
        match self
            .connection
            .lock()
            .await
            .send_request(Request::ResolveToolExchange {
                exchange_id: exchange_id.into(),
                resolution_json,
            })
            .await
            .map_err(interaction_application_failure)?
        {
            ResponsePayload::ToolExchangeResolved { resolved } => Ok(resolved),
            _ => Err(
                bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable,
            ),
        }
    }
}

fn durable_receipt_response(
    response: ResponsePayload,
    input: &bcode_plugin_sdk::interaction_application::DurableInteractionInput,
) -> Result<
    bcode_plugin_sdk::interaction_application::DurableInteractionReceipt,
    bcode_plugin_sdk::interaction_application::InteractionControllerError,
> {
    use bcode_plugin_sdk::interaction_application::{
        DURABLE_INTERACTION_VERSION, InteractionControllerError as Error,
    };
    let ResponsePayload::DurableInteractionControllerReceipt { receipt } = response else {
        return Err(Error::Unavailable);
    };
    receipt.validate()?;
    if &receipt.input != input {
        return Err(Error::Conflict);
    }
    validate_durable_view(&receipt.view, &input.binding)?;
    if receipt.version != DURABLE_INTERACTION_VERSION {
        return Err(Error::InvalidContract);
    }
    Ok(receipt)
}

fn validate_durable_open(
    version: u32,
    binding: &bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
) -> Result<(), bcode_plugin_sdk::interaction_application::InteractionControllerError> {
    use bcode_plugin_sdk::interaction_application::{
        DURABLE_INTERACTION_VERSION, InteractionControllerError,
    };
    if version != DURABLE_INTERACTION_VERSION {
        return Err(InteractionControllerError::InvalidContract);
    }
    binding.validate()
}

fn durable_page_response(
    response: Result<ResponsePayload, ClientError>,
    session_id: &str,
    query: &bcode_plugin_sdk::interaction_application::DurableInteractionQuery,
) -> Result<
    bcode_plugin_sdk::interaction_application::DurableInteractionPage,
    bcode_plugin_sdk::interaction_application::InteractionControllerError,
> {
    let ResponsePayload::DurableInteractionControllers { page } =
        response.map_err(interaction_application_failure)?
    else {
        return Err(
            bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable,
        );
    };
    page.validate(session_id, query)?;
    Ok(page)
}

fn validate_durable_view(
    view: &bcode_plugin_sdk::interaction_application::DurableInteractionView,
    binding: &bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
) -> Result<(), bcode_plugin_sdk::interaction_application::InteractionControllerError> {
    use bcode_plugin_sdk::interaction_application::{
        DURABLE_INTERACTION_VERSION, INTERACTION_CONTROLLER_VERSION,
        InteractionControllerError as Error, validate_durable_size,
    };
    validate_durable_size(view)?;
    view.binding.validate()?;
    if &view.binding != binding {
        return Err(Error::Conflict);
    }
    if view.version != DURABLE_INTERACTION_VERSION
        || view.snapshot.version != INTERACTION_CONTROLLER_VERSION
        || view.snapshot.exchange_id != binding.exchange_id
        || view.snapshot.route != binding.capability.route
        || view.snapshot.schema_version != binding.exchange_schema_version
        || view.revision != view.snapshot.revision
    {
        return Err(Error::InvalidContract);
    }
    Ok(())
}

fn durable_view_response(
    response: Result<ResponsePayload, ClientError>,
    binding: &bcode_plugin_sdk::interaction_application::DurableInteractionBinding,
) -> Result<
    bcode_plugin_sdk::interaction_application::DurableInteractionView,
    bcode_plugin_sdk::interaction_application::InteractionControllerError,
> {
    let ResponsePayload::DurableInteractionControllerView { view } =
        response.map_err(interaction_application_failure)?
    else {
        return Err(
            bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable,
        );
    };
    validate_durable_view(&view, binding)?;
    Ok(view)
}
fn controller_response(
    response: Result<ResponsePayload, ClientError>,
) -> Result<
    bcode_plugin_sdk::interaction_application::InteractionControllerSnapshot,
    bcode_plugin_sdk::interaction_application::InteractionControllerError,
> {
    match response.map_err(interaction_application_failure)? {
        ResponsePayload::InteractionControllerSnapshot { snapshot } => Ok(snapshot),
        _ => {
            Err(bcode_plugin_sdk::interaction_application::InteractionControllerError::Unavailable)
        }
    }
}

fn interaction_application_failure(
    error: ClientError,
) -> bcode_plugin_sdk::interaction_application::InteractionControllerError {
    use bcode_plugin_sdk::interaction_application::InteractionControllerError as Error;
    match error {
        ClientError::Server { code, .. } => match code.as_str() {
            "interaction_controller_unsupported" => Error::Unsupported,
            "interaction_controller_invalid_contract" => Error::InvalidContract,
            "interaction_controller_conflict" => Error::Conflict,
            "interaction_controller_not_pending" => Error::NotPending,
            "interaction_controller_limit_exceeded" => Error::LimitExceeded,
            "interaction_controller_unauthorized" => Error::Unauthorized,
            _ => Error::Unavailable,
        },
        _ => Error::Unavailable,
    }
}

#[cfg(test)]
mod portable_application_adapter_tests {
    #[test]
    fn durable_discovery_responses_validate_scope_contract_and_budget_without_truncation() {
        use bcode_plugin_sdk::interaction_application::{
            DurableInteractionPage, DurableInteractionQuery, DurableInteractionView,
            InteractionControllerError as Error,
        };
        let query = DurableInteractionQuery {
            limit: 1,
            after_event_sequence: Some(2),
            expected_generation: Some(7),
        };
        let view: DurableInteractionView = serde_json::from_value(serde_json::json!({
            "version":1,"binding":{"session_id":"session","turn_id":"turn","invocation_id":"call",
                "request_sequence":1,"exchange_id":"exchange","tool_name":"tool","request_digest":"a".repeat(64),
                "exchange_schema_version":1,"capability":{"route":{"producer_id":"producer",
                    "exchange_schema":"request","min_schema_version":1,"max_schema_version":1,"interaction_kind":"kind"},
                    "checkpoint_schema":"checkpoint","checkpoint_version":1,"continuation_schema":"complete","continuation_version":1}},
            "revision":2,"snapshot":{"version":1,"exchange_id":"exchange","route":{"producer_id":"producer",
                "exchange_schema":"request","min_schema_version":1,"max_schema_version":1,"interaction_kind":"kind"},
                "schema_version":1,"revision":2,"snapshot":{},"output":{"type":"none"}}
        })).unwrap();
        let page = DurableInteractionPage {
            generation: 7,
            views: vec![view],
            next_after_event_sequence: Some(3),
        };
        let response = |page| Ok(super::ResponsePayload::DurableInteractionControllers { page });
        assert_eq!(
            super::durable_page_response(response(page.clone()), "session", &query),
            Ok(page.clone())
        );
        assert_eq!(
            super::durable_page_response(response(page.clone()), "foreign", &query),
            Err(Error::Unauthorized)
        );
        let mut malformed = page.clone();
        malformed.views[0].snapshot.exchange_id = "other".into();
        assert_eq!(
            super::durable_page_response(response(malformed), "session", &query),
            Err(Error::InvalidContract)
        );
        let mut over_budget = page.clone();
        over_budget.views.push(over_budget.views[0].clone());
        assert_eq!(
            super::durable_page_response(response(over_budget), "session", &query),
            Err(Error::LimitExceeded)
        );
        let mut stale = page;
        stale.generation += 1;
        assert_eq!(
            super::durable_page_response(response(stale), "session", &query),
            Err(Error::Conflict)
        );
        assert_eq!(
            super::durable_page_response(
                Ok(super::ResponsePayload::MessageSent),
                "session",
                &query
            ),
            Err(Error::Unavailable)
        );
    }

    #[test]
    fn durable_receipts_retain_terminal_retry_and_reject_identity_conflicts() {
        use bcode_plugin_sdk::interaction_application::{
            DurableInteractionInput, DurableInteractionReceipt, DurableInteractionView,
            InteractionControllerError,
        };
        let input: DurableInteractionInput = serde_json::from_value(serde_json::json!({
            "version":1,"binding":{"session_id":"session","turn_id":"turn","invocation_id":"call",
                "request_sequence":1,"exchange_id":"exchange","tool_name":"tool","request_digest":"a".repeat(64),
                "exchange_schema_version":1,"capability":{"route":{"producer_id":"producer",
                    "exchange_schema":"request","min_schema_version":1,"max_schema_version":1,"interaction_kind":"kind"},
                    "checkpoint_schema":"checkpoint","checkpoint_version":1,"continuation_schema":"complete","continuation_version":1}},
            "operation":{"operation_id":"stable","expected_revision":1},"input":{"type":"submit"}
        })).unwrap();
        let view: DurableInteractionView = serde_json::from_value(serde_json::json!({
            "version":1,"binding":input.binding,"revision":2,"snapshot":{"version":1,
                "exchange_id":"exchange","route":input.binding.capability.route,"schema_version":1,"revision":2,
                "snapshot":{},"output":{"type":"submitted","payload":{"status":"answered"}}}
        })).unwrap();
        let receipt: DurableInteractionReceipt = serde_json::from_value(serde_json::json!({
            "version":1,"input":input,"view":view
        }))
        .unwrap();
        let response = super::ResponsePayload::DurableInteractionControllerReceipt {
            receipt: receipt.clone(),
        };
        assert_eq!(
            super::durable_receipt_response(response.clone(), &input),
            Ok(receipt.clone())
        );
        assert_eq!(
            super::durable_receipt_response(response, &input),
            Ok(receipt.clone())
        );
        let mut conflicting = input.clone();
        conflicting.operation.expected_revision += 1;
        assert_eq!(
            super::durable_receipt_response(
                super::ResponsePayload::DurableInteractionControllerReceipt { receipt },
                &conflicting
            ),
            Err(InteractionControllerError::Conflict)
        );
        let mut wrong_view = view.clone();
        wrong_view.snapshot.revision += 1;
        assert_eq!(
            super::validate_durable_view(&wrong_view, &input.binding),
            Err(InteractionControllerError::InvalidContract)
        );
        let mut foreign = input.binding.clone();
        foreign.exchange_id = "other".into();
        assert_eq!(
            super::validate_durable_view(&view, &foreign),
            Err(InteractionControllerError::Conflict)
        );
        assert_eq!(
            super::validate_durable_open(2, &input.binding),
            Err(InteractionControllerError::InvalidContract)
        );
        assert_eq!(
            super::durable_view_response(
                Ok(super::ResponsePayload::InteractionControllerSnapshot {
                    snapshot: view.snapshot
                }),
                &input.binding
            ),
            Err(InteractionControllerError::Unavailable)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_target_propagates_to_every_connection_and_rechecks_executable() {
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "BCODE_TEST_EXPLICIT_TARGET_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // This fixture deliberately selects process-wide configuration. Run
            // alone so unrelated parallel client identity tests cannot observe it.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "portable_application_adapter_tests::explicit_target_propagates_to_every_connection_and_rechecks_executable", "--nocapture"])
                .env(CHILD, "1")
                .status().unwrap();
            assert!(status.success(), "isolated explicit-target fixture failed");
            return;
        }
        let directory = tempfile::Builder::new()
            .prefix("bct-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let executable = directory.path().join("bcode");
        std::fs::write(
            &executable,
            b"#!/bin/sh\nprintf 'external-consumer-test-artifact\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let digest = bcode_daemon_lifecycle::executable_sha256(&executable).unwrap();
        let config_directory = bcode_config::default_config_dir();
        let config = bcode_config::BcodeConfig::default();
        let location = bcode_config::resolve_state_location_set(
            &config.state,
            &bcode_config::StateLocationSelection {
                root: Some(directory.path().to_path_buf()),
                profile: None,
            },
        )
        .unwrap()
        .primary()
        .clone();
        let _state_guard = bcode_config::push_process_state_location(&location);
        let scope = bcode_config::runtime_scope_id(location.root(), &config_directory);
        let artifact = bcode_ipc::ArtifactId::parse("external-consumer-test-artifact").unwrap();
        let socket_directory = directory.path().join("ipc");
        crate::ipc_test_support::create_socket_directory(&socket_directory).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_directory.join("external.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let mut record = bcode_daemon_lifecycle::DaemonRecord::current_with_digest(
            &endpoint,
            directory.path().join("daemon.log"),
            Some(executable.clone()),
            Some(digest.clone()),
            "external-instance".into(),
        )
        .unwrap();
        record.storage_writer_epoch = Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH);
        record.artifact_id = Some(artifact.clone());
        record.namespace = bcode_ipc::daemon_namespace_for(&artifact);
        record.build_fingerprint = "selected-external-build".into();
        record.state_location_id = Some(scope.clone());
        bcode_daemon_lifecycle::write_record(directory.path(), &record).unwrap();
        let status = bcode_ipc::DaemonStatus {
            namespace: record.namespace.clone(),
            protocol_version: record.protocol_version,
            artifact_id: Some(artifact.clone()),
            build_fingerprint: record.build_fingerprint.clone(),
            executable_digest: Some(digest.clone()),
            storage_writer_epoch: record.storage_writer_epoch,
            state_location_id: Some(scope.clone()),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            pid: record.pid,
            instance_id: record.instance_id.clone(),
            started_at_unix_ms: record.started_at_unix_ms,
        };
        let server = tokio::spawn(assert_explicit_target_handshakes(
            listener, status, artifact, scope,
        ));
        let target = bcode_daemon_lifecycle::DaemonTarget::verify(
            executable.clone(),
            digest,
            location,
            config_directory,
        )
        .await
        .unwrap();
        let client =
            super::BcodeClient::for_daemon(target, &config, directory.path().to_path_buf())
                .unwrap()
                .with_daemon_availability(super::DaemonAvailability::AutoStart);
        client.ensure_daemon_available().await.unwrap(); // Never launches the consumer.
        drop(client.connect_once("external-observer").await.unwrap());
        drop(client.interaction_controller_consumer().await.unwrap());
        std::fs::write(&executable, b"substituted").unwrap();
        assert!(client.connect_once("changed-executable").await.is_err());
        server.await.unwrap();
    }

    #[cfg(unix)]
    async fn assert_explicit_target_handshakes(
        listener: bcode_ipc::LocalIpcListener,
        status: bcode_ipc::DaemonStatus,
        artifact: bcode_ipc::ArtifactId,
        scope: String,
    ) {
        // Target verification, ordinary consumer and retained controller.
        for index in 0..3 {
            let mut stream = listener.accept().await.unwrap();
            let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let request: bcode_ipc::Request = bcode_ipc::decode_request(&envelope.payload).unwrap();
            let bcode_ipc::Request::Hello {
                artifact_id,
                daemon_namespace,
                build_fingerprint,
                state_location_id,
                runtime_context,
                ..
            } = request
            else {
                panic!("expected hello");
            };
            assert_eq!(artifact_id, Some(artifact.clone()));
            assert_eq!(daemon_namespace, status.namespace);
            assert_eq!(build_fingerprint, status.build_fingerprint);
            assert_eq!(state_location_id.as_deref(), Some(scope.as_str()));
            if index > 0 {
                assert!(runtime_context.is_some());
            }
            if index == 2 {
                assert!(
                    runtime_context
                        .unwrap()
                        .interaction_controller_versions
                        .contains(&1)
                );
            }
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon: status.clone(),
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(envelope.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
        }
    }

    #[test]
    fn explicit_configuration_does_not_claim_process_launch_provenance() {
        let directory = std::env::current_dir().unwrap();
        let config = bcode_config::BcodeConfig::default();
        let context = super::configured_runtime_context(&config, directory.clone()).unwrap();
        assert_eq!(context.working_directory, Some(directory));
        assert!(context.effective_config_toml.is_some());
        assert!(context.config_launch.is_none());
        assert!(!context.effective_config_toml.unwrap().is_empty());
    }

    #[tokio::test]
    async fn relative_session_directories_use_canonical_failure_without_transport() {
        let client = super::BcodeClient::default_endpoint();
        let created = bcode_session_models::SessionApplication::create_session(
            &client,
            bcode_session_models::CreateSessionRequest {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("relative"),
            },
        )
        .await
        .unwrap_err();
        let changed = bcode_session_models::SessionApplication::change_session_working_directory(
            &client,
            bcode_session_models::SessionId::new(),
            std::path::PathBuf::from("relative"),
        )
        .await
        .unwrap_err();
        assert_eq!(created.code, "session_working_directory_must_be_absolute");
        assert_eq!(created, changed);
    }

    #[test]
    fn unknown_server_codes_are_preserved_and_transport_errors_are_secret_safe() {
        let failure = super::session_application_failure(super::ClientError::Server {
            code: "future_code".into(),
            message: "normalized future message".into(),
        });
        assert_eq!(failure.code, "future_code");
        assert_eq!(failure.message, "normalized future message");
        let failure = super::session_application_failure(super::ClientError::Protocol(
            "secret wire contents".into(),
        ));
        assert_eq!(failure.code, "session_transport_unavailable");
        assert!(!failure.message.contains("secret"));
    }
    #[test]
    fn interaction_failure_discriminants_survive_transport() {
        use bcode_plugin_sdk::interaction_application::InteractionControllerError as Error;
        for (code, expected) in [
            ("interaction_controller_unsupported", Error::Unsupported),
            (
                "interaction_controller_invalid_contract",
                Error::InvalidContract,
            ),
            ("interaction_controller_conflict", Error::Conflict),
            ("interaction_controller_not_pending", Error::NotPending),
            (
                "interaction_controller_limit_exceeded",
                Error::LimitExceeded,
            ),
            ("interaction_controller_unauthorized", Error::Unauthorized),
            ("future_controller_error", Error::Unavailable),
        ] {
            assert_eq!(
                super::interaction_application_failure(super::ClientError::Server {
                    code: code.into(),
                    message: "ignored presentation".into()
                }),
                expected
            );
        }
    }
    #[test]
    fn semantic_opt_in_preserves_resolved_context_and_configuration_failure() {
        let context = bcode_ipc::ClientRuntimeContext {
            selected_provider_plugin_id: Some("provider".into()),
            selected_model_id: Some("model".into()),
            effective_config_toml: Some(Box::new("selected configuration".into())),
            ..Default::default()
        };
        let mut client =
            super::BcodeClient::default_endpoint().with_runtime_context(Some(context.clone()));
        client.runtime_context_error = Some("configuration unavailable".into());
        let client =
            client.with_interaction_controller_versions(std::collections::BTreeSet::from([1]));
        let mut expected = context;
        expected.interaction_controller_versions.insert(1);
        assert_eq!(client.runtime_context, Some(expected));
        assert_eq!(
            client.runtime_context_error.as_deref(),
            Some("configuration unavailable")
        );
    }

    #[test]
    fn semantic_controller_opt_in_does_not_forge_renderer_adapters() {
        let client = super::BcodeClient::default_endpoint()
            .with_runtime_context(Some(bcode_ipc::ClientRuntimeContext::default()));
        assert!(
            client
                .runtime_context
                .as_ref()
                .unwrap()
                .interaction_controller_versions
                .is_empty()
        );
        let client =
            client.with_interaction_controller_versions(std::collections::BTreeSet::from([1, 99]));
        let context = client.runtime_context.as_ref().unwrap();
        assert_eq!(
            context.interaction_controller_versions,
            std::collections::BTreeSet::from([1, 99])
        );
        assert_eq!(
            context.interaction_adapters,
            [] as [bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability; 0]
        );
    }
    #[cfg(unix)]
    fn semantic_consumer_fixture_daemon() -> bcode_ipc::DaemonStatus {
        let (_, digest) = bcode_daemon_lifecycle::current_executable_identity().unwrap();
        bcode_ipc::DaemonStatus {
            namespace: bcode_ipc::daemon_namespace(),
            protocol_version: u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION),
            artifact_id: Some(bcode_ipc::ArtifactId::current()),
            build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.to_owned(),
            executable_digest: Some(digest),
            storage_writer_epoch: Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            state_location_id: Some(bcode_ipc::state_location_id()),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn semantic_consumer_retains_one_connection_and_surfaces_failure_without_reconnect() {
        use bcode_plugin_sdk::interaction_application::InteractionControllerError as Error;
        let directory = std::path::PathBuf::from(format!(
            "/tmp/bcc-{}",
            bcode_session_models::SessionId::new()
        ));
        crate::ipc_test_support::create_socket_directory(&directory).unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("consumer.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let daemon = semantic_consumer_fixture_daemon();
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let hello = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            let request: bcode_ipc::Request = bcode_ipc::decode_request(&hello.payload).unwrap();
            let bcode_ipc::Request::Hello {
                runtime_context: Some(context),
                ..
            } = request
            else {
                panic!("expected hello runtime context");
            };
            assert_eq!(
                context.interaction_controller_versions,
                std::collections::BTreeSet::from([1])
            );
            assert_eq!(
                context.interaction_adapters,
                [] as [bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability; 0]
            );
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(hello.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
            let mut last_id = hello.request_id;
            for expected in ["open", "snapshot"] {
                let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
                assert!(envelope.request_id > last_id);
                last_id = envelope.request_id;
                let request: bcode_ipc::Request =
                    bcode_ipc::decode_request(&envelope.payload).unwrap();
                assert!(matches!(
                    (expected, request),
                    ("open", bcode_ipc::Request::OpenInteractionController { .. })
                        | (
                            "snapshot",
                            bcode_ipc::Request::InteractionControllerSnapshot { .. }
                        )
                ));
                let response = bcode_ipc::Response::Err(bcode_ipc::ErrorResponse::new(
                    "interaction_controller_not_pending",
                    "no longer pending",
                ));
                bcode_ipc::send_envelope(
                    &mut stream,
                    &bcode_ipc::response_envelope(envelope.request_id, &response).unwrap(),
                )
                .await
                .unwrap();
            }
        });
        let consumer = super::BcodeClient::new(endpoint)
            .with_runtime_context(Some(bcode_ipc::ClientRuntimeContext::default()))
            .interaction_controller_consumer()
            .await
            .unwrap();
        assert_eq!(
            consumer.open(1, "one").await.unwrap_err(),
            Error::NotPending
        );
        assert_eq!(
            consumer.snapshot("one").await.unwrap_err(),
            Error::NotPending
        );
        server.await.unwrap();
        assert_eq!(
            consumer.snapshot("one").await.unwrap_err(),
            Error::Unavailable
        );
        drop(consumer);
        match std::fs::remove_file(directory.join("consumer.sock")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to remove fixture socket: {error}"),
        }
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn client_exposes_every_portable_domain_contract() {
        fn require<
            T: bcode_session_models::SessionApplication
                + bcode_session_models::application::RuntimeWorkApplication
                + bcode_agent_profile::application::AgentApplication
                + bcode_skill_models::application::SkillApplication
                + bcode_model_catalog::application::ModelApplication
                + bcode_plugin_sdk::application::PluginApplication
                + bcode_worktree_models::application::WorktreeApplication,
        >() {
        }
        fn require_controller<
            T: bcode_plugin_sdk::interaction_application::InteractionApplication,
        >() {
        }
        require::<super::BcodeClient>();
        require_controller::<super::InteractionControllerConsumer>();
    }
}

impl bcode_usage_models::application::UsageApplication for BcodeClient {
    async fn usage_report(
        &self,
        query: bcode_usage_models::UsageQuery,
    ) -> Result<
        bcode_usage_models::UsageReport,
        bcode_usage_models::application::UsageApplicationFailure,
    > {
        Self::usage_report(self, query).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_usage_models::application::UsageApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
}

impl bcode_worktree_models::application::WorktreeApplication for BcodeClient {
    async fn list_worktrees(
        &self,
        cwd: PathBuf,
    ) -> Result<
        bcode_worktree_models::WorktreeListResponse,
        bcode_worktree_models::application::WorktreeApplicationFailure,
    > {
        Self::list_worktrees(self, bcode_ipc::WorktreeListRequest { cwd: Some(cwd) })
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_worktree_models::application::WorktreeApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn remove_worktree(
        &self,
        cwd: PathBuf,
        path: PathBuf,
        force: bool,
    ) -> Result<
        bcode_worktree_models::WorktreeRemoveResponse,
        bcode_worktree_models::application::WorktreeApplicationFailure,
    > {
        Self::remove_worktree(
            self,
            bcode_ipc::WorktreeRemoveRequest {
                cwd: Some(cwd),
                path,
                force,
            },
        )
        .await
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_worktree_models::application::WorktreeApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn start_worktree_creation(
        &self,
        operation_id: String,
        request: bcode_worktree_models::WorktreeCreateRequest,
    ) -> Result<
        bcode_worktree_models::WorktreeCreateOperationStatus,
        bcode_worktree_models::application::WorktreeApplicationFailure,
    > {
        Self::start_worktree_create(self, operation_id, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_worktree_models::application::WorktreeApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn worktree_creation_status(
        &self,
        operation_id: String,
    ) -> Result<
        bcode_worktree_models::WorktreeCreateOperationStatus,
        bcode_worktree_models::application::WorktreeApplicationFailure,
    > {
        Self::worktree_create_status(self, operation_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_worktree_models::application::WorktreeApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn wait_worktree_creation(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<
        bcode_worktree_models::WorktreeCreateOperationStatus,
        bcode_worktree_models::application::WorktreeApplicationFailure,
    > {
        Self::wait_worktree_create(self, operation_id, after_revision, timeout_ms)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_worktree_models::application::WorktreeApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl bcode_session_search::application::SearchApplication for BcodeClient {
    async fn search_providers(
        &self,
    ) -> Result<
        bcode_session_search::ListSessionSearchProvidersResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_providers(self).await.map_err(|error| {
            let error = session_application_failure(error);
            bcode_session_search::application::SearchApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
    async fn explain_search(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
    ) -> Result<
        bcode_session_search::SessionSearchPlan,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_explain(self, request, policy, routes)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn search(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
        hydrate: bool,
    ) -> Result<
        bcode_session_search::application::ApplicationSearchResult,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search(self, request, policy, routes, hydrate)
            .await
            .map(|(response, hydrated_hits)| {
                bcode_session_search::application::ApplicationSearchResult {
                    response,
                    hydrated_hits,
                }
            })
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn purge_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<
        bcode_session_search::SessionSearchMaintenanceResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_purge(self, provider_id, confirmation)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn rebuild_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<
        bcode_session_search::SessionSearchMaintenanceResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_rebuild(self, provider_id, confirmation)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn start_complete_search_backfill(
        &self,
        request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    ) -> Result<
        bcode_session_search::StartSessionSearchBackfillResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_complete_backfill_start(self, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn start_search_backfill(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<
        bcode_session_search::StartSessionSearchBackfillResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_backfill_start(self, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn search_backfill_status(
        &self,
        operation_id: String,
    ) -> Result<
        bcode_session_search::SessionSearchBackfillOperationStatus,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_backfill_status(self, operation_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn wait_search_backfill(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<
        bcode_session_search::SessionSearchBackfillOperationStatus,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_backfill_wait(self, operation_id, after_revision, timeout_ms)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn cancel_search_backfill(
        &self,
        operation_id: String,
    ) -> Result<
        bcode_session_search::SessionSearchBackfillOperationStatus,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_backfill_cancel(self, operation_id)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
    async fn backfill_search(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<
        bcode_session_search::SessionSearchBackfillResponse,
        bcode_session_search::application::SearchApplicationFailure,
    > {
        Self::session_search_backfill(self, request)
            .await
            .map_err(|error| {
                let error = session_application_failure(error);
                bcode_session_search::application::SearchApplicationFailure {
                    code: error.code,
                    message: error.message,
                }
            })
    }
}

impl BcodeClient {
    async fn typed_import_service<T: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        operation: &str,
        request: T,
    ) -> Result<R, bcode_session_import::application::ImportApplicationFailure> {
        let payload = serde_json::to_vec(&request).map_err(|_| {
            bcode_session_import::application::ImportApplicationFailure {
                code: "import_invalid_request".into(),
                message: "import request could not be encoded".into(),
            }
        })?;
        let response = Self::call_plugin_service(
            self,
            bcode_session_import::SESSION_IMPORT_INTERFACE_ID.into(),
            operation.into(),
            payload,
        )
        .await
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_session_import::application::ImportApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })?;
        if let Some(error) = response.error {
            return Err(
                bcode_session_import::application::ImportApplicationFailure {
                    code: error.code,
                    message: error.message,
                },
            );
        }
        serde_json::from_slice(&response.payload).map_err(|_| {
            bcode_session_import::application::ImportApplicationFailure {
                code: "import_invalid_response".into(),
                message: "import source response is incompatible".into(),
            }
        })
    }
}
impl bcode_session_import::application::ImportApplication for BcodeClient {
    async fn import_sources(
        &self,
    ) -> Result<
        bcode_session_import::ListImportSourcesResponse,
        bcode_session_import::application::ImportApplicationFailure,
    > {
        self.typed_import_service(
            bcode_session_import::OP_LIST_IMPORT_SOURCES,
            serde_json::json!({}),
        )
        .await
    }
    async fn discover_importable_sessions(
        &self,
        request: bcode_session_import::DiscoverImportableSessionsRequest,
    ) -> Result<
        bcode_session_import::DiscoverImportableSessionsResponse,
        bcode_session_import::application::ImportApplicationFailure,
    > {
        self.typed_import_service(
            bcode_session_import::OP_DISCOVER_IMPORTABLE_SESSIONS,
            request,
        )
        .await
    }
    async fn load_importable_session(
        &self,
        request: bcode_session_import::LoadImportableSessionRequest,
    ) -> Result<
        bcode_session_import::ImportableSession,
        bcode_session_import::application::ImportApplicationFailure,
    > {
        self.typed_import_service(bcode_session_import::OP_LOAD_IMPORTABLE_SESSION, request)
            .await
    }
    async fn import_session(
        &self,
        request: bcode_session_import::application::ApplicationImportRequest,
    ) -> Result<
        bcode_session_import::application::ApplicationImportResult,
        bcode_session_import::application::ImportApplicationFailure,
    > {
        match self
            .send_request(Request::ImportExternalSession {
                source_id: request.source_id,
                external_session_id: request.external_session_id,
                working_directory: Some(request.working_directory),
            })
            .await
        {
            Ok(ResponsePayload::ExternalSessionImported { session, warnings }) => Ok(
                bcode_session_import::application::ApplicationImportResult { session, warnings },
            ),
            Ok(_) => Err(ClientError::UnexpectedResponse),
            Err(error) => Err(error),
        }
        .map_err(|error| {
            let error = session_application_failure(error);
            bcode_session_import::application::ImportApplicationFailure {
                code: error.code,
                message: error.message,
            }
        })
    }
}

// Connection-local command control; no caller authority crosses sockets.
mod command_control {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{mpsc, oneshot};

    use super::{BcodeClient, ClientError};
    use bcode_ipc::{
        EnvelopeKind, Request, Response, ResponsePayload, decode_response, recv_envelope,
        request_envelope, send_envelope,
    };

    type CancelReply = oneshot::Sender<bool>;
    #[derive(Debug, Clone, Default)]
    pub struct Controls(Arc<Mutex<BTreeMap<String, Option<mpsc::Sender<CancelReply>>>>>);

    struct Registration {
        controls: Controls,
        id: String,
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            if let Ok(mut entries) = self.controls.0.lock() {
                entries.remove(&self.id);
            }
        }
    }

    pub async fn cancel(client: &BcodeClient, id: &str) -> Result<bool, ClientError> {
        let sender = client
            .command_invocations
            .0
            .lock()
            .ok()
            .and_then(|entries| entries.get(id).cloned().flatten());
        let Some(sender) = sender else {
            return Ok(false);
        };
        let (reply, result) = oneshot::channel();
        if sender.try_send(reply).is_err() {
            return Ok(false);
        }
        result.await.map_err(|_| ClientError::UnexpectedResponse)
    }

    fn project(
        response: Response,
    ) -> Result<bcode_command::application::CommandInvocationResult, ClientError> {
        match response {
            Response::Ok(ResponsePayload::ApplicationCommandInvoked { result }) => Ok(*result),
            Response::Err(error) => Err(ClientError::Server {
                code: error.code,
                message: error.message,
            }),
            Response::Ok(_) => Err(ClientError::UnexpectedResponse),
        }
    }

    pub async fn invoke(
        client: &BcodeClient,
        request: bcode_command::application::CommandInvocationRequest,
    ) -> Result<bcode_command::application::CommandInvocationResult, ClientError> {
        let (sender, mut controls) = mpsc::channel(1);
        {
            let mut entries = client
                .command_invocations
                .0
                .lock()
                .map_err(|_| ClientError::UnexpectedResponse)?;
            if entries.len() >= 4096
                || entries.values().filter(|entry| entry.is_some()).count() >= 64
                || entries.contains_key(&request.invocation_id)
            {
                return Err(ClientError::UnexpectedResponse);
            }
            entries.insert(request.invocation_id.clone(), Some(sender));
        }
        let registration = Registration {
            controls: client.command_invocations.clone(),
            id: request.invocation_id.clone(),
        };
        let timeout = Duration::from_millis(request.deadline_ms.min(900_000))
            .saturating_add(Duration::from_secs(2));
        let work = async {
            let mut connection = client.connect("bcode-command-context").await?;
            if let Some(session) = request
                .command
                .context
                .as_ref()
                .and_then(|context| context.session_id)
            {
                connection.attach_session_recent(session, 1).await?;
            }
            let invoke_id = connection.next_request_id;
            let cancel_id = invoke_id
                .checked_add(1)
                .ok_or(ClientError::UnexpectedResponse)?;
            let request = Request::InvokeApplicationCommand {
                request: Box::new(request),
            };
            let (mut reader, mut writer) = tokio::io::split(connection.stream);
            send_envelope(&mut writer, &request_envelope(invoke_id, &request)?).await?;
            let mut cancel_reply = None;
            let mut cancel_sent = false;
            let mut terminal = None;
            loop {
                // Keep this future alive when control arrives: frame reads are not
                // cancellation-safe after partially receiving a chunked envelope.
                let receive = recv_envelope(&mut reader);
                tokio::pin!(receive);
                let envelope = loop {
                    tokio::select! {
                        result = &mut receive => break result?,
                        Some(reply) = controls.recv(), if !cancel_sent => {
                            cancel_sent = true;
                            cancel_reply = Some(reply);
                            let request = Request::CancelApplicationCommand { invocation_id: registration.id.clone() };
                            send_envelope(&mut writer, &request_envelope(cancel_id, &request)?).await?;
                        }
                    }
                };
                if envelope.kind == EnvelopeKind::Event {
                    continue;
                }
                if envelope.kind != EnvelopeKind::Response {
                    return Err(ClientError::UnexpectedResponse);
                }
                let response = decode_response(&envelope.payload)?;
                if envelope.request_id == cancel_id && cancel_sent {
                    let accepted =
                        match response {
                            Response::Ok(ResponsePayload::ApplicationCommandCancelled {
                                result,
                            }) if result.invocation_id == registration.id => result.accepted,
                            _ => return Err(ClientError::UnexpectedResponse),
                        };
                    if let Some(reply) = cancel_reply.take() {
                        let _sent = reply.send(accepted);
                    }
                    if let Some(response) = terminal.take() {
                        return project(response);
                    }
                    continue;
                }
                if envelope.request_id != invoke_id {
                    return Err(ClientError::UnexpectedResponse);
                }
                if cancel_reply.is_some() {
                    terminal = Some(response);
                    continue;
                }
                return project(response);
            }
        };
        tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| ClientError::RequestTimeout { timeout })?
    }
}
