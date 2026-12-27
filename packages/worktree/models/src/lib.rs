#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared worktree models for Bcode.

pub mod application;

use bcode_session_models::{SessionId, SessionSummary};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Configured strategy for choosing the base ref for newly-created worktrees.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeBaseRef {
    /// Behaves like [`Self::DefaultBranch`] when creating a worktree.
    #[default]
    Auto,
    /// Use the repository default branch when possible.
    ///
    /// It is named by `origin/HEAD`, falling back to the current checkout's branch. The `origin/`
    /// prefix is dropped, so the base is the local branch, not the remote-tracking one.
    DefaultBranch,
    /// Use the current checkout's `HEAD`.
    Head,
}

/// Git worktree summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    /// Filesystem path to the worktree.
    pub path: PathBuf,
    /// Whether this is the repository's main worktree.
    pub is_main: bool,
    /// Checked-out branch name, if HEAD is not detached.
    #[serde(default)]
    pub branch: Option<String>,
    /// Short current commit hash, when available.
    #[serde(default)]
    pub commit: Option<String>,
}

/// Worktree list request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeListRequest {
    /// Absolute directory to discover the repository from. The daemon client defaults it to the
    /// caller cwd and resolves a relative one against that.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
}

/// Worktree list response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeListResponse {
    /// Main repository root.
    pub repo_root: PathBuf,
    /// Current worktree path for the discovery cwd.
    pub current_worktree: PathBuf,
    /// Registered worktrees whose directory still exists.
    pub worktrees: Vec<WorktreeInfo>,
}

/// Worktree creation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct WorktreeCreateRequest {
    /// Human/task name used for default path and branch derivation, and as the title of a session
    /// created by `new_session`. It must not be blank. Derivation lowercases it and keeps only ASCII
    /// letters, digits, `-`, `_`, and `.`, replacing other characters with `-`. It adds a digest of
    /// the name when other letters were replaced or nothing usable is left, so such names stay
    /// distinct.
    pub name: String,
    /// Absolute directory to discover the source repository from. The daemon client defaults it to
    /// the caller cwd and resolves a relative one against that; direct Git creation takes the directory as an argument and ignores this.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Explicit absolute target path. Defaults to configured worktree root plus slug. The daemon
    /// client resolves a relative path against the caller cwd; other hosts refuse it.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Existing branch to check out. Cannot be combined with `new_branch`.
    #[serde(default)]
    pub branch: Option<String>,
    /// New branch name to create. Defaults to configured prefix plus slug.
    #[serde(default)]
    pub new_branch: Option<String>,
    /// Explicit base ref strategy. Defaults to the configured one; ignored when `branch` is set.
    #[serde(default)]
    pub base_ref: Option<WorktreeBaseRef>,
    /// Exact revision to start from, such as a commit hash, tag, or stash entry. It is resolved
    /// in the source repository, and cannot be combined with `branch` or `base_ref`.
    #[serde(default)]
    pub revision: Option<String>,
    /// Create a detached worktree. Cannot be combined with `branch` or `new_branch`.
    #[serde(default)]
    pub detach: bool,
    /// Force git worktree creation.
    #[serde(default)]
    pub force: bool,
    /// Session to move into the worktree after creation. Applied by daemon creation operations;
    /// direct Git creation ignores it.
    #[serde(default)]
    pub attach_session_id: Option<SessionId>,
    /// Create a new Bcode session rooted at the worktree. Applied by daemon creation operations,
    /// and only when `attach_session_id` is not set.
    #[serde(default)]
    pub new_session: bool,
    /// Disable automatic setup for this request.
    #[serde(default)]
    pub no_setup: bool,
    /// When the path or branch derived from `name` is already taken, use the first free
    /// `name-2`, `name-3`, and so on. Applies only when neither `path` nor a branch is given.
    #[serde(default)]
    pub unique_name: bool,
}

/// Worktree creation operation phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeCreateOperationState {
    /// Waiting for the daemon's creation gate, which admits one creation at a time across all
    /// repositories.
    Queued,
    /// The worktree is being created and checked out, including any configured setup.
    Creating,
    /// Configured setup is running. The daemon does not currently report this phase; setup runs
    /// during `Creating`.
    ApplyingSetup,
    /// Requested session changes are being finalized.
    FinalizingSession,
    /// Creation and requested finalization succeeded.
    Succeeded,
    /// Creation or finalization failed.
    Failed,
}

/// Structured terminal worktree creation failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreateOperationError {
    /// Stable error category.
    pub code: String,
    /// Secret-safe diagnostic message.
    pub message: String,
    /// Worktree path when session finalization failed after creation. It is absent for other
    /// failures. A failed setup is no failure of the creation; see
    /// [`WorktreeCreateResponse::setup_failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_path: Option<PathBuf>,
}

/// Addressable daemon-owned worktree creation snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreateOperationStatus {
    /// Client-generated idempotency identity.
    pub operation_id: String,
    /// Monotonically increasing snapshot revision.
    pub revision: u64,
    /// Current operation phase.
    pub state: WorktreeCreateOperationState,
    /// Terminal success response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<WorktreeCreateResponse>,
    /// Terminal failure details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WorktreeCreateOperationError>,
}

impl WorktreeCreateOperationStatus {
    /// Return whether this snapshot is terminal.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            WorktreeCreateOperationState::Succeeded | WorktreeCreateOperationState::Failed
        )
    }
}

/// Worktree creation response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreateResponse {
    /// Main repository root.
    pub repo_root: PathBuf,
    /// Created worktree path.
    pub path: PathBuf,
    /// Branch requested for creation or checkout.
    #[serde(default)]
    pub branch: Option<String>,
    /// Whether a new branch was requested.
    pub created_branch: bool,
    /// Whether the configured setup ran to its end. `direnv allow` does not count here.
    pub setup_applied: bool,
    /// Whether a setup step, `direnv allow` or the `post-checkout` hook failed, so that the worktree exists but is not ready
    /// for work that needs its setup. `warnings` say what failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub setup_failed: bool,
    /// Creation-time provenance. Older responses omit this; absence is unknown,
    /// not proof that the source was clean or that contributions were integrated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<WorktreeCreationProvenance>,
    /// Updated or created session when requested.
    #[serde(default)]
    pub session: Option<SessionSummary>,
    /// What creation left undone although it succeeded, for the user to read. Holds no absolute
    /// path, no setup command and no output of a program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Observed creation boundary, not an integration receipt or filesystem snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreationProvenance {
    /// Canonical source checkout. Git creation does not copy its uncommitted contents, though
    /// configured setup may copy files from the main worktree.
    pub source_directory: PathBuf,
    /// Full created checkout commit identity observed before setup runs.
    pub base_commit: String,
    /// Source had local changes (including ignored files), or cleanliness could
    /// not be established. Observation does not lock out concurrent user edits.
    pub source_has_local_changes: bool,
}

/// Worktree removal request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRemoveRequest {
    /// Absolute directory to discover the source repository from. The daemon client defaults it to
    /// the caller cwd and resolves a relative one against that.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Absolute worktree path to remove. The daemon client resolves a relative path against the
    /// caller cwd; other hosts refuse it.
    pub path: PathBuf,
    /// Force removal, skipping the checks for unfinished Git operations, uncommitted or ignored
    /// files, and an unretained `HEAD`. The main worktree is still refused, and the daemon still
    /// refuses a worktree in which a session works, waits for an answer or is open in a client.
    #[serde(default)]
    pub force: bool,
    /// Refuse with [`WORKTREE_IDLE_SESSIONS_CODE`] when idle sessions would lose their directory.
    /// The message names them. A caller sets this until its user has confirmed the removal.
    #[serde(default)]
    pub refuse_idle_sessions: bool,
}

/// Failure code of a removal that only waits for a confirmation, because of
/// [`WorktreeRemoveRequest::refuse_idle_sessions`].
pub const WORKTREE_IDLE_SESSIONS_CODE: &str = "worktree_idle_sessions";

/// A session named to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSession {
    /// Session identity.
    pub id: SessionId,
    /// Its title, shortened, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl std::fmt::Display for WorktreeSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.title {
            Some(title) => write!(formatter, "\"{title}\" ({})", self.id),
            None => write!(formatter, "{}", self.id),
        }
    }
}

/// Worktree removal response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRemoveResponse {
    /// Removed worktree path.
    pub path: PathBuf,
    /// Idle sessions that lost their directory. Only the daemon's removal fills this in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub idle_sessions: Vec<WorktreeSession>,
    /// Idle sessions whose directory is unknown, because their stored metadata cannot be read.
    /// They may have lost it. Only the daemon's removal fills this in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable_sessions: Vec<WorktreeSession>,
}

impl WorktreeRemoveResponse {
    /// One line for each session that a person should know about.
    #[must_use]
    pub fn session_notes(&self) -> Vec<String> {
        let idle = self
            .idle_sessions
            .iter()
            .map(|session| format!("idle session {session} lost its directory"));
        let unreadable = self.unreadable_sessions.iter().map(|session| {
            format!("session {session} cannot be read, so it may have lost its directory")
        });
        idle.chain(unreadable).collect()
    }
}
