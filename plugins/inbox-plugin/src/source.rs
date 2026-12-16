//! Where the inbox reads pending state and sends decisions.
//!
//! Sources are the daemon's existing application operations and the workflow service. The inbox
//! owns no pending state and grants no
//! authority; every decision goes to the item's own source.

use async_trait::async_trait;
use bcode_client::BcodeClient;
use bcode_session_models::{PendingToolExchangeSummary, PermissionSummary, SessionId};
use bcode_workflow_plugin_models::ui::{RunSnapshot, RunSummary, SignalTarget};
use bcode_workflow_plugin_models::workflow::{RunId, RunStatus, SignalDelivery};
use bcode_workflow_plugin_models::{
    InspectRunRequest, ListRunsRequest, MAX_RUN_LIST, RunListResponse, SignalRequest,
    SignalResponse, WORKFLOW_PLUGIN_ID, WORKFLOW_SERVICE_INTERFACE_ID, op,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// What the inbox shows about a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    /// The session's direct parent.
    pub parent_id: Option<SessionId>,
    /// The session's display title.
    pub title: Option<String>,
}

/// Pending state and decision routing the inbox works over.
///
/// Implementations report failures as human-readable messages.
#[async_trait]
pub trait InboxSource: Send + Sync {
    /// Pending permission checkpoints, daemon-wide.
    async fn permissions(&self) -> Result<Vec<PermissionSummary>, String>;

    /// Pending tool exchanges (questions and forms), daemon-wide.
    async fn questions(&self) -> Result<Vec<PendingToolExchangeSummary>, String>;

    /// Active workflow runs, newest first.
    async fn active_runs(&self) -> Result<Vec<RunSummary>, String>;

    /// One run with its tasks and open gates.
    async fn inspect_run(&self, run: &RunId) -> Result<RunSnapshot, String>;

    /// A session's parent and title.
    async fn session(&self, session_id: SessionId) -> Result<SessionInfo, String>;

    /// Resolve a permission checkpoint through its owner. Returns whether this call resolved
    /// it (false when it was no longer pending).
    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, String>;

    /// Deliver a value to a workflow gate through the workflow service.
    async fn signal(
        &self,
        target: SignalTarget,
        value: serde_json::Value,
    ) -> Result<SignalDelivery, String>;
}

/// [`InboxSource`] over a daemon client.
#[derive(Debug, Clone)]
pub struct DaemonSource {
    client: BcodeClient,
}

impl DaemonSource {
    /// A source reading through `client`.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self { client }
    }

    /// A source over this process's default daemon endpoint.
    #[must_use]
    pub fn default_endpoint() -> Self {
        Self::new(BcodeClient::default_endpoint())
    }

    /// Give back idle connections so the source does not keep the daemon attached.
    pub fn release_idle_connections(&self) {
        self.client.release_idle_connections();
    }

    async fn workflow<Q: Serialize + Sync, R: DeserializeOwned>(
        &self,
        operation: &str,
        request: &Q,
    ) -> Result<R, String> {
        let payload = serde_json::to_vec(request).map_err(|error| error.to_string())?;
        let response = self
            .client
            .invoke_plugin_service(
                WORKFLOW_PLUGIN_ID.to_owned(),
                WORKFLOW_SERVICE_INTERFACE_ID.to_owned(),
                operation.to_owned(),
                payload,
            )
            .await
            .map_err(|error| error.to_string())?;
        if let Some(failure) = response.error {
            return Err(format!("{}: {}", failure.code, failure.message));
        }
        serde_json::from_slice(&response.payload)
            .map_err(|error| format!("unreadable workflow {operation} response: {error}"))
    }
}

#[async_trait]
impl InboxSource for DaemonSource {
    async fn permissions(&self) -> Result<Vec<PermissionSummary>, String> {
        self.client
            .list_permissions()
            .await
            .map_err(|error| error.to_string())
    }

    async fn questions(&self) -> Result<Vec<PendingToolExchangeSummary>, String> {
        self.client
            .list_pending_tool_exchanges()
            .await
            .map_err(|error| error.to_string())
    }

    async fn active_runs(&self) -> Result<Vec<RunSummary>, String> {
        let response: RunListResponse = self
            .workflow(
                op::LIST_RUNS,
                &ListRunsRequest {
                    status: Some(RunStatus::Active),
                    limit: Some(MAX_RUN_LIST),
                    before: None,
                },
            )
            .await?;
        Ok(response.list.runs)
    }

    async fn inspect_run(&self, run: &RunId) -> Result<RunSnapshot, String> {
        self.workflow(op::INSPECT, &InspectRunRequest { run: run.clone() })
            .await
    }

    async fn session(&self, session_id: SessionId) -> Result<SessionInfo, String> {
        let summary = self
            .client
            .session_summary(session_id)
            .await
            .map_err(|error| error.to_string())?;
        Ok(SessionInfo {
            parent_id: summary.parent_id,
            title: summary.title().map(str::to_owned),
        })
    }

    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, String> {
        self.client
            .resolve_permission_with_remember(permission_id.to_owned(), approved, remember)
            .await
            .map_err(|error| error.to_string())
    }

    async fn signal(
        &self,
        target: SignalTarget,
        value: serde_json::Value,
    ) -> Result<SignalDelivery, String> {
        let response: SignalResponse = self
            .workflow(op::SIGNAL, &SignalRequest { target, value })
            .await?;
        Ok(response.delivery)
    }
}
