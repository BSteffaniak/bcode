//! The one operation that removes worktrees, for the command line, the worktree tool and the TUI.
//!
//! Git knows about files and commits, but only the daemon knows which sessions use a directory.
//! Every session it can find is compared with the worktree, whatever directory the caller is in.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::background_jobs::Registered;
use bcode_plugin_sdk::worktree_host::contract::{self as host_contract, client::RemoveEndpoint};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_session_models::{SessionActivityState, SessionId, SessionSummary};
use bcode_worktree::{WorktreeError, WorktreeRemoval};
use bcode_worktree_models::application::WorktreeApplicationFailure;
use bcode_worktree_models::{
    WORKTREE_IDLE_SESSIONS_CODE, WorktreeRemoveRequest, WorktreeRemoveResponse, WorktreeSession,
};

use crate::{ServerState, worktree_operations};

/// Most sessions one message names.
const MAX_NAMED_SESSIONS: usize = 8;
/// Longest title in a message, in characters.
const MAX_TITLE_CHARACTERS: usize = 80;

/// Longest wait for a creation in the same repository.
#[cfg(not(test))]
const CREATION_WAIT: Duration = Duration::from_mins(1);
#[cfg(test)]
const CREATION_WAIT: Duration = Duration::from_secs(2);

/// How a session uses its directory at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUse {
    /// A turn or other work runs or is about to.
    Working,
    /// It waits for a permission or an answer.
    Waiting,
    /// A background command that it started runs.
    BackgroundCommand,
    /// A client shows it.
    Open,
    /// Another Bcode process, with this process ID, runs it or has it open.
    OtherProcess(u32),
}

impl SessionUse {
    /// What the session does, and how to end that.
    fn describe(self, id: SessionId) -> String {
        match self {
            Self::Working => {
                format!("is working; wait for it, or stop it with `bcode cancel {id}`")
            }
            Self::Waiting => {
                format!("waits for an answer; answer it, or stop it with `bcode cancel {id}`")
            }
            Self::BackgroundCommand => {
                "runs a background command; stop that command in the session".to_owned()
            }
            Self::Open => {
                "is open in a client; close it there, or open another session there".to_owned()
            }
            Self::OtherProcess(pid) => {
                format!("is in use by another Bcode process ({pid}); stop or close it there")
            }
        }
    }
}

/// Why a worktree was not removed.
#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    /// The request is incomplete or names a relative path.
    #[error("{}", .0.message)]
    Request(WorktreeApplicationFailure),
    /// Sessions in the worktree cannot be ruled out.
    #[error("the sessions of this worktree could not be determined, so it was not removed: {0}")]
    SessionsUnknown(String),
    /// A creation in the repository takes long. Its session may be about to move in.
    #[error(
        "a worktree is still being created in this repository, so nothing was removed; try again \
         when it is done"
    )]
    CreationRuns,
    /// Sessions use the worktree. Force does not skip this.
    #[error("{}", in_use_message(.0))]
    InUse(Vec<(WorktreeSession, SessionUse)>),
    /// Idle sessions would lose their directory, and the caller wants that confirmed.
    #[error("{} would lose their directory: {}", count(.0.len()), names(.0))]
    IdleSessions(Vec<WorktreeSession>),
    /// The domain worktree operation failed.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
}

impl RemoveError {
    /// The failure for the caller. It names sessions, but neither paths nor Git's output.
    #[must_use]
    pub fn public(&self) -> WorktreeApplicationFailure {
        let code = match self {
            Self::Request(failure) => return failure.clone(),
            Self::Worktree(error) => {
                tracing::warn!(%error, "worktree was not removed");
                return worktree_operations::normalize_error(error);
            }
            Self::SessionsUnknown(_) => "worktree_sessions_unknown",
            Self::CreationRuns => "worktree_creation_runs",
            Self::InUse(_) => "worktree_has_session",
            Self::IdleSessions(_) => WORKTREE_IDLE_SESSIONS_CODE,
        };
        WorktreeApplicationFailure {
            code: code.into(),
            message: self.to_string(),
        }
    }
}

fn count(sessions: usize) -> String {
    if sessions == 1 {
        "1 idle session".to_owned()
    } else {
        format!("{sessions} idle sessions")
    }
}

fn names(sessions: &[WorktreeSession]) -> String {
    let mut text = sessions
        .iter()
        .take(MAX_NAMED_SESSIONS)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = sessions.len().checked_sub(MAX_NAMED_SESSIONS + 1) {
        let _ = write!(text, " and {} more", more + 1);
    }
    text
}

fn in_use_message(sessions: &[(WorktreeSession, SessionUse)]) -> String {
    let mut text = "the worktree is in use, so it was not removed, also not with force.".to_owned();
    for (session, session_use) in sessions.iter().take(MAX_NAMED_SESSIONS) {
        let _ = write!(
            text,
            " Session {session} {}.",
            session_use.describe(session.id)
        );
    }
    if let Some(more) = sessions.len().checked_sub(MAX_NAMED_SESSIONS + 1) {
        let _ = write!(text, " {} more sessions use it.", more + 1);
    }
    text
}

fn named(summary: &SessionSummary) -> WorktreeSession {
    let title = summary.title().map(|title| {
        title
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .take(MAX_TITLE_CHARACTERS)
            .collect::<String>()
            .trim()
            .to_owned()
    });
    WorktreeSession {
        id: summary.id,
        title: title.filter(|title| !title.is_empty()),
    }
}

/// Remove a worktree unless a session uses it or, without `force`, work would be lost.
///
/// # Errors
/// Fails when the request is incomplete, the target is no linked worktree, the sessions cannot be
/// determined, one of them uses the worktree, a safety check refuses, or Git fails.
pub async fn remove(
    state: &ServerState,
    request: WorktreeRemoveRequest,
) -> Result<WorktreeRemoveResponse, RemoveError> {
    let WorktreeRemoveRequest {
        cwd,
        path,
        force,
        refuse_idle_sessions,
    } = request;
    let cwd = cwd.ok_or_else(|| {
        RemoveError::Request(WorktreeApplicationFailure {
            code: "worktree_cwd_required".into(),
            message: "worktree requests must include the caller working directory".into(),
        })
    })?;
    worktree_operations::require_absolute([cwd.as_path(), path.as_path()])
        .map_err(RemoveError::Request)?;
    let find =
        |cwd: PathBuf, path: PathBuf| blocking(move || bcode_worktree::find_removal(&cwd, &path));
    let removal = find(cwd.clone(), path.clone()).await?;
    // Held to the end. A removal that waited here finds out whether there is still work to do.
    let own = state
        .worktree_locks
        .removals
        .lock(removal.directory())
        .await;
    let removal = find(cwd.clone(), path).await?;
    // Sessions come first: force helps against lost work, but not against these.
    let removal = if force {
        removal
    } else {
        let _ = sessions_without_use(state, &removal).await?;
        blocking(move || removal.check_work().map(|()| removal)).await?
    };
    // A creation holds the repository until its session has moved in. This is the last look at the
    // sessions, and the only one with force. The deletion can take minutes, so creations do not
    // wait for it.
    let creations = tokio::time::timeout(CREATION_WAIT, state.worktree_locks.repository(cwd))
        .await
        .map_err(|_| RemoveError::CreationRuns)?;
    let removal = if creations.waited && !force {
        // Work may have come in since the check above.
        blocking(move || removal.check_work().map(|()| removal)).await?
    } else {
        removal
    };
    let sessions = sessions_without_use(state, &removal).await?;
    drop(creations);
    if refuse_idle_sessions && !sessions.idle.is_empty() {
        return Err(RemoveError::IdleSessions(sessions.idle));
    }
    let removed_directory = removal.directory().clone();
    // Canonicalize BEFORE deletion so bindings stored in canonical form still match once the
    // directory is gone, and revoke every matching session binding BEFORE releasing the path lock.
    let canonical_removed = std::fs::canonicalize(&removed_directory).ok();
    let authorized_worktrees = Arc::clone(&state.session_authorized_worktrees);
    let mut response = blocking(move || {
        // Kept until Git is done and all matching session bindings are revoked, also when the
        // caller goes away.
        let _own = own;
        let result = removal.remove(force);
        if result.is_ok() {
            clear_authorized_worktree_in_map(
                &authorized_worktrees,
                &removed_directory,
                canonical_removed.as_deref(),
            );
        }
        result
    })
    .await?;
    response.idle_sessions = sessions.idle;
    response.unreadable_sessions = sessions.unreadable;
    Ok(response)
}

fn clear_authorized_worktree_in_map(
    map: &StdMutex<BTreeMap<SessionId, PathBuf>>,
    removed: &Path,
    canonical_removed: Option<&Path>,
) {
    if let Ok(mut guard) = map.lock() {
        guard.retain(|_, bound| {
            if bound == removed {
                return false;
            }
            if let Some(canon_rm) = canonical_removed
                && (bound == canon_rm
                    || std::fs::canonicalize(bound).is_ok_and(|canon_b| canon_b == canon_rm))
            {
                return false;
            }
            true
        });
    }
}

/// Host-verified snapshot taken right before dispatching `bcode.worktree`'s `worktree.create`
/// tool so post-execution binding never trusts unverified tool result metadata.
pub struct PendingSessionWorktreeCreate {
    session_cwd: PathBuf,
    prepared_path: Option<PathBuf>,
    preexisting_worktrees: BTreeSet<PathBuf>,
}

/// Snapshot the session's canonical main checkout and pre-existing linked Git worktrees before
/// dispatching a plugin tool. Returns `None` for any tool other than `bcode.worktree`'s
/// `worktree.create` or when the authorized preparation descriptor does not match `session_id`'s
/// main checkout.
pub async fn prepare_session_worktree_create(
    state: &ServerState,
    session_id: SessionId,
    dispatched_plugin_id: &str,
    tool_name: &str,
    preparation_descriptor: &serde_json::Value,
) -> Option<PendingSessionWorktreeCreate> {
    if dispatched_plugin_id != "bcode.worktree" || tool_name != "worktree.create" {
        return None;
    }
    let summary = state.sessions.session_summary(session_id).await.ok()?;
    let session_cwd = std::fs::canonicalize(&summary.working_directory).ok()?;
    if !session_cwd.join(".git").is_dir() {
        return None;
    }
    let prepared_cwd = preparation_descriptor
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())?;
    let canonical_prepared_cwd = std::fs::canonicalize(&prepared_cwd).ok()?;
    if canonical_prepared_cwd != session_cwd {
        return None;
    }
    let prepared_path = match preparation_descriptor.get("path") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let path = PathBuf::from(value.as_str()?);
            if !path.is_absolute() {
                return None;
            }
            Some(path)
        }
    };
    let cwd_for_list = session_cwd.clone();
    let preexisting_worktrees =
        tokio::task::spawn_blocking(move || linked_worktree_paths(&cwd_for_list))
            .await
            .ok()??;
    Some(PendingSessionWorktreeCreate {
        session_cwd,
        prepared_path,
        preexisting_worktrees,
    })
}

/// Bind the newly created linked worktree to `session_id` only after host-verifying:
/// * the server itself dispatched `worktree.create` to `bcode.worktree` (`pending.is_some()`);
/// * the result artifact matches the dispatched producer, schema v1, and `call_id`;
/// * if the authorized preparation descriptor named a path, the canonical path matches it;
/// * Git lists the canonical path as a linked worktree of `session_cwd` that did NOT exist before
///   this invocation (preventing a result from hijacking a pre-existing sibling worktree).
pub async fn complete_session_worktree_create(
    state: &ServerState,
    session_id: SessionId,
    call_id: &str,
    pending: Option<PendingSessionWorktreeCreate>,
    result: &bcode_tool::ToolInvocationResponse,
) {
    let Some(pending) = pending else {
        return;
    };
    if result.is_error {
        return;
    }
    let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) = &result.result else {
        return;
    };
    if artifact.producer_plugin_id != "bcode.worktree"
        || artifact.schema != "bcode.worktree.create_result"
        || artifact.schema_version != 1
        || artifact.tool_call_id.as_deref() != Some(call_id)
    {
        return;
    }
    let Some(reported) = artifact
        .metadata
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        return;
    };
    let Ok(canonical_reported) = std::fs::canonicalize(&reported) else {
        return;
    };
    if let Some(prepared) = &pending.prepared_path {
        let Ok(canonical_prepared) = std::fs::canonicalize(prepared) else {
            return;
        };
        if canonical_reported != canonical_prepared {
            return;
        }
    }
    let cwd_for_list = pending.session_cwd.clone();
    let Some(current_worktrees) =
        tokio::task::spawn_blocking(move || linked_worktree_paths(&cwd_for_list))
            .await
            .ok()
            .flatten()
    else {
        return;
    };
    if !current_worktrees.contains(&canonical_reported)
        || pending.preexisting_worktrees.contains(&canonical_reported)
    {
        return;
    }
    state.set_session_authorized_worktree(session_id, Some(canonical_reported));
}

fn linked_worktree_paths(main_checkout: &Path) -> Option<BTreeSet<PathBuf>> {
    let listed = bcode_worktree::list_worktrees(main_checkout).ok()?;
    let main_real = std::fs::canonicalize(main_checkout).ok()?;
    let listed_root = std::fs::canonicalize(&listed.repo_root).ok()?;
    if listed_root != main_real {
        return None;
    }
    Some(
        listed
            .worktrees
            .into_iter()
            .filter(|wt| !wt.is_main)
            .filter_map(|wt| std::fs::canonicalize(&wt.path).ok())
            .collect(),
    )
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, WorktreeError> + Send + 'static,
) -> Result<T, RemoveError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| WorktreeError::Io(std::io::Error::other(error)))?
        .map_err(RemoveError::Worktree)
}

/// The sessions that a removal concerns, none of which is in use now.
#[derive(Default)]
struct UnusedSessions {
    /// They lose their directory.
    idle: Vec<WorktreeSession>,
    /// Their directory is unknown.
    unreadable: Vec<WorktreeSession>,
}

/// A stored session that is in the worktree, or for which this is not certain.
struct Candidate {
    summary: SessionSummary,
    directory: Directory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Directory {
    /// In the worktree.
    Inside,
    /// Last known elsewhere, but the stored metadata cannot be read. A daemon that owns the
    /// session may have moved it.
    ElsewhereOnce,
    /// The stored metadata cannot be read, and this daemon has not read it before.
    Unknown,
}

/// Find the sessions that a removal concerns, and refuse when one of them is in use.
async fn sessions_without_use(
    state: &ServerState,
    removal: &WorktreeRemoval,
) -> Result<UnusedSessions, RemoveError> {
    let candidates = candidates(state, removal.directory()).await?;
    let background = crate::background_jobs::registered_sessions(state)
        .await
        .map_err(|error| {
            RemoveError::SessionsUnknown(format!("background commands cannot be listed: {error}"))
        })?;
    let identities = candidates
        .iter()
        .map(|candidate| (candidate.summary.id, candidate.summary.parent_id))
        .collect::<Vec<_>>();
    let activities =
        crate::session_operations::activities_by_id(state, &identities, true, &mut Vec::new())
            .await;
    let mut used = Vec::new();
    let mut unused = UnusedSessions::default();
    for (Candidate { summary, directory }, activity) in candidates.iter().zip(activities) {
        let session = named(summary);
        let background = match directory {
            // Nothing takes up the leftover registration of a session that cannot be read, and it
            // would block the removal of every worktree for ever.
            Directory::Unknown => background.get(&summary.id) == Some(&Registered::Followed),
            Directory::Inside | Directory::ElsewhereOnce => background.contains_key(&summary.id),
        };
        let session_use = current_use(state, summary, &activity.states, background).await?;
        match (directory, session_use) {
            (Directory::Inside, Some(session_use)) => used.push((session, session_use)),
            (Directory::Inside, None) => unused.idle.push(session),
            (Directory::Unknown, Some(session_use))
            | (Directory::ElsewhereOnce, Some(session_use @ SessionUse::OtherProcess(_))) => {
                return Err(RemoveError::SessionsUnknown(format!(
                    "the directory of session {session} cannot be read, and it {}",
                    session_use.describe(session.id)
                )));
            }
            (Directory::Unknown, None) => unused.unreadable.push(session),
            (Directory::ElsewhereOnce, _) => {}
        }
    }
    if !used.is_empty() {
        return Err(RemoveError::InUse(used));
    }
    if removal.is_gone() {
        // They have lost it already.
        return Ok(UnusedSessions::default());
    }
    Ok(unused)
}

/// Every known session whose directory is `directory` or below it, or cannot be determined.
async fn candidates(
    state: &ServerState,
    directory: PathBuf,
) -> Result<Vec<Candidate>, RemoveError> {
    let unknown =
        |error: bcode_session::SessionStoreError| RemoveError::SessionsUnknown(error.to_string());
    state
        .sessions
        .wait_catalog_loaded()
        .await
        .map_err(unknown)?;
    // Daemons of other versions share this state location. They may have created or moved
    // sessions since the catalog was loaded.
    let stored = state.sessions.backfill_catalog().await.map_err(unknown)?;
    let store_root = state.sessions.session_store_root();
    let mut sessions = state
        .sessions
        .all_session_summaries()
        .await
        .into_iter()
        .map(|summary| (summary.id, summary))
        .collect::<BTreeMap<_, _>>();
    for summary in stored.sessions {
        if sessions
            .get(&summary.id)
            .is_none_or(|known| known.updated_at_ms < summary.updated_at_ms)
        {
            sessions.insert(summary.id, summary);
        }
    }
    tokio::task::spawn_blocking(move || {
        sessions
            .into_values()
            .filter_map(|summary| {
                let directory = if is_inside(&summary.working_directory, &directory) {
                    Directory::Inside
                } else if !stored.without_manifest.contains(&summary.id) {
                    return None;
                } else if Some(&summary.working_directory) == store_root.as_ref() {
                    // The placeholder of a session without readable metadata.
                    Directory::Unknown
                } else {
                    Directory::ElsewhereOnce
                };
                Some(Candidate { summary, directory })
            })
            .collect()
    })
    .await
    .map_err(|error| RemoveError::SessionsUnknown(error.to_string()))
}

/// Whether `path` is `directory`, whose symbolic links are resolved, or below it.
fn is_inside(path: &Path, directory: &Path) -> bool {
    path.starts_with(directory)
        || path
            .canonicalize()
            .is_ok_and(|path| path.starts_with(directory))
}

async fn current_use(
    state: &ServerState,
    session: &SessionSummary,
    states: &[SessionActivityState],
    background: bool,
) -> Result<Option<SessionUse>, RemoveError> {
    use SessionActivityState as Status;
    // A daemon owns a session only while it runs it or a client shows it.
    if let Some(process) = other_owner(state, session.id).await? {
        return Ok(Some(SessionUse::OtherProcess(process)));
    }
    let any = |wanted: &[Status]| states.iter().any(|status| wanted.contains(status));
    if any(&[Status::PermissionWait, Status::InputWait])
        || !crate::background_interactions::open_background_interactions(state, session.id, None)
            .await
            .is_empty()
        // Its turn waits since an earlier daemon stopped, for a call that belongs to its directory.
        || crate::turn_rounds::kept_turn(state, session.id).await.is_some()
    {
        return Ok(Some(SessionUse::Waiting));
    }
    if any(&[Status::Running, Status::Queued])
        // An interrupted turn can report failure while its steering awaits redirection.
        || (any(&[Status::Unknown, Status::Failed]) && accepted_input_waits(state, session.id).await)
    {
        return Ok(Some(SessionUse::Working));
    }
    if background {
        return Ok(Some(SessionUse::BackgroundCommand));
    }
    let attached = state
        .attached_client_sessions
        .lock()
        .await
        .values()
        .any(|attached| *attached == session.id);
    Ok((attached || session.client_count > 0).then_some(SessionUse::Open))
}

/// Whether input that this daemon can run waits in the session, as just after a restart.
///
/// A turn that was cut off is not such input: it goes on only when somebody asks for it. Neither
/// is anything in a session that cannot be read, because then no daemon runs it.
async fn accepted_input_waits(state: &ServerState, session_id: SessionId) -> bool {
    crate::submission_recovery::status(state, session_id)
        .await
        .is_ok_and(|queue| queue.oldest.is_some() && queue.blocker.is_none())
}

/// The process ID of another live Bcode process that owns the session.
async fn other_owner(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<u32>, RemoveError> {
    let Some(root) = state.sessions.session_store_root() else {
        return Ok(None);
    };
    let own_instance = state
        .sessions
        .session_lease_owner()
        .and_then(|owner| owner.daemon_instance_id);
    let owners = tokio::task::spawn_blocking(move || {
        bcode_session::lease::active_session_owners(&root, session_id)
    })
    .await
    .map_err(|error| RemoveError::SessionsUnknown(error.to_string()))?
    .map_err(|error| RemoveError::SessionsUnknown(error.to_string()))?;
    Ok(owners
        .into_iter()
        .find(|owner| owner.pid != std::process::id() || owner.daemon_instance_id != own_instance)
        .map(|owner| owner.pid))
}

/// Answer a `worktree-host/v1` call of a running tool. The tool's own permission covers the
/// removal.
pub async fn serve_host(state: &ServerState, call: &NestedCall) -> ServiceOutcome {
    let Some(host_contract::client::RemoveRequest { request: remove }) =
        call.read::<RemoveEndpoint>()
    else {
        return ServiceOutcome::failed("invalid_request", "invalid worktree removal request");
    };
    let removed = self::remove(
        state,
        WorktreeRemoveRequest {
            cwd: Some(remove.cwd.into()),
            path: remove.path.clone().into(),
            force: remove.force,
            refuse_idle_sessions: false,
        },
    )
    .await;
    match removed {
        Ok(response) => {
            let named = |sessions: Vec<WorktreeSession>| {
                sessions
                    .into_iter()
                    .map(|session| host_contract::NamedSession {
                        id: session.id.to_string(),
                        title: session.title,
                    })
                    .collect()
            };
            ServiceOutcome::answer::<RemoveEndpoint>(&host_contract::RemoveResponse {
                path: remove.path,
                idle_sessions: named(response.idle_sessions),
                unreadable_sessions: named(response.unreadable_sessions),
            })
        }
        Err(error) => {
            let failure = error.public();
            ServiceOutcome::failed(failure.code, failure.message)
        }
    }
}
