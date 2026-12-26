//! The requests a blocked agent step waits on a person for, and deciding its permissions.
//!
//! An agent step's session that waits on a permission or a question shows up in the inbox as
//! that permission or question. The workflow UI and command line read the same pending
//! requests through the same daemon operations the inbox uses (`list_permissions`,
//! `list_pending_tool_exchanges`), build them with the inbox's own item builders
//! ([`session_requests`], so they carry the inbox's ids and summaries, and its commands except
//! the one that opens the run), and decide permissions through the permission owner exactly as
//! `bcode inbox approve|deny` does. Nothing here grants authority: the owner decides whether the
//! decision is accepted.

use async_trait::async_trait;
use bcode_client::BcodeClient;
use bcode_workflow_plugin_models::person::session_requests;
use bcode_workflow_ui::HostError;
use bcode_workflow_ui::ui_models::PersonRequest;

/// Pending requests of a session and decisions on permissions, through their owners.
#[async_trait]
pub trait PersonRequests: Send + Sync + 'static {
    /// The permissions and questions `session_id` waits on: permissions first, then
    /// questions, each in the order their source lists them.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the daemon cannot list them.
    async fn pending(&self, session_id: &str) -> Result<Vec<PersonRequest>, HostError>;

    /// Approve or deny `permission_id` through its owner. `remember` asks it to remember either
    /// decision, which only a request with [`PersonRequest::can_remember`] allows. Returns
    /// whether this call resolved it. When `false`, it may still be pending: the owner also
    /// answers so when it refuses or cannot record the decision.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the owner cannot be reached or answers with an error.
    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, HostError>;
}

/// [`PersonRequests`] through a daemon client.
#[derive(Debug, Clone)]
pub struct DaemonPersonRequests {
    client: BcodeClient,
}

impl DaemonPersonRequests {
    /// Requests through `client`.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self { client }
    }

    /// Requests through this process's default daemon.
    #[must_use]
    pub fn default_endpoint() -> Self {
        Self::new(BcodeClient::default_endpoint())
    }
}

#[async_trait]
impl PersonRequests for DaemonPersonRequests {
    async fn pending(&self, session_id: &str) -> Result<Vec<PersonRequest>, HostError> {
        let permissions = self.client.list_permissions().await;
        let questions = self.client.list_pending_tool_exchanges().await;
        self.client.release_idle_connections();
        let permissions = permissions.map_err(|error| HostError::failed(error.to_string()))?;
        let questions = questions.map_err(|error| HostError::failed(error.to_string()))?;
        Ok(session_requests(session_id, &permissions, &questions))
    }

    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, HostError> {
        let resolved = self
            .client
            .resolve_permission_with_remember(permission_id.to_owned(), approved, remember)
            .await;
        self.client.release_idle_connections();
        resolved.map_err(|error| HostError::failed(error.to_string()))
    }
}
