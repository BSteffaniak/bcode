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
///
/// Pass absolute paths. A host cannot know what a relative one is relative to and refuses it; only
/// the daemon client, which runs in the caller's process, resolves it against the caller's
/// current directory first.
pub trait WorktreeApplication: Sync {
    /// List worktrees in one explicit repository context.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable, `cwd` is relative, or repository discovery or worktree
    /// listing fails.
    fn list_worktrees(
        &self,
        cwd: PathBuf,
    ) -> impl Future<Output = Result<crate::WorktreeListResponse, WorktreeApplicationFailure>> + Send;
    /// Remove a worktree. Idle and finished sessions in it lose their directory; the response
    /// names them.
    ///
    /// # Errors
    ///
    /// Fails when `request.cwd` is missing, it or `request.path` is relative, the host is
    /// unavailable, or its session catalog cannot be read. Also fails, whatever `force` says, when
    /// a session within the worktree works, waits for an answer or is open in a client, and when
    /// the target is the main worktree or not registered. Idle sessions fail it only with
    /// `refuse_idle_sessions`. Without `force`, a safety check can refuse. Git can fail.
    fn remove_worktree(
        &self,
        request: crate::WorktreeRemoveRequest,
    ) -> impl Future<Output = Result<crate::WorktreeRemoveResponse, WorktreeApplicationFailure>> + Send;
    /// Admit idempotent transient creation. Conflicting identity reuse is rejected.
    ///
    /// # Errors
    ///
    /// Fails when the host is unavailable, a path in `request` is relative, `operation_id` is blank
    /// or already names a different request, or too many creations are active. Failures of an admitted creation are reported in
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
