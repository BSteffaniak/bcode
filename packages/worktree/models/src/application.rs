//! Portable worktree operations; creation identities retain existing transient semantics.

use std::{future::Future, path::PathBuf};

/// Secret-safe failure without Git stderr or private host errors.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorktreeApplicationFailure {
    /// Stable diagnostic code.
    pub code: String,
    /// Normalized public message.
    pub message: String,
}

/// Worktree access through the existing repository and creation coordinator owners.
pub trait WorktreeApplication: Sync {
    /// List worktrees in one explicit repository context.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable, or repository discovery or worktree listing fails.
    fn list_worktrees(
        &self,
        cwd: PathBuf,
    ) -> impl Future<Output = Result<crate::WorktreeListResponse, WorktreeApplicationFailure>> + Send;
    /// Remove an unused worktree; sessions rooted within it prevent removal.
    ///
    /// Pass an absolute `path`: a relative one is not resolved against `cwd`.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable, a session is rooted within the worktree, the target is
    /// the main worktree or not registered, a safety check refuses removal without `force`, or Git
    /// fails.
    fn remove_worktree(
        &self,
        cwd: PathBuf,
        path: PathBuf,
        force: bool,
    ) -> impl Future<Output = Result<crate::WorktreeRemoveResponse, WorktreeApplicationFailure>> + Send;
    /// Admit idempotent transient creation. Conflicting identity reuse is rejected.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable, `operation_id` is blank or already names a different
    /// request, or too many creations are active. Failures of an admitted creation are reported in
    /// its status instead.
    fn start_worktree_creation(
        &self,
        operation_id: String,
        request: crate::WorktreeCreateRequest,
    ) -> impl Future<
        Output = Result<crate::WorktreeCreateOperationStatus, WorktreeApplicationFailure>,
    > + Send;
    /// Read one retained transient creation; absence never retries creation.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable or retains no operation named `operation_id`.
    fn worktree_creation_status(
        &self,
        operation_id: String,
    ) -> impl Future<
        Output = Result<crate::WorktreeCreateOperationStatus, WorktreeApplicationFailure>,
    > + Send;
    /// Wait for a revision or terminal snapshot with a bounded timeout.
    ///
    /// The revision waited for is one later than `after_revision`. The host caps `timeout_ms` at
    /// 30 seconds, and a timeout returns the current snapshot rather than an error.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable or retains no operation named `operation_id`, including
    /// one discarded during the wait.
    fn wait_worktree_creation(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> impl Future<
        Output = Result<crate::WorktreeCreateOperationStatus, WorktreeApplicationFailure>,
    > + Send;
}
