//! Where the inbox reads pending state and sends decisions.
//!
//! Sources are the daemon's existing application operations and the workflow service. The inbox
//! owns no pending state and grants no
//! authority; every decision goes to the item's own source.

use async_trait::async_trait;
use bcode_client::BcodeClient;
use bcode_session_models::{PendingToolExchangeSummary, PermissionSummary, SessionId};
use bcode_workflow_plugin_models::contract::client as endpoint;
use bcode_workflow_plugin_models::ui::{RunSnapshot, RunSummary, SignalTarget};
use bcode_workflow_plugin_models::workflow::contract::TypedServiceEndpoint;
use bcode_workflow_plugin_models::workflow::{RunId, RunStatus, SignalDelivery};
use bcode_workflow_plugin_models::{
    InspectRunRequest, ListRunsRequest, MAX_RUN_LIST, SignalRequest, WORKFLOW_PLUGIN_ID,
};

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
    ///
    /// # Errors
    ///
    /// * When the pending permissions cannot be read.
    async fn permissions(&self) -> Result<Vec<PermissionSummary>, String>;

    /// Pending tool exchanges (questions and forms), daemon-wide.
    ///
    /// # Errors
    ///
    /// * When the pending exchanges cannot be read.
    async fn questions(&self) -> Result<Vec<PendingToolExchangeSummary>, String>;

    /// Active workflow runs, newest first.
    ///
    /// # Errors
    ///
    /// * When the runs cannot be listed, such as when the workflow service is unavailable.
    async fn active_runs(&self) -> Result<Vec<RunSummary>, String>;

    /// One run with its tasks and open gates.
    ///
    /// # Errors
    ///
    /// * When the run cannot be read.
    async fn inspect_run(&self, run: &RunId) -> Result<RunSnapshot, String>;

    /// A session's parent and title.
    ///
    /// # Errors
    ///
    /// * When the session cannot be read.
    async fn session(&self, session_id: SessionId) -> Result<SessionInfo, String>;

    /// Resolve a permission checkpoint through its owner.
    ///
    /// Returns whether this call resolved it. When false, it may still be pending: the owner
    /// also answers so when it refuses or cannot record the decision.
    ///
    /// # Errors
    ///
    /// * When the owner cannot be reached or answers with an error.
    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, String>;

    /// Deliver a value to a workflow gate through the workflow service.
    ///
    /// # Errors
    ///
    /// * When the service call fails, or the value does not match the gate's schema. A gate that
    ///   no longer waits is not an error: the returned [`SignalDelivery`] says so.
    async fn signal(
        &self,
        target: SignalTarget,
        value: serde_json::Value,
    ) -> Result<SignalDelivery, String>;
}

/// [`InboxSource`] over a daemon client.
///
/// Only the newest [`MAX_RUN_LIST`] active workflow runs are listed; older ones are left out
/// without notice.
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

    /// Call `E` of `workflow/v1` with `request` through its checked frames.
    async fn workflow<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        bcode_plugin_sdk::call_endpoint::<E, _, _>(
            |call: bcode_plugin_sdk::ServiceRequest| async move {
                match self
                    .client
                    .invoke_plugin_service(
                        WORKFLOW_PLUGIN_ID.to_owned(),
                        call.interface_id,
                        call.operation,
                        call.payload,
                    )
                    .await
                {
                    Ok(response) => bcode_plugin_sdk::ServiceResponse {
                        payload: response.payload,
                        error: response.error.map(|error| bcode_plugin_sdk::ServiceError {
                            code: error.code,
                            message: error.message,
                        }),
                    },
                    Err(error) => {
                        bcode_plugin_sdk::ServiceResponse::error("unavailable", error.to_string())
                    }
                }
            },
            request,
        )
        .await
        .map_err(|failure| format!("{}: {}", failure.code, failure.message))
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
        let response = self
            .workflow::<endpoint::ListRunsEndpoint>(&endpoint::ListRunsRequest {
                request: ListRunsRequest {
                    status: Some(RunStatus::Active),
                    limit: Some(MAX_RUN_LIST),
                    before: None,
                },
            })
            .await?;
        Ok(response.list.runs)
    }

    async fn inspect_run(&self, run: &RunId) -> Result<RunSnapshot, String> {
        self.workflow::<endpoint::InspectRunEndpoint>(&endpoint::InspectRunRequest {
            request: InspectRunRequest { run: run.clone() },
        })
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
        let response = self
            .workflow::<endpoint::SignalEndpoint>(&endpoint::SignalRequest {
                request: SignalRequest { target, value },
            })
            .await?;
        Ok(response.delivery)
    }
}
