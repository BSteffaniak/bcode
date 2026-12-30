#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Git worktree orchestration for Bcode.

use bcode_config::{BcodeConfig, WorktreeBaseRefConfig, WorktreeSetupConfigSource};
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_worktree_models::{
    WorktreeBaseRef, WorktreeCreateRequest, WorktreeCreateResponse, WorktreeInfo,
    WorktreeListResponse, WorktreeRemoveResponse,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use thiserror::Error;
use worktree_setup_config::{discover_configs, load_config, resolve_profiles};
use worktree_setup_git::{
    WorktreeCreateOptions, create_worktree as setup_create_worktree, discover_repo, get_repo_root,
    get_workdir, get_worktrees, remove_worktree as setup_remove_worktree,
};
use worktree_setup_operations::OperationError;

/// Errors returned by Bcode worktree operations.
#[derive(Debug, Error)]
pub enum WorktreeError {
    /// Git operation failed.
    #[error("git worktree operation failed: {0}")]
    Git(#[from] worktree_setup_git::GitError),
    /// Worktree request was invalid.
    #[error("invalid worktree request: {0}")]
    InvalidRequest(String),
    /// Another creation in the same repository did not end in time.
    #[error("another worktree is still being created in this repository")]
    CreationBusy,
    /// Worktree removal was refused.
    #[error("worktree removal refused: {0}")]
    RemoveRefused(#[from] RemoveRefusal),
    /// I/O failed.
    #[error("worktree I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Why a worktree is not removed. The texts name no path, so they can cross public boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RemoveRefusal {
    /// The path names no registered worktree.
    #[error("the path is not a registered worktree of this repository")]
    NotRegistered,
    /// The path names the main worktree.
    #[error("refusing to remove the main worktree")]
    MainWorktree,
    /// A merge, rebase or the like is unfinished, or this could not be established.
    #[error(
        "unfinished or unverifiable Git operation; resolve, continue or abort it in the worktree \
         before removal, or use force to discard it"
    )]
    UnfinishedOperation,
    /// Files would be lost, or this could not be ruled out.
    #[error("the worktree has uncommitted, ignored or unverifiable work; use force to remove it")]
    UncommittedWork,
    /// No branch or tag contains the checked-out commit, or this could not be established.
    #[error(
        "HEAD is not verifiably retained by a branch or tag; retain the contribution before \
         removal, or explicitly use force"
    )]
    HeadNotRetained,
}

/// Refuse a relative `path`.
///
/// Worktree operations often run in a daemon, whose current directory has nothing to do with the
/// caller's. Resolving a relative path there could name another worktree than the caller meant.
fn require_absolute(path: &Path) -> Result<(), WorktreeError> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(WorktreeError::InvalidRequest(format!(
        "{} is a relative path; worktree operations need absolute paths",
        path.display()
    )))
}

/// List registered worktrees for the repository discovered from the absolute path `cwd`.
///
/// # Errors
///
/// Returns an error when `cwd` is relative, repository discovery or worktree listing fails, or
/// the current worktree directory cannot be determined.
pub fn list_worktrees(cwd: &Path) -> Result<WorktreeListResponse, WorktreeError> {
    require_absolute(cwd)?;
    let repo = discover_repo(cwd)?;
    let current_worktree = get_workdir(&repo)?;
    let worktrees = get_worktrees(&repo)?
        .into_iter()
        .map(|worktree| WorktreeInfo {
            path: worktree.path,
            is_main: worktree.is_main,
            branch: worktree.branch,
            commit: worktree.commit,
        })
        .collect::<Vec<_>>();
    let repo_root = worktrees
        .iter()
        .find(|worktree| worktree.is_main)
        .map_or_else(
            || current_worktree.clone(),
            |worktree| worktree.path.clone(),
        );
    Ok(WorktreeListResponse {
        repo_root,
        current_worktree,
        worktrees,
    })
}

/// An owning-domain-validated registered Git worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorktree {
    path: PathBuf,
    repo_root: PathBuf,
    commit: Option<String>,
}

impl RegisteredWorktree {
    /// Return the canonical worktree directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the canonical main repository root.
    #[must_use]
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Return the abbreviated worktree commit hash reported by Git, when available.
    #[must_use]
    pub fn commit(&self) -> Option<&str> {
        self.commit.as_deref()
    }
}

/// Validate that `path` is a registered worktree of the repository discovered from `cwd`.
///
/// The returned capability carries canonical paths and can be passed across host boundaries
/// without allowing an arbitrary existing directory to masquerade as a declared worktree.
///
/// # Errors
///
/// Returns an error when `cwd` or `path` is relative, repository discovery/listing fails, `path`
/// or the repository root cannot be canonicalized, or `path` is not registered with the
/// discovered repository.
pub fn validate_registered_worktree(
    cwd: &Path,
    path: &Path,
) -> Result<RegisteredWorktree, WorktreeError> {
    require_absolute(path)?;
    let listed = list_worktrees(cwd)?;
    let requested = path.canonicalize()?;
    let Some(worktree) = listed.worktrees.into_iter().find(|worktree| {
        worktree
            .path
            .canonicalize()
            .is_ok_and(|registered| registered == requested)
    }) else {
        return Err(WorktreeError::InvalidRequest(format!(
            "{} is not a registered worktree of {}",
            display_from_current_dir(path),
            display_from_current_dir(&listed.repo_root)
        )));
    };
    Ok(RegisteredWorktree {
        path: requested,
        repo_root: listed.repo_root.canonicalize()?,
        commit: worktree.commit,
    })
}

/// Create a worktree using Bcode defaults and configuration.
///
/// The repository is discovered from `cwd`. This function does not act on `request.cwd`,
/// `request.attach_session_id` or `request.new_session`; the response's `session` is always
/// `None`.
///
/// Without `request.path` the worktree gets a directory of its own directly below the configured
/// root, named after `request.name`.
///
/// Unless `request.no_setup` is set, the configured setup runs after creation, including shell
/// commands from the repository's setup config files, and when `direnv_allow` is on the new
/// worktree's `.envrc` is trusted if it is a file inside the worktree or a symbolic link to the
/// main worktree's `.envrc`, as setup can create it. A link to anywhere else is not trusted and
/// gives a warning in the response. An `.envrc` in a directory above is ignored.
///
/// When setup, `direnv allow` or the repository's `post-checkout` hook fails, the worktree stays
/// and is returned with `setup_failed` and a warning that names the step. A caller that needs a
/// fully set up worktree must check `setup_failed`.
///
/// # Errors
///
/// Returns an error when `cwd` or `request.path` is relative, the request is invalid, repository
/// inspection fails, no unique name is free, the starting commit or source checkout cannot be
/// resolved, another creation in the repository does not end within some minutes, or git worktree
/// creation fails. What fails after that is a warning.
pub fn create_worktree(
    config: &BcodeConfig,
    request: &WorktreeCreateRequest,
    cwd: &Path,
) -> Result<WorktreeCreateResponse, WorktreeError> {
    create_worktree_with_direnv(config, request, cwd, "direnv")
}

/// [`create_worktree`], running `direnv` as the direnv program.
fn create_worktree_with_direnv(
    config: &BcodeConfig,
    request: &WorktreeCreateRequest,
    cwd: &Path,
    direnv: &str,
) -> Result<WorktreeCreateResponse, WorktreeError> {
    require_absolute(cwd)?;
    validate_create_request(request)?;
    let repo = discover_repo(cwd)?;
    let current_repo_root = get_repo_root(&repo)?;
    let repo_root = main_repo_root(&repo, &current_repo_root)?;
    let mut slug = slugify(&request.name);
    if request.unique_name
        && request.path.is_none()
        && request.branch.is_none()
        && request.new_branch.is_none()
    {
        slug = free_slug(config, &repo, &repo_root, &slug, request.detach)?;
    }
    let path = request
        .path
        .clone()
        .unwrap_or_else(|| configured_worktree_root(config, &repo_root).join(&slug));
    let branch = requested_branch(config, request, &slug);
    let created_branch = !request.detach && request.branch.is_none();
    let base_ref = request
        .base_ref
        .unwrap_or_else(|| base_ref_from_config(config.worktree.base_ref));
    let branch_ref = branch_ref_for_create(
        request,
        branch.as_deref(),
        base_ref,
        cwd,
        &current_repo_root,
    )?;
    let source_directory = current_repo_root.canonicalize().map_err(|error| {
        WorktreeError::InvalidRequest(format!("cannot resolve source checkout: {error}"))
    })?;
    let source_has_local_changes = worktree_is_dirty(&source_directory);
    let hook_failed = add_worktree(
        &repo,
        cwd,
        &path,
        &WorktreeCreateOptions {
            branch: branch_ref,
            new_branch: created_branch.then(|| branch.clone()).flatten(),
            detach: request.detach,
            force: request.force,
        },
    )?;
    let mut warnings = Vec::new();
    if hook_failed {
        warnings.push(
            "the post-checkout hook of the repository failed, so what it prepares may be missing \
             from the worktree"
                .to_owned(),
        );
    }
    let provenance = current_head_ref(&path).ok().map(|base_commit| {
        bcode_worktree_models::WorktreeCreationProvenance {
            source_directory,
            base_commit,
            source_has_local_changes,
        }
    });
    if provenance.is_none() {
        warnings.push("the commit of the new worktree could not be read".to_owned());
    }
    let mut setup_failed = hook_failed;
    let mut setup_applied = false;
    if config.worktree.setup.enabled && !request.no_setup {
        match apply_setup(&repo, config, &repo_root, &path) {
            Ok(()) => setup_applied = true,
            Err(reason) => {
                setup_failed = true;
                warnings.push(format!(
                    "worktree setup is incomplete: {reason}. Later setup steps did not run. Finish \
                     the setup in the worktree before you rely on it."
                ));
            }
        }
    }
    if config.worktree.setup.direnv_allow && !request.no_setup {
        match direnv_file_in(&path, &repo_root) {
            DirenvFile::Missing => {}
            DirenvFile::Trusted(envrc) => {
                if let Err(warning) = allow_direnv(direnv, &path, &envrc) {
                    setup_failed = true;
                    warnings.push(warning);
                }
            }
            DirenvFile::Elsewhere => warnings.push(DIRENV_NOT_ALLOWED.to_owned()),
        }
    }
    Ok(WorktreeCreateResponse {
        repo_root,
        path,
        branch,
        created_branch,
        setup_applied,
        setup_failed,
        provenance,
        session: None,
        warnings,
    })
}

/// How long a creation waits for another one in the same repository. A checkout can take minutes, and
/// a hook may never end.
const CREATION_WAIT: Duration = Duration::from_mins(3);

/// Wait up to `limit` until no other creation runs in the repository with this Git directory. The
/// next one can begin when the returned file is dropped. `None` when locking is not possible there.
fn creation_lock(git_directory: &Path, limit: Duration) -> Result<Option<File>, WorktreeError> {
    let path = git_directory.join("bcode-worktree-create.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        // Another user may have made it. Reading is enough for the lock.
        .or_else(|_| File::open(&path));
    let Ok(file) = file else {
        return Ok(None);
    };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::Error(_)) => return Ok(None),
            Err(TryLockError::WouldBlock) if started.elapsed() >= limit => {
                return Err(WorktreeError::CreationBusy);
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Have Git create the worktree. Returns whether its `post-checkout` hook failed. Git reports that
/// like a failed creation, but removes the worktree again after every failure before the hook.
///
/// Creations in one repository wait for each other. Otherwise the second of two with the same path
/// would take the worktree of the first for its own.
fn add_worktree(
    repo: &worktree_setup_git::Repository,
    cwd: &Path,
    path: &Path,
    options: &WorktreeCreateOptions,
) -> Result<bool, WorktreeError> {
    let _lock = creation_lock(repo.commondir(), CREATION_WAIT)?;
    let was_there = validate_registered_worktree(cwd, path).is_ok();
    match setup_create_worktree(repo, path, options) {
        Ok(()) => Ok(false),
        Err(_)
            if !was_there
                && validate_registered_worktree(cwd, path).is_ok()
                && has_checkout_hook(path) =>
        {
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}

/// Whether Git runs a `post-checkout` hook in `worktree`. A relative `core.hooksPath` starts there.
fn has_checkout_hook(worktree: &Path) -> bool {
    run_git(
        worktree,
        &["rev-parse", "--git-path", "hooks/post-checkout"],
    )
    .is_some_and(|hook| worktree.join(hook).is_file())
}

/// Directory under which [`create_worktree`] places a new worktree without an explicit path.
///
/// For the repository discovered from `cwd`, this is the configured `worktree.root` resolved
/// against the repository's main worktree. The directory may not exist yet.
///
/// # Errors
///
/// Returns an error when repository discovery or worktree listing fails.
pub fn configured_root(config: &BcodeConfig, cwd: &Path) -> Result<PathBuf, WorktreeError> {
    let repo = discover_repo(cwd)?;
    let current_repo_root = get_repo_root(&repo)?;
    let repo_root = main_repo_root(&repo, &current_repo_root)?;
    Ok(configured_worktree_root(config, &repo_root))
}

/// The repository's main worktree, or `current_repo_root` when none is listed as main.
fn main_repo_root(
    repo: &worktree_setup_git::Repository,
    current_repo_root: &Path,
) -> Result<PathBuf, WorktreeError> {
    Ok(get_worktrees(repo)?
        .into_iter()
        .find(|worktree| worktree.is_main)
        .map_or_else(|| current_repo_root.to_path_buf(), |worktree| worktree.path))
}

/// A linked worktree that can be removed, found by [`find_removal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRemoval {
    cwd: PathBuf,
    requested: PathBuf,
    /// The registered path. Removal acts on it, not on the text that matched it.
    registered: PathBuf,
    /// Git's name for the registration when the directory does not exist any more.
    gone: Option<String>,
}

impl WorktreeRemoval {
    /// The directory of the worktree, with symbolic links resolved.
    #[must_use]
    pub fn directory(&self) -> PathBuf {
        resolved(&self.registered)
    }

    /// Whether the directory is already gone, so that only the registration is left to remove.
    #[must_use]
    pub const fn is_gone(&self) -> bool {
        self.gone.is_some()
    }

    /// Refuse to lose work: unfinished Git operations such as a merge, rebase or bisect, dirty
    /// (including ignored) or unverifiable files, and a HEAD that no branch, tag or
    /// remote-tracking ref retains. Retention protects the contribution; it does not assert
    /// integration or verification. No files are checked when the directory is gone.
    ///
    /// # Errors
    ///
    /// Returns an error when work could be lost, or this cannot be ruled out.
    pub fn check_work(&self) -> Result<(), WorktreeError> {
        if let Some(name) = &self.gone {
            let git_directory = discover_repo(&self.cwd)?
                .commondir()
                .join("worktrees")
                .join(name);
            if PENDING_OPERATIONS
                .iter()
                .any(|marker| git_directory.join(marker).try_exists().unwrap_or(true))
            {
                return Err(RemoveRefusal::UnfinishedOperation.into());
            }
            if !head_is_retained(&self.cwd, &format!("worktrees/{name}/HEAD")) {
                return Err(RemoveRefusal::HeadNotRetained.into());
            }
            return Ok(());
        }
        if worktree_has_pending_operation(&self.registered) {
            return Err(RemoveRefusal::UnfinishedOperation.into());
        }
        if worktree_is_dirty(&self.registered) {
            return Err(RemoveRefusal::UncommittedWork.into());
        }
        // Detached worker commits have no branch retained by removal. Require a
        // durable ref containing HEAD before discarding the checkout; do not count
        // another worktree's HEAD or reflog as retained contribution ownership.
        if !head_is_retained(&self.registered, "HEAD") {
            return Err(RemoveRefusal::HeadNotRetained.into());
        }
        Ok(())
    }

    /// Remove the worktree without deleting its branch, and without [`Self::check_work`].
    ///
    /// # Errors
    ///
    /// Returns an error when repository discovery or the removal fails. Without `force`, Git
    /// itself still refuses modified files.
    pub fn remove(self, force: bool) -> Result<WorktreeRemoveResponse, WorktreeError> {
        let repo = discover_repo(&self.cwd)?;
        setup_remove_worktree(&repo, &self.registered, force)?;
        Ok(WorktreeRemoveResponse {
            path: self.requested,
            idle_sessions: Vec::new(),
            unreadable_sessions: Vec::new(),
        })
    }
}

/// The Git directory that all worktrees of the repository around `cwd` share.
///
/// # Errors
///
/// Returns an error when `cwd` is in no repository.
pub fn repository_directory(cwd: &Path) -> Result<PathBuf, WorktreeError> {
    Ok(resolved(discover_repo(cwd)?.commondir()))
}

/// Find the linked worktree at `path` in the repository discovered from `cwd`, to remove it.
///
/// # Errors
///
/// Returns an error when `cwd` or `path` is relative, repository discovery or listing fails, or
/// the target is not a registered worktree or is the main worktree.
pub fn find_removal(cwd: &Path, path: &Path) -> Result<WorktreeRemoval, WorktreeError> {
    require_absolute(cwd)?;
    require_absolute(path)?;
    let repo = discover_repo(cwd)?;
    let target = resolved(path);
    let removal = |registered, gone| WorktreeRemoval {
        cwd: cwd.to_path_buf(),
        requested: path.to_path_buf(),
        registered,
        gone,
    };
    if let Some(gone) = gone_worktree(&repo, &target)? {
        return Ok(removal(gone.path, Some(gone.name)));
    }
    let worktree = list_worktrees(cwd)?
        .worktrees
        .into_iter()
        .find(|worktree| {
            worktree
                .path
                .canonicalize()
                .unwrap_or_else(|_| worktree.path.clone())
                == target
        })
        .ok_or(RemoveRefusal::NotRegistered)?;
    if worktree.is_main {
        return Err(RemoveRefusal::MainWorktree.into());
    }
    Ok(removal(worktree.path, None))
}

/// Remove a registered worktree without deleting its branch.
///
/// Without `force`, refuses what [`WorktreeRemoval::check_work`] refuses. When the directory of a
/// registered worktree is already gone, this removes the registration.
///
/// This knows nothing of Bcode sessions. The daemon's removal checks them first; use that one
/// wherever sessions can exist.
///
/// # Errors
///
/// Returns an error when [`find_removal`] does, when removal fails, or when safe removal cannot
/// be established without explicit force.
pub fn remove_worktree(
    cwd: &Path,
    path: &Path,
    force: bool,
) -> Result<WorktreeRemoveResponse, WorktreeError> {
    let removal = find_removal(cwd, path)?;
    if !force {
        removal.check_work()?;
    }
    removal.remove(force)
}

/// `path` with symbolic links resolved. The last component need not exist.
fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        path.parent()
            .zip(path.file_name())
            .and_then(|(parent, name)| Some(parent.canonicalize().ok()?.join(name)))
            .unwrap_or_else(|| path.to_path_buf())
    })
}

/// A registered worktree whose directory does not exist, which [`list_worktrees`] leaves out.
struct GoneWorktree {
    /// Git's name for the registration.
    name: String,
    path: PathBuf,
}

/// The registration at `target` when nothing exists there any more.
fn gone_worktree(
    repo: &worktree_setup_git::Repository,
    target: &Path,
) -> Result<Option<GoneWorktree>, WorktreeError> {
    if target.symlink_metadata().is_ok() || target.try_exists()? {
        return Ok(None);
    }
    let names = repo
        .worktrees()
        .map_err(worktree_setup_git::GitError::WorktreeListError)?;
    Ok(names.iter().flatten().find_map(|name| {
        let path = repo.find_worktree(name).ok()?.path().to_path_buf();
        (resolved(&path) == target).then(|| GoneWorktree {
            name: name.to_owned(),
            path,
        })
    }))
}

/// Highest suffix tried for a unique name.
const MAX_NAME_SUFFIX: u32 = 1000;

/// `slug`, or the first `slug-N` whose derived path and branch are both free.
fn free_slug(
    config: &BcodeConfig,
    repo: &worktree_setup_git::Repository,
    repo_root: &Path,
    slug: &str,
    detach: bool,
) -> Result<String, WorktreeError> {
    let branches: std::collections::BTreeSet<String> =
        worktree_setup_git::get_local_branches(repo)?
            .into_iter()
            .collect();
    let registered: Vec<PathBuf> = get_worktrees(repo)?
        .into_iter()
        .map(|worktree| worktree.path)
        .collect();
    let root = configured_worktree_root(config, repo_root);
    for suffix in 1..=MAX_NAME_SUFFIX {
        let candidate = if suffix == 1 {
            slug.to_owned()
        } else {
            format!("{slug}-{suffix}")
        };
        let path = root.join(&candidate);
        let branch = format!("{}{candidate}", config.worktree.branch_prefix);
        let taken =
            path.exists() || registered.contains(&path) || (!detach && branches.contains(&branch));
        if !taken {
            return Ok(candidate);
        }
    }
    Err(WorktreeError::InvalidRequest(format!(
        "no free worktree name for {slug}"
    )))
}

fn validate_create_request(request: &WorktreeCreateRequest) -> Result<(), WorktreeError> {
    if let Some(path) = &request.path {
        require_absolute(path)?;
    }
    if request.name.trim().is_empty() {
        return Err(WorktreeError::InvalidRequest(
            "worktree name must not be empty".to_string(),
        ));
    }
    if request.detach && (request.branch.is_some() || request.new_branch.is_some()) {
        return Err(WorktreeError::InvalidRequest(
            "detached worktrees cannot also specify a branch".to_string(),
        ));
    }
    if request.branch.is_some() && request.new_branch.is_some() {
        return Err(WorktreeError::InvalidRequest(
            "choose either branch or new_branch, not both".to_string(),
        ));
    }
    // `git worktree add` would read it as an option: `-Bname` resets the branch `name`. No branch
    // can have such a name.
    if let Some(branch) = &request.branch
        && branch.starts_with('-')
    {
        return Err(WorktreeError::InvalidRequest(format!(
            "{branch:?} is not a branch name"
        )));
    }
    Ok(())
}

fn configured_worktree_root(config: &BcodeConfig, repo_root: &Path) -> PathBuf {
    resolve_path(repo_root, &config.worktree.root)
}

fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn requested_branch(
    config: &BcodeConfig,
    request: &WorktreeCreateRequest,
    slug: &str,
) -> Option<String> {
    if request.detach {
        None
    } else {
        request.branch.clone().or_else(|| {
            request
                .new_branch
                .clone()
                .or_else(|| Some(format!("{}{}", config.worktree.branch_prefix, slug)))
        })
    }
}

fn branch_ref_for_create(
    request: &WorktreeCreateRequest,
    branch: Option<&str>,
    base_ref: WorktreeBaseRef,
    cwd: &Path,
    repo_root: &Path,
) -> Result<Option<String>, WorktreeError> {
    if let Some(revision) = request.revision.as_deref() {
        if request.branch.is_some() || request.base_ref.is_some() {
            return Err(WorktreeError::InvalidRequest(
                "revision cannot be combined with branch or base_ref".to_string(),
            ));
        }
        return revision_commit(cwd, revision).map(Some);
    }
    if request.branch.is_some() {
        return Ok(branch.map(ToString::to_string));
    }
    // Detachment controls branch ownership, not the selected base commit.
    match base_ref {
        WorktreeBaseRef::Head => current_head_ref(cwd).map(Some),
        WorktreeBaseRef::DefaultBranch => Ok(Some(default_branch_ref(repo_root)?)),
        WorktreeBaseRef::Auto => default_branch_ref(repo_root).map_or_else(
            |_| current_head_ref(cwd).map(Some),
            |default_branch| Ok(Some(default_branch)),
        ),
    }
}

fn default_branch_ref(repo_root: &Path) -> Result<String, WorktreeError> {
    discover_repo(repo_root)?;
    run_git(
        repo_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|branch| branch.trim_start_matches("origin/").to_string())
    .or_else(|| run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]))
    .ok_or_else(|| {
        WorktreeError::InvalidRequest("default branch could not be resolved".to_string())
    })
}

/// The commit `revision` names now, so a ref that moves later does not change the worktree.
fn revision_commit(cwd: &Path, revision: &str) -> Result<String, WorktreeError> {
    let commit = format!("{revision}^{{commit}}");
    run_git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
    )
    .ok_or_else(|| {
        WorktreeError::InvalidRequest(format!(
            "revision {revision:?} does not name a commit in this repository"
        ))
    })
}

fn current_head_ref(cwd: &Path) -> Result<String, WorktreeError> {
    // Resolve the invoking checkout, including detached linked worktrees. Passing
    // no ref delegates base selection to another repository handle's HEAD; passing
    // a branch name allows that ref to move between selection and creation.
    run_git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"]).ok_or_else(|| {
        WorktreeError::InvalidRequest("current HEAD commit could not be resolved".to_string())
    })
}

/// Files in a worktree's Git directory that exist while an operation is unfinished.
const PENDING_OPERATIONS: [&str; 7] = [
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "MERGE_HEAD",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "BISECT_START",
];

fn worktree_has_pending_operation(cwd: &Path) -> bool {
    // A resolved conflict can leave a clean index while sequencer/rebase state
    // still owns recovery instructions. Resolve paths through Git: linked
    // worktrees have private operation state, not a local .git directory.
    PENDING_OPERATIONS.iter().any(|marker| {
        run_git(cwd, &["rev-parse", "--git-path", marker])
            .is_none_or(|path| cwd.join(path).try_exists().unwrap_or(true))
    })
}

fn worktree_is_dirty(cwd: &Path) -> bool {
    // Cleanup must fail closed: an unavailable status is not evidence that user
    // work is absent. Include ignored files and override status configuration so
    // generated artifacts and untracked contributions are not silently deleted.
    run_git(
        cwd,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ],
    )
    .is_none_or(|status| !status.trim().is_empty())
}

/// Whether a branch or tag contains `head`, a revision that Git reads in `cwd`.
fn head_is_retained(cwd: &Path, head: &str) -> bool {
    run_git(
        cwd,
        &[
            "for-each-ref",
            &format!("--contains={head}"),
            "--format=%(refname)",
            "--count=1",
            "refs/heads/",
            "refs/tags/",
            "refs/remotes/",
        ],
    )
    .is_some_and(|refs| !refs.is_empty())
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

const DIRENV_NOT_ALLOWED: &str = "direnv_allow is enabled, but the .envrc of the new worktree was \
    not allowed: it is neither a file inside the worktree nor a link to the .envrc of the main \
    worktree. Check it, then run `direnv allow` in the worktree.";

/// What the `.envrc` of a new worktree is.
#[derive(Debug, PartialEq, Eq)]
enum DirenvFile {
    /// There is none.
    Missing,
    /// A file that belongs to the repository, at this path in the worktree.
    Trusted(PathBuf),
    /// A link to somewhere else, or no readable file.
    Elsewhere,
}

/// Classify the `.envrc` of `worktree`. Directories above are not searched.
///
/// A link is trusted when it stays inside the worktree or names the `.envrc` of `main_worktree`,
/// which is how setup shares an ignored one. Any other link could lead to a file that has nothing
/// to do with the repository.
fn direnv_file_in(worktree: &Path, main_worktree: &Path) -> DirenvFile {
    let envrc = worktree.join(".envrc");
    if envrc.symlink_metadata().is_err() {
        return DirenvFile::Missing;
    }
    let is_inside = || {
        envrc
            .canonicalize()
            .ok()
            .zip(worktree.canonicalize().ok())
            .is_some_and(|(target, worktree)| target.starts_with(worktree))
    };
    let links_to_main = || {
        envrc.read_link().is_ok_and(|link| {
            let link = worktree.join(link);
            link.file_name() == envrc.file_name()
                && link
                    .parent()
                    .and_then(|parent| parent.canonicalize().ok())
                    .zip(main_worktree.canonicalize().ok())
                    .is_some_and(|(parent, main)| parent == main)
        })
    };
    if envrc.is_file() && (is_inside() || links_to_main()) {
        DirenvFile::Trusted(envrc)
    } else {
        DirenvFile::Elsewhere
    }
}

/// Run `direnv allow`. The error is the warning to show; like every warning it holds no program
/// output and no path, because it can cross public boundaries.
fn allow_direnv(direnv: &str, worktree: &Path, envrc: &Path) -> Result<(), String> {
    let status = Command::new(direnv)
        .arg("allow")
        .arg(envrc)
        .current_dir(worktree)
        .output()
        .map(|output| output.status);
    let (reason, remedy) = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => (
            format!("`direnv allow` failed with {status}"),
            "Run `direnv allow` in the worktree to see why.",
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => (
            "direnv is not installed".to_owned(),
            "Install direnv, then run `direnv allow` in the worktree.",
        ),
        Err(error) => (
            format!("direnv could not be started: {}", error.kind()),
            "Run `direnv allow` in the worktree once it works.",
        ),
    };
    Err(format!(
        "direnv_allow is enabled, but the .envrc of the new worktree was not allowed: {reason}. \
         {remedy}"
    ))
}

/// Apply the repository's setup to the worktree at `path`, up to the first step that fails.
///
/// The error says which step failed and why, without program output and absolute paths.
fn apply_setup(
    repo: &worktree_setup_git::Repository,
    config: &BcodeConfig,
    repo_root: &Path,
    path: &Path,
) -> Result<(), String> {
    let loaded = load_setup_configs(repo, repo_root, path, config.worktree.setup.config_source)?;
    if loaded.is_empty() {
        return Ok(());
    }
    let selected = if let Some(profile) = config.worktree.setup.profile.as_deref() {
        let profile_names = vec![profile.to_string()];
        let resolved = resolve_profiles(&profile_names, &loaded, repo_root)
            .map_err(|_| format!("the setup profile `{profile}` could not be resolved"))?;
        resolved
            .config_indices
            .into_iter()
            .filter_map(|index| loaded.get(index))
            .collect::<Vec<_>>()
    } else {
        loaded.iter().collect::<Vec<_>>()
    };
    for loaded_config in selected {
        let options = worktree_setup_operations::ApplyConfigOptions {
            copy_unstaged: None,
            overwrite_existing: false,
            allow_path_escape: loaded_config.config.allow_path_escape.unwrap_or(false),
        };
        worktree_setup_operations::apply_config(loaded_config, repo_root, path, &options).map_err(
            |error| {
                format!(
                    "the files that `{}` names could not all be copied or linked: {}",
                    loaded_config.relative_path,
                    file_operation_failure(&error, repo_root, path)
                )
            },
        )?;
        for (index, command) in loaded_config.config.post_setup.iter().enumerate() {
            run_setup_command(path, command).map_err(|reason| {
                format!(
                    "`postSetup` command {} of `{}` {reason}",
                    index + 1,
                    loaded_config.relative_path
                )
            })?;
        }
    }
    Ok(())
}

/// Discover and load each setup file once, ignoring other linked worktrees (registered or moved).
///
/// Under [`WorktreeSetupConfigSource::Main`], only setup files in the main worktree are loaded;
/// files present only in the new worktree are ignored. Under
/// [`WorktreeSetupConfigSource::NewWorktree`], setup files in the new worktree are also loaded
/// and replace main-worktree files at the same relative path, with their directory rebased onto
/// `repo_root` so relative `copy`, `symlinks`, and profile paths resolve against the main and
/// target worktrees.
fn load_setup_configs(
    repo: &worktree_setup_git::Repository,
    repo_root: &Path,
    path: &Path,
    config_source: WorktreeSetupConfigSource,
) -> Result<Vec<worktree_setup_config::LoadedConfig>, String> {
    let discover = |dir| {
        discover_configs(dir)
            .map_err(|_| "the setup configuration files could not be searched for".to_owned())
    };
    let main_files = discover(repo_root)?;
    let branch_files = if config_source == WorktreeSetupConfigSource::NewWorktree {
        discover(path)?
    } else {
        Vec::new()
    };
    if main_files.is_empty() && branch_files.is_empty() {
        return Ok(Vec::new());
    }
    let registered: Vec<PathBuf> = repo
        .worktrees()
        .map_err(|_| "the repository's worktrees could not be inspected".to_owned())?
        .iter()
        .flatten()
        .filter_map(|name| repo.find_worktree(name).ok())
        .map(|worktree| resolved(worktree.path()))
        .collect();
    let worktrees_dir = resolved(&repo.commondir().join("worktrees"));
    let mut selected_files = BTreeMap::new();
    for config_path in main_files {
        if !is_in_linked_worktree(&config_path, repo_root, &registered, &worktrees_dir)
            && let Ok(relative) = config_path.strip_prefix(repo_root)
        {
            selected_files.insert(relative.to_path_buf(), (config_path, repo_root));
        }
    }
    for config_path in branch_files {
        if let Ok(relative) = config_path.strip_prefix(path) {
            selected_files.insert(relative.to_path_buf(), (config_path, path));
        }
    }
    selected_files
        .into_iter()
        .map(|(relative, (config_path, root))| {
            let mut loaded_config = load_config(&config_path, root).map_err(|_| {
                // The parser's own text can quote the file.
                format!("the setup file `{}` could not be read", relative.display())
            })?;
            if root != repo_root {
                loaded_config.config_dir = relative
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .map_or_else(|| repo_root.to_path_buf(), |dir| repo_root.join(dir));
            }
            Ok(loaded_config)
        })
        .collect()
}

/// Whether `file` below `main_worktree` belongs to a linked worktree (registered or moved).
fn is_in_linked_worktree(
    file: &Path,
    main_worktree: &Path,
    registered: &[PathBuf],
    worktrees_dir: &Path,
) -> bool {
    let resolved_file = resolved(file);
    registered
        .iter()
        .any(|worktree| resolved_file.starts_with(worktree))
        || file
            .ancestors()
            .skip(1)
            .take_while(|directory| *directory != main_worktree)
            .any(|directory| is_linked_worktree(directory, worktrees_dir))
}

/// Whether `directory` is the top of a linked worktree. Its `.git` is a file naming a directory
/// directly below `<commondir>/worktrees`; that of a submodule names one below `modules`.
fn is_linked_worktree(directory: &Path, worktrees_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(directory.join(".git")) else {
        return false;
    };
    let Some(gitdir) = text.strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    let gitdir = Path::new(gitdir);
    resolved(&directory.join(gitdir)).parent() == Some(worktrees_dir)
        || gitdir
            .parent()
            .is_some_and(|parent| parent.ends_with(".git/worktrees"))
}

/// Why copying or linking files failed. Names the file only by its path in a worktree.
fn file_operation_failure(error: &OperationError, repo_root: &Path, worktree: &Path) -> String {
    let (file, cause) = match error {
        OperationError::IoError { path, source } => (Some(path), source.kind().to_string()),
        OperationError::SymlinkError { target, error, .. }
        | OperationError::CopyError { target, error, .. } => {
            (Some(target), error.kind().to_string())
        }
        OperationError::CopyStrategyConflict { target, .. } => {
            (Some(target), "conflicting copy strategies".to_owned())
        }
        OperationError::GitError(_) => (None, "a Git operation failed".to_owned()),
        OperationError::CopyModuleError(_) => (None, "copying failed".to_owned()),
    };
    // The worktree usually lies inside the repository, so its own prefix comes first.
    file.and_then(|file| {
        file.strip_prefix(worktree)
            .or_else(|_| file.strip_prefix(repo_root))
            .ok()
    })
    .map_or_else(
        || cause.clone(),
        |file| format!("{cause} (`{}`)", file.display()),
    )
}

/// Run one `postSetup` command. The error says how it failed, but quotes neither the command nor its
/// output, which could contain secrets.
fn run_setup_command(cwd: &Path, command: &str) -> Result<(), String> {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut process = Command::new(shell);
    process.args([flag, command]).current_dir(cwd);
    // The daemon has those of the client that started it, which need not be the one that asks.
    for name in bcode_config::SELECTION_VARIABLES {
        process.env_remove(name);
    }
    Err(match process.output() {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) if output.status.code() == Some(127) => {
            missing_program(command, &String::from_utf8_lossy(&output.stderr)).map_or_else(
                || "failed because a program that it runs was not found".to_owned(),
                |program| format!("failed because `{program}` is not installed"),
            )
        }
        Ok(output) => format!(
            "failed with {}; run it in the worktree to see why",
            output.status
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            format!("could not run because `{shell}` is not installed")
        }
        Err(error) => format!("could not be started: {}", error.kind()),
    })
}

/// The program that a POSIX shell reports as not found on the last line of its `stderr`. It must be
/// a plain name that is a word of `command`, so nothing else that was printed is taken for one.
fn missing_program<'a>(command: &str, stderr: &'a str) -> Option<&'a str> {
    let line = stderr.trim_end().lines().next_back()?;
    let line = line
        .strip_suffix(": command not found")
        .or_else(|| line.strip_suffix(": not found"))?;
    let program = line.rsplit(": ").next()?;
    let not_in_name = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'));
    let named = !program.is_empty() && command.split(not_in_name).any(|word| word == program);
    named.then_some(program)
}

const fn base_ref_from_config(config: WorktreeBaseRefConfig) -> WorktreeBaseRef {
    match config {
        WorktreeBaseRefConfig::Auto => WorktreeBaseRef::Auto,
        WorktreeBaseRefConfig::DefaultBranch => WorktreeBaseRef::DefaultBranch,
        WorktreeBaseRefConfig::Head => WorktreeBaseRef::Head,
    }
}

/// Longest slug taken from a name as it is. File systems and Git limit a name to 255 bytes, which
/// must also hold a `free_slug` suffix and Git's `.lock`.
const MAX_SLUG_BYTES: usize = 200;

/// One directory and branch name component for `value`: never empty, never `.` or `..`, without a
/// path separator, and valid in a Git ref.
///
/// ASCII letters, digits, `-`, `_` and `.` are kept, anything else becomes `-`. When that loses
/// what tells names apart, because a letter was replaced, nothing was left or the name is too
/// long, a digest of the name is added, so different names stay different and the same name keeps
/// giving the same slug.
fn slugify(value: &str) -> String {
    let value = value.trim();
    let mut slug = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if matches!(character, '-' | '_') || character == '.' && !slug.ends_with('.') {
            slug.push(character);
        } else if character != '.' && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    // Git refuses components that start or end with a dot or end in `.lock`.
    let mut slug = slug.trim_matches(['-', '.']).to_owned();
    if let Some(stem) = slug.strip_suffix(".lock") {
        slug = format!("{stem}-lock");
    }
    let lost_letters = value
        .chars()
        .any(|character| !character.is_ascii() && character.is_alphanumeric());
    if !slug.is_empty() && !lost_letters && slug.len() <= MAX_SLUG_BYTES {
        return slug;
    }
    slug.truncate(MAX_SLUG_BYTES);
    let stem = match slug.trim_end_matches(['-', '.']) {
        "" => "worktree",
        stem => stem,
    };
    let digest = hex::encode(&Sha256::digest(value.as_bytes())[..4]);
    format!("{stem}-{digest}")
}

#[cfg(test)]
mod tests {
    use super::{
        DirenvFile, create_worktree, direnv_file_in, list_worktrees, remove_worktree, slugify,
        validate_registered_worktree,
    };
    use bcode_worktree_models::WorktreeCreateRequest;
    use std::path::Path;
    use std::process::Command;
    use tempfile::TempDir;

    struct TempRepo {
        _temp: TempDir,
        root: std::path::PathBuf,
    }

    impl TempRepo {
        fn init() -> Self {
            let temp = tempfile::tempdir().expect("temp dir should be created");
            run(temp.path(), &["init", "--initial-branch", "main"]);
            run(temp.path(), &["config", "user.email", "bcode@example.test"]);
            run(temp.path(), &["config", "user.name", "Bcode Test"]);
            std::fs::write(temp.path().join("README.md"), "test\n")
                .expect("readme should be written");
            run(temp.path(), &["add", "README.md"]);
            run(temp.path(), &["commit", "-m", "initial"]);
            Self {
                root: temp.path().to_path_buf(),
                _temp: temp,
            }
        }
    }

    fn run(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn create_request(name: &str) -> WorktreeCreateRequest {
        WorktreeCreateRequest {
            name: name.to_string(),
            cwd: None,
            path: None,
            branch: None,
            new_branch: None,
            base_ref: None,
            revision: None,
            detach: false,
            force: false,
            attach_session_id: None,
            new_session: false,
            no_setup: true,
            unique_name: false,
        }
    }

    #[test]
    fn cleanup_preserves_clean_but_unfinished_conflict_recovery() {
        let repo = TempRepo::init();
        let workspaces = tempfile::tempdir().unwrap();
        let worker = workspaces.path().join("worker");
        run(
            &repo.root,
            &["worktree", "add", "-b", "worker", worker.to_str().unwrap()],
        );
        std::fs::write(worker.join("README.md"), "worker contribution\n").unwrap();
        run(&worker, &["commit", "-am", "worker contribution"]);
        let contribution = super::current_head_ref(&worker).unwrap();
        std::fs::write(repo.root.join("README.md"), "integration change\n").unwrap();
        run(&repo.root, &["commit", "-am", "integration change"]);
        // Existing user work stays outside the isolated integration checkout.
        std::fs::write(repo.root.join("user.txt"), "keep me\n").unwrap();
        let integration = workspaces.path().join("integration");
        run(
            &repo.root,
            &[
                "worktree",
                "add",
                "-b",
                "integration",
                integration.to_str().unwrap(),
            ],
        );
        let pick = Command::new("git")
            .args(["cherry-pick", &contribution])
            .current_dir(&integration)
            .output()
            .unwrap();
        assert!(!pick.status.success());
        assert!(remove_worktree(&repo.root, &integration, false).is_err());
        // Resolving to the current contents yields an empty pick: status is
        // clean, but removing now would silently discard the pending decision.
        run(&integration, &["checkout", "--ours", "README.md"]);
        run(&integration, &["add", "README.md"]);
        assert!(!super::worktree_is_dirty(&integration));
        let error = remove_worktree(&repo.root, &integration, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unfinished or unverifiable Git operation")
        );
        // Recovery is explicit; cleanup never decides to discard a contribution.
        run(&integration, &["cherry-pick", "--abort"]);
        remove_worktree(&repo.root, &integration, false).unwrap();
        assert_eq!(super::current_head_ref(&worker).unwrap(), contribution);
        assert_eq!(
            std::fs::read_to_string(worker.join("README.md")).unwrap(),
            "worker contribution\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("user.txt")).unwrap(),
            "keep me\n"
        );
    }

    #[test]
    fn slugify_normalizes_task_names() {
        assert_eq!(slugify("Feature Auth"), "feature-auth");
        assert_eq!(slugify(" fix:issue!! "), "fix-issue");
        assert_eq!(slugify("v1.2_rc"), "v1.2_rc");
        assert_eq!(slugify("src/a..b.lock"), "src-a.b-lock");
        assert_eq!(slugify("fix – auth"), "fix-auth");
    }

    #[test]
    fn every_name_gets_its_own_worktree_below_the_root() {
        let repo = TempRepo::init();
        let config = bcode_config::BcodeConfig::default();
        let root = super::configured_root(&config, &repo.root).expect("root");
        let long = "long ".repeat(100);
        let longer = format!("{long}er");
        let names = [
            "修正",
            "設定",
            "修正 auth",
            "設定 auth",
            "auth",
            "café",
            "🙂",
            "---",
            ".",
            "..",
            "../..",
            "/",
            ".git",
            "a.lock",
            &long,
            &longer,
        ];
        let mut paths = std::collections::BTreeSet::new();
        for name in names {
            let created = create_worktree(&config, &create_request(name), &repo.root)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(created.path.parent(), Some(root.as_path()), "{name}");
            assert!(created.path.file_name().is_some(), "{name}");
            assert!(created.path.join("README.md").is_file(), "{name}");
            assert!(paths.insert(created.path), "{name} shares a directory");
        }
        assert!(!root.join(".git").exists());
    }

    #[test]
    fn list_worktrees_includes_main_worktree() {
        let repo = TempRepo::init();

        let response = list_worktrees(&repo.root).expect("worktrees should list");

        assert_eq!(
            response
                .repo_root
                .canonicalize()
                .expect("repo root canonical"),
            repo.root.canonicalize().expect("temp root canonical")
        );
        assert!(response.worktrees.iter().any(|worktree| worktree.is_main));
    }

    #[test]
    fn head_base_preserves_detached_linked_checkout_provenance() {
        let repo = TempRepo::init();
        let workspaces = tempfile::tempdir().expect("workspace root");
        let source = workspaces.path().join("source");
        run(
            &repo.root,
            &["worktree", "add", "--detach", source.to_str().unwrap()],
        );
        std::fs::write(source.join("contribution.txt"), "worker contribution\n").unwrap();
        run(&source, &["add", "contribution.txt"]);
        run(&source, &["commit", "-m", "detached contribution"]);
        let expected = super::current_head_ref(&source).unwrap();
        assert_ne!(expected, super::current_head_ref(&repo.root).unwrap());
        // Uncommitted user work must neither be lost nor implicitly copied.
        std::fs::write(source.join("user.txt"), "uncommitted\n").unwrap();
        for detached in [false, true] {
            let mut request = create_request(if detached { "detached" } else { "branched" });
            request.path = Some(workspaces.path().join(&request.name));
            request.base_ref = Some(bcode_worktree_models::WorktreeBaseRef::Head);
            request.detach = detached;
            request.no_setup = true;
            let response =
                create_worktree(&bcode_config::BcodeConfig::default(), &request, &source)
                    .expect("create from exact detached source HEAD");
            assert_eq!(super::current_head_ref(&response.path).unwrap(), expected);
            assert_eq!(
                std::fs::read_to_string(response.path.join("contribution.txt")).unwrap(),
                "worker contribution\n"
            );
            assert!(!response.path.join("user.txt").exists());
        }
        assert_eq!(
            std::fs::read_to_string(source.join("user.txt")).unwrap(),
            "uncommitted\n"
        );
    }

    #[test]
    fn revision_starts_the_worktree_at_that_commit() {
        let repo = TempRepo::init();
        let workspaces = tempfile::tempdir().expect("workspace root");
        let first = super::current_head_ref(&repo.root).unwrap();
        run(&repo.root, &["tag", "-a", "v1", "-m", "first"]);
        std::fs::write(repo.root.join("README.md"), "later\n").unwrap();
        run(&repo.root, &["commit", "-am", "later"]);
        assert_ne!(super::current_head_ref(&repo.root).unwrap(), first);
        let create = |request: &WorktreeCreateRequest| {
            create_worktree(&bcode_config::BcodeConfig::default(), request, &repo.root)
        };
        for (name, revision, detach) in [
            ("by-hash", &first[..10], true),
            ("by-tag", "v1", true),
            ("on-branch", "HEAD~1", false),
        ] {
            let mut request = create_request(name);
            request.path = Some(workspaces.path().join(name));
            request.revision = Some(revision.to_owned());
            request.detach = detach;
            let response = create(&request).expect("create at the revision");
            assert_eq!(super::current_head_ref(&response.path).unwrap(), first);
            assert_eq!(response.created_branch, !detach);
        }

        let refused = |change: &dyn Fn(&mut WorktreeCreateRequest)| {
            let mut request = create_request("refused");
            request.path = Some(workspaces.path().join("refused"));
            request.revision = Some("v1".to_owned());
            change(&mut request);
            let message = create(&request).expect_err("refused").to_string();
            assert!(!workspaces.path().join("refused").exists());
            message
        };
        let missing = refused(&|request| request.revision = Some("no-such-commit".to_owned()));
        assert!(missing.contains("no-such-commit"), "{missing}");
        refused(&|request| request.revision = Some("--all".to_owned()));
        refused(&|request| request.branch = Some("v1".to_owned()));
        refused(&|request| {
            request.base_ref = Some(bcode_worktree_models::WorktreeBaseRef::Head);
        });
    }

    #[test]
    fn head_base_is_pinned_before_source_branch_moves() {
        let repo = TempRepo::init();
        let mut request = create_request("pinned");
        request.base_ref = Some(bcode_worktree_models::WorktreeBaseRef::Head);
        let pinned = super::branch_ref_for_create(
            &request,
            Some("pinned"),
            bcode_worktree_models::WorktreeBaseRef::Head,
            &repo.root,
            &repo.root,
        )
        .unwrap()
        .unwrap();
        run(&repo.root, &["commit", "--allow-empty", "-m", "advance"]);
        assert_ne!(pinned, super::current_head_ref(&repo.root).unwrap());
        let destination = tempfile::tempdir().unwrap();
        let checkout = destination.path().join("pinned");
        run(
            &repo.root,
            &[
                "worktree",
                "add",
                "--detach",
                checkout.to_str().unwrap(),
                &pinned,
            ],
        );
        assert_eq!(super::current_head_ref(&checkout).unwrap(), pinned);
    }

    #[test]
    fn dirty_source_and_conflicting_contributions_remain_recoverable() {
        let repo = TempRepo::init();
        let workspaces = tempfile::tempdir().unwrap();
        std::fs::write(repo.root.join("README.md"), "user draft\n").unwrap();
        std::fs::write(repo.root.join("notes.txt"), "user notes\n").unwrap();
        let base = super::current_head_ref(&repo.root).unwrap();
        let create = |name: &str| {
            let mut request = create_request(name);
            request.path = Some(workspaces.path().join(name));
            request.base_ref = Some(bcode_worktree_models::WorktreeBaseRef::Head);
            create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root).unwrap()
        };
        let first = create("first");
        let second = create("second");
        let target = create("integration");
        let mut historical = serde_json::to_value(&target).unwrap();
        historical.as_object_mut().unwrap().remove("provenance");
        let historical: bcode_worktree_models::WorktreeCreateResponse =
            serde_json::from_value(historical).unwrap();
        assert!(historical.provenance.is_none());
        for workspace in [&first, &second, &target] {
            let provenance = workspace.provenance.as_ref().unwrap();
            assert_eq!(provenance.base_commit, base);
            assert_eq!(
                provenance.source_directory,
                repo.root.canonicalize().unwrap()
            );
            assert!(provenance.source_has_local_changes);
            assert!(!workspace.path.join("notes.txt").exists());
        }
        for (workspace, contents) in [(&first, "first\n"), (&second, "second\n")] {
            std::fs::write(workspace.path.join("README.md"), contents).unwrap();
            run(&workspace.path, &["add", "README.md"]);
            run(&workspace.path, &["commit", "-m", "contribution"]);
        }
        let first_commit = super::current_head_ref(&first.path).unwrap();
        let second_commit = super::current_head_ref(&second.path).unwrap();
        run(&target.path, &["cherry-pick", &first_commit]);
        let conflict = Command::new("git")
            .args(["cherry-pick", &second_commit])
            .current_dir(&target.path)
            .output()
            .unwrap();
        assert!(!conflict.status.success());
        assert!(remove_worktree(&repo.root, &target.path, false).is_err());
        assert_eq!(
            super::current_head_ref(&second.path).unwrap(),
            second_commit
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("README.md")).unwrap(),
            "user draft\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("notes.txt")).unwrap(),
            "user notes\n"
        );
        // Explicit resolution, not a successful worker summary, establishes the
        // combined artifact. All Git mutations here are confined to temporary repos.
        std::fs::write(target.path.join("README.md"), "first\nsecond\n").unwrap();
        run(&target.path, &["add", "README.md"]);
        run(
            &target.path,
            &["-c", "core.editor=true", "cherry-pick", "--continue"],
        );
        assert_eq!(
            std::fs::read_to_string(target.path.join("README.md")).unwrap(),
            "first\nsecond\n"
        );
        for workspace in [&first, &second, &target] {
            remove_worktree(&repo.root, &workspace.path, false).unwrap();
            assert!(!workspace.path.exists());
            assert!(
                super::run_git(
                    &repo.root,
                    &["rev-parse", "--verify", workspace.branch.as_ref().unwrap()]
                )
                .is_some()
            );
        }
    }

    #[test]
    fn head_base_rejects_unborn_checkout() {
        let repo = tempfile::tempdir().unwrap();
        run(repo.path(), &["init", "--initial-branch", "main"]);
        assert!(super::current_head_ref(repo.path()).is_err());
    }

    #[test]
    fn registered_worktree_validation_rejects_arbitrary_directory() {
        let repo = TempRepo::init();
        let arbitrary = tempfile::tempdir().expect("arbitrary directory");

        let error = validate_registered_worktree(&repo.root, arbitrary.path())
            .expect_err("unregistered directory rejected");

        assert!(error.to_string().contains("not a registered worktree"));
    }

    #[test]
    fn registered_worktree_validation_returns_canonical_identity() {
        let repo = TempRepo::init();
        let registered = validate_registered_worktree(&repo.root, &repo.root)
            .expect("main worktree is registered");

        assert_eq!(
            registered.path(),
            repo.root.canonicalize().expect("canonical root")
        );
        assert_eq!(registered.repo_root(), registered.path());
        assert!(registered.commit().is_some());
    }

    #[test]
    fn create_worktree_from_linked_worktree_resolves_paths_from_main_worktree() {
        let repo = TempRepo::init();
        let sibling_root = repo
            .root
            .parent()
            .expect("repo should have parent")
            .join(format!(
                "wt-{}",
                repo.root
                    .file_name()
                    .expect("repo should have file name")
                    .to_string_lossy()
            ));
        let leaf = sibling_root.join("leaf");
        run(
            &repo.root,
            &[
                "worktree",
                "add",
                leaf.to_str().expect("leaf path should be utf-8"),
                "-b",
                "leaf",
            ],
        );
        let mut config = bcode_config::BcodeConfig::default();
        config.worktree.root = std::path::PathBuf::from(format!(
            "../{}",
            sibling_root
                .file_name()
                .expect("sibling root should have file name")
                .to_string_lossy()
        ));
        let request = create_request("From Leaf");

        let response =
            create_worktree(&config, &request, &leaf).expect("worktree should be created");

        assert_eq!(
            response
                .path
                .canonicalize()
                .expect("response path canonical"),
            sibling_root
                .join("from-leaf")
                .canonicalize()
                .expect("expected path canonical")
        );
        assert_eq!(
            response
                .repo_root
                .canonicalize()
                .expect("repo root canonical"),
            repo.root.canonicalize().expect("temp root canonical")
        );
    }

    #[test]
    fn list_worktrees_from_linked_worktree_reports_main_repo_root() {
        let repo = TempRepo::init();
        let sibling_root = repo
            .root
            .parent()
            .expect("repo should have parent")
            .join(format!(
                "wt-{}",
                repo.root
                    .file_name()
                    .expect("repo should have file name")
                    .to_string_lossy()
            ));
        let leaf = sibling_root.join("list-leaf");
        run(
            &repo.root,
            &[
                "worktree",
                "add",
                leaf.to_str().expect("leaf path should be utf-8"),
                "-b",
                "list-leaf",
            ],
        );

        let response = list_worktrees(&leaf).expect("worktrees should list");

        assert_eq!(
            response
                .repo_root
                .canonicalize()
                .expect("repo root canonical"),
            repo.root.canonicalize().expect("temp root canonical")
        );
        assert_eq!(
            response
                .current_worktree
                .canonicalize()
                .expect("current worktree canonical"),
            leaf.canonicalize().expect("leaf canonical")
        );
    }

    #[test]
    fn unique_names_skip_taken_paths_and_leftover_branches() {
        let repo = TempRepo::init();
        let config = bcode_config::BcodeConfig::default();
        let mut request = create_request("fb-7");
        request.unique_name = true;

        let first = create_worktree(&config, &request, &repo.root).expect("first worktree");
        assert_eq!(first.branch.as_deref(), Some("bcode/fb-7"));
        let second = create_worktree(&config, &request, &repo.root).expect("second worktree");
        assert_eq!(second.branch.as_deref(), Some("bcode/fb-7-2"));
        assert!(second.path.ends_with(".bcode/worktrees/fb-7-2"));

        // Removing a worktree keeps its branch, which still takes the name.
        remove_worktree(&repo.root, &second.path, true).expect("removed");
        let third = create_worktree(&config, &request, &repo.root).expect("third worktree");
        assert_eq!(third.branch.as_deref(), Some("bcode/fb-7-3"));

        request.unique_name = false;
        assert!(
            create_worktree(&config, &request, &repo.root).is_err(),
            "without unique_name a taken name still fails"
        );
    }

    #[test]
    fn create_worktree_uses_default_path_and_branch() {
        let repo = TempRepo::init();
        let request = create_request("Feature Auth");

        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("worktree should be created");

        assert_eq!(response.branch.as_deref(), Some("bcode/feature-auth"));
        assert!(response.path.ends_with(".bcode/worktrees/feature-auth"));
        assert!(response.path.join("README.md").exists());
        let listed = list_worktrees(&repo.root).expect("worktrees should list");
        assert!(
            listed
                .worktrees
                .iter()
                .any(|worktree| worktree.path == response.path)
        );
    }

    #[test]
    fn create_worktree_applies_native_setup_config() {
        let repo = TempRepo::init();
        std::fs::write(repo.root.join(".env"), "TOKEN=test\n").expect("env should be written");
        std::fs::write(
            repo.root.join("worktree.config.toml"),
            "copy = [\".env\"]\n",
        )
        .expect("setup config should be written");
        let mut request = create_request("Setup Copy");
        request.no_setup = false;

        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("worktree should be created with setup");

        assert!(response.setup_applied);
        assert_eq!(
            std::fs::read_to_string(response.path.join(".env")).expect("env should be copied"),
            "TOKEN=test\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_commands_run_once_whatever_worktrees_lie_inside_the_repository() {
        let repo = TempRepo::init();
        let counters = TempDir::new().expect("counter directory");
        let root_runs = counters.path().join("root-runs");
        let nested_runs = counters.path().join("nested-runs");
        let write_setup = |path: &Path, marker: &str, counter: &Path| {
            std::fs::write(
                path,
                format!(
                    "postSetup = [\"printf {marker} >> '{}'\"]\n",
                    counter.display()
                ),
            )
            .expect("setup config");
        };
        write_setup(&repo.root.join("worktree.config.toml"), "r", &root_runs);
        std::fs::create_dir(repo.root.join("nested")).expect("nested directory");
        write_setup(
            &repo.root.join("nested/worktree.config.toml"),
            "n",
            &nested_runs,
        );
        run(&repo.root, &["add", "."]);
        run(&repo.root, &["commit", "-m", "setup"]);

        // A linked worktree in an ordinary directory of the repository, with unfinished edits.
        let existing = repo.root.join("workspaces/existing");
        std::fs::create_dir_all(existing.parent().expect("existing parent"))
            .expect("workspaces directory");
        run(
            &repo.root,
            &[
                "worktree",
                "add",
                "-b",
                "existing",
                existing.to_str().expect("existing path"),
            ],
        );
        std::fs::write(existing.join("worktree.config.toml"), BROKEN_SETUP)
            .expect("broken setup in existing worktree");

        let config = bcode_config::BcodeConfig::default();
        let runs = |counter: &Path| std::fs::read_to_string(counter).map_or(0, |runs| runs.len());
        let mut request = create_request("first");
        request.no_setup = false;
        for (index, name) in ["first", "second", "third"].into_iter().enumerate() {
            request.name = name.to_owned();
            let response = create_worktree(&config, &request, &repo.root)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(!response.setup_failed, "{name}: {:?}", response.warnings);
            assert!(response.setup_applied, "{name}");
            assert_eq!(runs(&root_runs), index + 1, "{name}: root setup runs");
            assert_eq!(runs(&nested_runs), index + 1, "{name}: nested setup runs");
        }
    }

    #[cfg(unix)]
    #[test]
    fn moved_and_unopenable_worktrees_are_ignored_while_worktrees_submodule_still_counts() {
        let repo = TempRepo::init();
        let counters = TempDir::new().expect("counter directory");
        let runs_file = counters.path().join("runs");
        std::fs::write(
            repo.root.join("worktree.config.toml"),
            format!("postSetup = [\"printf r >> '{}'\"]\n", runs_file.display()),
        )
        .expect("setup config");
        run(&repo.root, &["add", "worktree.config.toml"]);
        run(&repo.root, &["commit", "-m", "setup"]);

        let config = bcode_config::BcodeConfig::default();
        let runs = || std::fs::read_to_string(&runs_file).map_or(0, |text| text.len());

        // Move a linked worktree without telling Git (`mv .bcode/worktrees/a .bcode/worktrees/b`).
        let mut request = create_request("a");
        request.no_setup = false;
        let first = create_worktree(&config, &request, &repo.root).expect("worktree a");
        assert!(!first.setup_failed, "{:?}", first.warnings);
        assert_eq!(runs(), 1);
        let moved = first.path.with_file_name("b");
        std::fs::rename(&first.path, &moved).expect("move worktree a to b");

        request.name = "after-move".to_owned();
        let after_move = create_worktree(&config, &request, &repo.root).expect("after move");
        assert!(!after_move.setup_failed, "{:?}", after_move.warnings);
        assert_eq!(runs(), 2, "moved worktree must not run setup a second time");

        // A broken setup file in the moved worktree must have no effect.
        std::fs::write(moved.join("worktree.config.toml"), BROKEN_SETUP)
            .expect("broken setup in moved worktree");
        request.name = "after-moved-broken".to_owned();
        let after_broken =
            create_worktree(&config, &request, &repo.root).expect("after broken in moved");
        assert!(!after_broken.setup_failed, "{:?}", after_broken.warnings);
        assert_eq!(runs(), 3);

        // A registered worktree whose `.git` file was removed cannot be opened by Git,
        // but Git still lists it, so a broken setup file there must also have no effect.
        let unopenable = create_worktree(&config, &create_request("unopenable"), &repo.root)
            .expect("unopenable worktree");
        std::fs::remove_file(unopenable.path.join(".git")).expect("remove .git link");
        std::fs::write(unopenable.path.join("worktree.config.toml"), BROKEN_SETUP)
            .expect("broken setup in unopenable worktree");
        request.name = "after-unopenable".to_owned();
        let after_unopenable =
            create_worktree(&config, &request, &repo.root).expect("after unopenable");
        assert!(
            !after_unopenable.setup_failed,
            "{:?}",
            after_unopenable.warnings
        );
        assert_eq!(runs(), 4);

        // A submodule at `worktrees/sub` is not a linked worktree and still counts.
        let submodule = repo.root.join("worktrees/sub");
        std::fs::create_dir_all(&submodule).expect("submodule dir");
        std::fs::write(
            submodule.join(".git"),
            "gitdir: ../../.git/modules/worktrees/sub\n",
        )
        .expect("submodule gitdir");
        std::fs::write(submodule.join("worktree.config.toml"), BROKEN_SETUP)
            .expect("broken setup in submodule");
        request.name = "with-submodule".to_owned();
        let with_submodule =
            create_worktree(&config, &request, &repo.root).expect("with submodule");
        assert!(with_submodule.setup_failed);
        assert!(
            with_submodule.warnings[0].contains("worktrees/sub/worktree.config.toml"),
            "{:?}",
            with_submodule.warnings
        );
    }

    #[cfg(unix)]
    #[test]
    fn branch_only_setup_file_is_ignored_by_default_and_runs_under_new_worktree() {
        let repo = TempRepo::init();
        let counters = TempDir::new().expect("counter directory");
        let runs_file = counters.path().join("branch-only-runs");
        std::fs::write(repo.root.join(".env"), "ROOT=1\n").expect("root env");
        std::fs::write(repo.root.join(".envrc"), "use flake\n").expect("root envrc");
        std::fs::create_dir(repo.root.join("nested")).expect("nested dir");
        std::fs::write(repo.root.join("nested/.env.nested"), "NESTED=1\n").expect("nested env");

        run(&repo.root, &["checkout", "-q", "-b", "branch-setup"]);
        std::fs::write(
            repo.root.join("worktree.config.toml"),
            format!(
                "copy = [\".env\"]\nsymlinks = [\".envrc\"]\n\
                 postSetup = [\"printf b >> '{}'\"]\n",
                runs_file.display()
            ),
        )
        .expect("root setup");
        std::fs::write(
            repo.root.join("nested/worktree.config.toml"),
            "copy = [\".env.nested\"]\n",
        )
        .expect("nested setup");
        run(
            &repo.root,
            &["add", "worktree.config.toml", "nested/worktree.config.toml"],
        );
        run(&repo.root, &["commit", "-m", "branch setup"]);
        run(&repo.root, &["checkout", "-q", "main"]);

        // By default (`main`), setup files that exist only on the branch run nothing.
        let default_config = bcode_config::BcodeConfig::default();
        let mut request = create_request("default-ignores-branch-only");
        request.no_setup = false;
        request.revision = Some("branch-setup".to_owned());
        let under_default =
            create_worktree(&default_config, &request, &repo.root).expect("under default");
        assert!(!under_default.setup_failed, "{:?}", under_default.warnings);
        assert!(!runs_file.exists(), "branch-only postSetup must not run");
        assert!(!under_default.path.join(".env").exists());
        assert!(!under_default.path.join(".envrc").exists());
        assert!(!under_default.path.join("nested/.env.nested").exists());

        // Under `new_worktree`, branch-only setup files run and resolve copies/symlinks from main.
        let outside = TempDir::new().expect("outside dir");
        let mut branch_config = bcode_config::BcodeConfig::default();
        branch_config.worktree.setup.config_source =
            bcode_config::WorktreeSetupConfigSource::NewWorktree;
        for (index, (name, custom_path)) in [
            ("inside", None),
            ("outside", Some(outside.path().join("outside"))),
        ]
        .into_iter()
        .enumerate()
        {
            let mut request = create_request(name);
            request.no_setup = false;
            request.path = custom_path;
            request.revision = Some("branch-setup".to_owned());
            let response = create_worktree(&branch_config, &request, &repo.root)
                .expect("worktree with branch setup");
            assert!(!response.setup_failed, "{name}: {:?}", response.warnings);
            assert!(response.setup_applied, "{name}");
            assert_eq!(
                std::fs::read_to_string(&runs_file)
                    .expect("branch-only runs")
                    .len(),
                index + 1,
                "{name}"
            );
            assert_eq!(
                std::fs::read_to_string(response.path.join(".env")).expect("copied .env"),
                "ROOT=1\n",
                "{name}"
            );
            assert!(response.path.join(".envrc").is_symlink(), "{name}");
            assert_eq!(
                direnv_file_in(&response.path, &response.repo_root),
                DirenvFile::Trusted(response.path.join(".envrc")),
                "{name}"
            );
            assert_eq!(
                std::fs::read_to_string(response.path.join("nested/.env.nested"))
                    .expect("copied nested env"),
                "NESTED=1\n",
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_config_source_chooses_between_main_and_new_worktree_versions() {
        use bcode_config::{BcodeConfig, WorktreeSetupConfigSource};
        let repo = TempRepo::init();
        let counters = TempDir::new().expect("counter directory");
        let root_runs = counters.path().join("root-runs");
        let nested_runs = counters.path().join("nested-runs");
        std::fs::create_dir(repo.root.join("nested")).expect("nested dir");
        for file in [
            ".env.main",
            ".env.branch",
            ".envrc.main",
            ".envrc.branch",
            "nested/.env.main",
            "nested/.env.branch",
        ] {
            std::fs::write(repo.root.join(file), format!("{file}\n")).expect(file);
        }
        let commit_version = |suffix: &str, root_mark: &str, nested_mark: &str| {
            let root = format!(
                "copy = [\".env.{suffix}\"]\nsymlinks = [\".envrc.{suffix}\"]\n\
                 postSetup = [\"printf {root_mark} >> '{}'\"]\n",
                root_runs.display()
            );
            let nested = format!(
                "copy = [\".env.{suffix}\"]\npostSetup = [\"printf {nested_mark} >> '{}'\"]\n",
                nested_runs.display()
            );
            std::fs::write(repo.root.join("worktree.config.toml"), root).expect("root setup");
            std::fs::write(repo.root.join("nested/worktree.config.toml"), nested)
                .expect("nested setup");
            run(
                &repo.root,
                &["add", "worktree.config.toml", "nested/worktree.config.toml"],
            );
            run(&repo.root, &["commit", "-m", suffix]);
        };
        commit_version("main", "M", "m");
        run(&repo.root, &["checkout", "-q", "-b", "custom-setup"]);
        commit_version("branch", "B", "b");
        run(&repo.root, &["checkout", "-q", "main"]);

        let outside = TempDir::new().expect("outside dir");
        assert_eq!(
            BcodeConfig::default().worktree.setup.config_source,
            WorktreeSetupConfigSource::Main
        );
        let mut expected_root = String::new();
        let mut expected_nested = String::new();
        for (source, chosen, other, root_mark, nested_mark) in [
            (WorktreeSetupConfigSource::Main, "main", "branch", "M", "m"),
            (
                WorktreeSetupConfigSource::NewWorktree,
                "branch",
                "main",
                "B",
                "b",
            ),
        ] {
            let mut config = BcodeConfig::default();
            config.worktree.setup.config_source = source;
            for (suffix, custom_path) in [
                ("inside", None),
                ("outside", Some(outside.path().join(chosen))),
            ] {
                let name = format!("{chosen}-{suffix}");
                let mut request = create_request(&name);
                request.no_setup = false;
                request.path = custom_path;
                request.revision = Some("custom-setup".to_owned());
                let response = create_worktree(&config, &request, &repo.root)
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
                assert!(!response.setup_failed, "{name}: {:?}", response.warnings);
                expected_root.push_str(root_mark);
                expected_nested.push_str(nested_mark);
                assert_eq!(std::fs::read_to_string(&root_runs).unwrap(), expected_root);
                assert_eq!(
                    std::fs::read_to_string(&nested_runs).unwrap(),
                    expected_nested
                );
                assert!(response.path.join(format!(".env.{chosen}")).is_file());
                assert!(!response.path.join(format!(".env.{other}")).exists());
                let link = response.path.join(format!(".envrc.{chosen}"));
                assert!(link.is_symlink());
                assert_eq!(
                    link.canonicalize().unwrap(),
                    repo.root
                        .join(format!(".envrc.{chosen}"))
                        .canonicalize()
                        .unwrap()
                );
                assert!(!response.path.join(format!(".envrc.{other}")).exists());
                assert!(
                    response
                        .path
                        .join(format!("nested/.env.{chosen}"))
                        .is_file()
                );
                assert!(!response.path.join(format!("nested/.env.{other}")).exists());
            }
        }
    }

    #[test]
    fn broken_differing_branch_setup_fails_only_under_new_worktree_config_source() {
        let repo = TempRepo::init();
        std::fs::write(repo.root.join("worktree.config.toml"), "copy = []\n").expect("main setup");
        run(&repo.root, &["add", "worktree.config.toml"]);
        run(&repo.root, &["commit", "-m", "main setup"]);
        run(&repo.root, &["checkout", "-q", "-b", "broken-branch-setup"]);
        std::fs::write(repo.root.join("worktree.config.toml"), BROKEN_SETUP)
            .expect("broken branch setup");
        run(&repo.root, &["add", "worktree.config.toml"]);
        run(&repo.root, &["commit", "-m", "broken branch setup"]);
        run(&repo.root, &["checkout", "-q", "main"]);

        let main_config = bcode_config::BcodeConfig::default();
        let mut branch_config = bcode_config::BcodeConfig::default();
        branch_config.worktree.setup.config_source =
            bcode_config::WorktreeSetupConfigSource::NewWorktree;

        let mut request = create_request("broken-under-main");
        request.no_setup = false;
        request.revision = Some("broken-branch-setup".to_owned());
        let under_main = create_worktree(&main_config, &request, &repo.root).expect("under main");
        assert!(!under_main.setup_failed, "{:?}", under_main.warnings);

        request.name = "broken-under-branch".to_owned();
        let under_branch =
            create_worktree(&branch_config, &request, &repo.root).expect("under branch");
        assert!(under_branch.setup_failed);
        assert!(
            under_branch.warnings[0]
                .contains("the setup file `worktree.config.toml` could not be read"),
            "{:?}",
            under_branch.warnings
        );
    }

    /// Create a worktree with setup in a repository with `setup` as its setup config, a tracked
    /// `.envrc` and `direnv` as the direnv program. Whatever fails, the worktree is there.
    #[cfg(unix)]
    fn create_with_setup(
        setup: &str,
        direnv: Option<&str>,
    ) -> (TempRepo, bcode_worktree_models::WorktreeCreateResponse) {
        let repo = TempRepo::init();
        std::fs::write(repo.root.join(".envrc"), "use flake\n").expect("envrc");
        run(&repo.root, &["add", ".envrc"]);
        run(&repo.root, &["commit", "-m", "envrc"]);
        std::fs::write(repo.root.join("worktree.config.toml"), setup).expect("setup config");
        let mut config = bcode_config::BcodeConfig::default();
        config.worktree.setup.direnv_allow = direnv.is_some();
        let mut request = create_request("Half Done");
        request.no_setup = false;

        let response = super::create_worktree_with_direnv(
            &config,
            &request,
            &repo.root,
            direnv.unwrap_or("bcode-test-unused"),
        )
        .expect("the worktree exists, so it is returned");

        assert!(response.path.join("README.md").is_file());
        assert_eq!(response.branch.as_deref(), Some("bcode/half-done"));
        for warning in &response.warnings {
            assert!(
                !warning.contains(&*repo.root.to_string_lossy()),
                "{warning}"
            );
        }
        (repo, response)
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_direnv_leaves_a_worktree_with_a_warning() {
        let (_repo, response) = create_with_setup("", Some("bcode-test-no-such-direnv"));
        assert!(response.setup_failed);
        assert!(response.setup_applied, "the other setup went well");
        let [warning] = response.warnings.as_slice() else {
            panic!("one warning: {:?}", response.warnings);
        };
        assert!(warning.contains("direnv is not installed"), "{warning}");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_direnv_leaves_a_worktree_with_a_warning() {
        let (_repo, response) = create_with_setup("", Some("false"));
        assert!(response.setup_failed);
        let [warning] = response.warnings.as_slice() else {
            panic!("one warning: {:?}", response.warnings);
        };
        assert!(
            warning.contains("`direnv allow` failed with exit status: 1"),
            "{warning}"
        );

        let (_repo, response) = create_with_setup("", Some("true"));
        assert!(!response.setup_failed);
        assert_eq!(response.warnings, Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_setup_command_leaves_a_worktree_with_a_warning() {
        let setup = r#"postSetup = ["echo no >&2; exit 3", "touch later"]"#;
        // Direnv does not depend on the setup and is still asked.
        let (_repo, response) = create_with_setup(setup, Some("false"));
        assert!(response.setup_failed);
        assert!(!response.setup_applied);
        assert!(!response.path.join("later").exists());
        let [warning, direnv] = response.warnings.as_slice() else {
            panic!("two warnings: {:?}", response.warnings);
        };
        assert!(
            warning.contains("`postSetup` command 1 of `worktree.config.toml` failed"),
            "{warning}"
        );
        assert!(!warning.contains("echo"), "{warning}");
        assert!(warning.contains("failed with exit status: 3"), "{warning}");
        assert!(warning.contains("Later setup steps did not run"));
        assert!(direnv.contains("direnv allow"), "{direnv}");
    }

    #[cfg(unix)]
    #[test]
    fn a_setup_command_whose_program_is_missing_names_the_program() {
        let setup = r#"postSetup = ["true && bcode-test-no-such-tool --install"]"#;
        let (_repo, response) = create_with_setup(setup, None);
        assert!(response.setup_failed);
        assert!(
            response.warnings[0].contains("`bcode-test-no-such-tool` is not installed"),
            "{:?}",
            response.warnings
        );
        // Anything else that a command printed stays out of the warning.
        for printed in ["tool: secret: not found\n", "secret\n"] {
            assert_eq!(super::missing_program("tool --install", printed), None);
        }
        let output =
            super::run_setup_command(&response.path, "printf 'credential-%s' output >&2; exit 3")
                .expect_err("it fails");
        assert!(!output.contains("credential-output"), "{output}");
    }

    #[test]
    fn setup_commands_do_not_inherit_a_choice_of_configuration() {
        const INNER: &str = "BCODE_TEST_SETUP_COMMAND";
        if std::env::var_os(INNER).is_some() {
            let inherited = bcode_config::SELECTION_VARIABLES.map(|name| format!("${name}"));
            super::run_setup_command(
                Path::new("."),
                &format!("test -z \"{}\" && test -n \"${INNER}\"", inherited.concat()),
            )
            .expect("only the other variables are inherited");
            return;
        }
        // Again in a process that has them all.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::setup_commands_do_not_inherit_a_choice_of_configuration",
            ])
            .envs(bcode_config::SELECTION_VARIABLES.map(|name| (name, "inherited")))
            .env(INNER, "1")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{printed}");
        assert!(printed.contains("1 passed"), "{printed}");
    }

    #[test]
    fn a_setup_file_that_cannot_be_read_is_a_failed_setup() {
        let repo = TempRepo::init();
        std::fs::write(
            repo.root.join("worktree.config.toml"),
            "copy = [\"secret-text\"\n",
        )
        .expect("setup config");
        let mut request = create_request("Unread");
        request.no_setup = false;

        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("the worktree exists, so it is returned");

        assert!(response.setup_failed);
        assert!(!response.setup_applied);
        let warning = &response.warnings[0];
        assert!(
            warning.contains("the setup file `worktree.config.toml` could not be read"),
            "{warning}"
        );
        assert!(!warning.contains("secret-text"), "{warning}");

        // The same file in another worktree is none of this one's business.
        std::fs::rename(
            repo.root.join("worktree.config.toml"),
            response.path.join("worktree.config.toml"),
        )
        .expect("move to the other worktree");
        request.name = "Next".to_owned();
        let next = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("next worktree");
        assert!(!next.setup_failed, "{:?}", next.warnings);
    }

    const BROKEN_SETUP: &str = "copy = [\n";

    #[test]
    fn a_broken_setup_file_of_the_new_worktree_or_a_submodule_is_a_failed_setup() {
        let default_config = bcode_config::BcodeConfig::default();
        let mut branch_config = bcode_config::BcodeConfig::default();
        branch_config.worktree.setup.config_source =
            bcode_config::WorktreeSetupConfigSource::NewWorktree;
        let repo = TempRepo::init();
        run(&repo.root, &["checkout", "-q", "-b", "other"]);
        std::fs::write(repo.root.join("worktree.config.toml"), BROKEN_SETUP).expect("setup");
        run(&repo.root, &["add", "worktree.config.toml"]);
        run(&repo.root, &["commit", "-m", "broken setup"]);
        run(&repo.root, &["checkout", "-q", "main"]);
        let mut request = create_request("own-default");
        request.no_setup = false;
        request.revision = Some("other".to_owned());
        let own_default = create_worktree(&default_config, &request, &repo.root).expect("worktree");
        assert!(!own_default.setup_failed, "{:?}", own_default.warnings);

        request.name = "own-branch".to_owned();
        let own_branch = create_worktree(&branch_config, &request, &repo.root).expect("worktree");
        assert!(own_branch.setup_failed);

        // The same file is passed over for the next worktree, but not one of a submodule.
        request.name = "next".to_owned();
        request.revision = None;
        let next = create_worktree(&default_config, &request, &repo.root).expect("worktree");
        assert!(!next.setup_failed, "{:?}", next.warnings);
        let module = repo.root.join("module");
        std::fs::create_dir(&module).expect("module");
        std::fs::write(module.join(".git"), "gitdir: ../.git/modules/module\n").expect("link");
        std::fs::write(module.join("worktree.config.toml"), BROKEN_SETUP).expect("setup");
        request.name = "third".to_owned();
        let third = create_worktree(&default_config, &request, &repo.root).expect("worktree");
        assert!(third.setup_failed);
        assert!(
            third.warnings[0].contains("module/worktree.config.toml"),
            "{:?}",
            third.warnings
        );
    }

    #[test]
    fn a_profile_is_not_looked_for_when_only_another_worktree_has_a_setup_file() {
        let repo = TempRepo::init();
        let mut config = bcode_config::BcodeConfig::default();
        let mut request = create_request("first");
        let first = create_worktree(&config, &request, &repo.root).expect("worktree");
        std::fs::write(first.path.join("worktree.config.toml"), BROKEN_SETUP).expect("setup");
        config.worktree.setup.profile = Some("mine".to_owned());
        request.name = "second".to_owned();
        request.no_setup = false;

        let second = create_worktree(&config, &request, &repo.root).expect("worktree");

        assert!(!second.setup_failed, "{:?}", second.warnings);
    }

    #[test]
    fn a_creation_waits_for_another_only_for_a_limited_time() {
        use std::time::Duration;
        let directory = TempDir::new().expect("directory");
        let short = Duration::from_millis(20);
        let lock = |limit| super::creation_lock(directory.path(), limit);
        let first = lock(short).expect("free").expect("locked");
        let error = lock(short).expect_err("taken");
        assert_eq!(
            error.to_string(),
            "another worktree is still being created in this repository"
        );
        std::thread::scope(|scope| {
            let next = scope.spawn(|| lock(Duration::from_secs(30)));
            std::thread::sleep(short);
            drop(first);
            assert!(next.join().unwrap().expect("free again").is_some());
        });

        // One that may only be read is enough, and without any there is no lock.
        let file = directory.path().join("bcode-worktree-create.lock");
        let mut permissions = file.metadata().expect("lock file").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).expect("read-only");
        let read_only = lock(short).expect("free").expect("locked");
        lock(short).expect_err("taken");
        drop(read_only);
        let nowhere = super::creation_lock(&directory.path().join("missing"), short);
        assert!(nowhere.expect("no lock").is_none());
    }

    #[test]
    fn only_one_of_several_that_create_the_same_worktree_at_once_gets_it() {
        let repo = TempRepo::init();
        let config = bcode_config::BcodeConfig::default();
        let request = create_request("same");
        // With a hook, a failure that left a worktree is taken for that of the hook.
        let hooks = repo.root.join("hooks");
        std::fs::create_dir(&hooks).expect("hooks directory");
        std::fs::write(hooks.join("post-checkout"), "#!/bin/sh\n").expect("hook");
        run(
            &repo.root,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        let start = std::sync::Barrier::new(4);
        let created = std::thread::scope(|scope| {
            let all = [(); 4].map(|()| {
                scope.spawn(|| {
                    start.wait();
                    create_worktree(&config, &request, &repo.root).is_ok()
                })
            });
            all.into_iter()
                .map(|one| one.join().expect("creation"))
                .filter(|created| *created)
                .count()
        });
        assert_eq!(created, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_checkout_hook_leaves_a_worktree_with_a_warning() {
        use std::os::unix::fs::PermissionsExt as _;
        let repo = TempRepo::init();
        let hook = repo.root.join(".git/hooks/post-checkout");
        let hooks = hook.parent().unwrap();
        std::fs::create_dir_all(hooks).expect("hooks directory");
        // The user's own Git configuration may name another directory.
        run(
            &repo.root,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        std::fs::write(&hook, "#!/bin/sh\necho secret-text >&2\nexit 3\n").expect("hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let config = bcode_config::BcodeConfig::default();
        let request = create_request("Hooked");

        let response = create_worktree(&config, &request, &repo.root)
            .expect("the worktree exists, so it is returned");

        assert!(response.setup_failed);
        assert!(response.path.join("README.md").is_file());
        assert_eq!(response.branch.as_deref(), Some("bcode/hooked"));
        let warning = &response.warnings[0];
        assert!(warning.contains("post-checkout hook"), "{warning}");
        assert!(!warning.contains("secret-text"), "{warning}");
        create_worktree(&config, &request, &repo.root)
            .expect_err("a worktree that was there before is not taken for a new one");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_setup_cannot_link_leaves_a_worktree_with_a_warning() {
        let setup = "symlinks = [\"shared/file\"]\n";
        let repo = TempRepo::init();
        std::fs::create_dir(repo.root.join("shared")).expect("shared directory");
        std::fs::write(repo.root.join("shared/file"), "mine\n").expect("shared file");
        std::fs::write(repo.root.join("worktree.config.toml"), setup).expect("setup config");
        // In the checkout, `shared` is a file, so nothing can be linked below it.
        run(&repo.root, &["checkout", "-q", "-b", "other"]);
        std::fs::rename(repo.root.join("shared"), repo.root.join("kept")).expect("move away");
        std::fs::write(repo.root.join("shared"), "a file\n").expect("file");
        run(&repo.root, &["add", "shared"]);
        run(&repo.root, &["commit", "-m", "shared is a file"]);
        run(&repo.root, &["checkout", "-q", "main"]);
        std::fs::rename(repo.root.join("kept"), repo.root.join("shared")).expect("move back");
        let mut request = create_request("linked");
        request.no_setup = false;
        request.revision = Some("other".to_owned());

        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("the worktree exists, so it is returned");

        assert!(response.setup_failed);
        let warning = &response.warnings[0];
        assert!(warning.contains("`worktree.config.toml`"), "{warning}");
        assert!(warning.contains("shared"), "{warning}");
        assert!(
            !warning.contains(&*repo.root.to_string_lossy()),
            "{warning}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_envrc_that_setup_links_to_the_main_worktree_is_trusted() {
        let repo = TempRepo::init();
        std::fs::write(repo.root.join(".envrc"), "use flake\n").expect("ignored envrc");
        std::fs::write(
            repo.root.join("worktree.config.toml"),
            "symlinks = [\".envrc\"]\n",
        )
        .expect("setup config");
        let mut request = create_request("Setup Link");
        request.no_setup = false;

        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("worktree with setup");

        let envrc = response.path.join(".envrc");
        assert!(envrc.is_symlink());
        assert_eq!(
            direnv_file_in(&response.path, &response.repo_root),
            DirenvFile::Trusted(envrc)
        );
    }

    #[test]
    fn direnv_trusts_only_the_envrc_of_the_repository() {
        let temp = TempDir::new().expect("tempdir");
        let worktree = temp.path().join("root/worktree");
        std::fs::create_dir_all(&worktree).expect("worktree dir");
        let above = temp.path().join(".envrc");
        std::fs::write(&above, "use flake\n").expect("envrc above");
        let main = temp.path().join("main");
        std::fs::create_dir_all(&main).expect("main worktree dir");
        assert_eq!(direnv_file_in(&worktree, &main), DirenvFile::Missing);

        let own = worktree.join(".envrc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = |target: &Path| {
                symlink(target, &own).expect("link");
                let found = direnv_file_in(&worktree, &main);
                std::fs::remove_file(&own).expect("remove link");
                found
            };
            let shared = main.join(".envrc");
            assert_eq!(link(&above), DirenvFile::Elsewhere);
            assert_eq!(link(&shared), DirenvFile::Elsewhere, "it does not exist");
            // The main worktree's own file may in turn be a link that the user made.
            symlink(&above, &shared).expect("shared link");
            assert_eq!(link(&shared), DirenvFile::Trusted(own.clone()));
            assert_eq!(
                link(Path::new("../../main/.envrc")),
                DirenvFile::Trusted(own.clone())
            );
            assert_eq!(link(&above), DirenvFile::Elsewhere);
        }
        std::fs::write(&own, "use flake\n").expect("own envrc");
        assert_eq!(direnv_file_in(&worktree, &main), DirenvFile::Trusted(own));
    }

    #[test]
    fn a_worktree_whose_directory_is_gone_can_be_removed() {
        let repo = TempRepo::init();
        let config = bcode_config::BcodeConfig::default();
        let registrations = || {
            let output = super::run_git(&repo.root, &["worktree", "list", "--porcelain"]).unwrap();
            output.matches("worktree ").count()
        };
        let mut request = create_request("gone");
        let on_branch = create_worktree(&config, &request, &repo.root).expect("on a branch");
        request.name = "detached".to_owned();
        request.detach = true;
        let detached = create_worktree(&config, &request, &repo.root).expect("detached");
        run(
            &detached.path,
            &["commit", "--allow-empty", "-m", "only here"],
        );
        std::fs::remove_dir_all(&on_branch.path).expect("delete directory");
        std::fs::remove_dir_all(&detached.path).expect("delete directory");

        // Not resolved by the caller, as the `worktree.remove` tool passes it.
        let unresolved = repo.root.join("../").join(repo.root.file_name().unwrap());
        let unresolved = unresolved.join(".bcode/worktrees/gone");
        remove_worktree(&repo.root, &unresolved, false).expect("remove registration");
        assert_eq!(registrations(), 2);

        let error = remove_worktree(&repo.root, &detached.path, false).expect_err("commit at risk");
        assert!(error.to_string().contains("not verifiably retained"));
        assert_eq!(registrations(), 2);
        remove_worktree(&repo.root, &detached.path, true).expect("forced");
        assert_eq!(registrations(), 1);

        let error = remove_worktree(&repo.root, &detached.path, true).expect_err("none left");
        assert!(error.to_string().contains("not a registered worktree"));
    }

    #[test]
    fn an_unfinished_operation_outlives_the_directory_of_its_worktree() {
        let repo = TempRepo::init();
        let config = bcode_config::BcodeConfig::default();
        let created = create_worktree(&config, &create_request("merging"), &repo.root).unwrap();
        run(&repo.root, &["checkout", "-b", "theirs"]);
        std::fs::write(repo.root.join("theirs.txt"), "theirs\n").unwrap();
        run(&repo.root, &["add", "theirs.txt"]);
        run(&repo.root, &["commit", "-m", "theirs"]);
        run(
            &created.path,
            &["merge", "--no-ff", "--no-commit", "theirs"],
        );
        std::fs::remove_dir_all(&created.path).expect("delete directory");

        let error = remove_worktree(&repo.root, &created.path, false).expect_err("merge at risk");
        assert!(
            matches!(
                error,
                super::WorktreeError::RemoveRefused(super::RemoveRefusal::UnfinishedOperation)
            ),
            "{error}"
        );
        remove_worktree(&repo.root, &created.path, true).expect("forced");
        assert_eq!(list_worktrees(&repo.root).unwrap().worktrees.len(), 1);
    }

    #[test]
    fn a_branch_cannot_pass_options_to_git() {
        let repo = TempRepo::init();
        run(&repo.root, &["checkout", "-b", "feature"]);
        run(&repo.root, &["commit", "--allow-empty", "-m", "unpushed"]);
        let unpushed = super::run_git(&repo.root, &["rev-parse", "feature"]);
        run(&repo.root, &["checkout", "-"]);
        let mut request = create_request("option");
        request.branch = Some("-Bfeature".to_owned());

        let error = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect_err("option refused");

        assert!(error.to_string().contains("not a branch name"), "{error}");
        assert_eq!(
            super::run_git(&repo.root, &["rev-parse", "feature"]),
            unpushed
        );
    }

    #[test]
    fn relative_paths_are_refused() {
        let repo = TempRepo::init();
        let relative = Path::new("relative");
        let mut request = create_request("relative");
        let config = bcode_config::BcodeConfig::default();
        let refusals = [
            list_worktrees(relative).map(drop),
            remove_worktree(&repo.root, relative, true).map(drop),
            remove_worktree(relative, &repo.root, true).map(drop),
            validate_registered_worktree(&repo.root, relative).map(drop),
            create_worktree(&config, &request, relative).map(drop),
            {
                request.path = Some(relative.to_path_buf());
                create_worktree(&config, &request, &repo.root).map(drop)
            },
        ];
        for refusal in refusals {
            let error = refusal.expect_err("relative path refused").to_string();
            assert!(error.contains("relative path"), "{error}");
        }
        assert_eq!(
            list_worktrees(&repo.root).expect("list").worktrees.len(),
            1,
            "nothing was created"
        );
    }

    #[test]
    fn remove_worktree_removes_registered_worktree() {
        let repo = TempRepo::init();
        let request = create_request("Remove Me");
        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("worktree should be created");

        let removed =
            remove_worktree(&repo.root, &response.path, false).expect("worktree should be removed");

        assert_eq!(removed.path, response.path);
        assert!(!removed.path.exists());
    }

    #[test]
    fn remove_worktree_refuses_dirty_worktree_without_force() {
        let repo = TempRepo::init();
        let request = create_request("Dirty Remove");
        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("worktree should be created");
        std::fs::write(response.path.join("dirty.txt"), "dirty\n")
            .expect("dirty file should be written");

        let error = remove_worktree(&repo.root, &response.path, false)
            .expect_err("dirty worktree removal should be refused");

        assert!(error.to_string().contains("uncommitted"));
        remove_worktree(&repo.root, &response.path, true)
            .expect("forced dirty worktree removal should succeed");
    }

    #[test]
    fn detached_contribution_requires_retained_ref_before_cleanup() {
        let repo = TempRepo::init();
        let mut request = create_request("Detached Contribution");
        request.detach = true;
        let response = create_worktree(&bcode_config::BcodeConfig::default(), &request, &repo.root)
            .expect("detached worktree");
        std::fs::write(response.path.join("result.txt"), "worker result\n").expect("result");
        run(&response.path, &["add", "result.txt"]);
        run(&response.path, &["commit", "-m", "worker contribution"]);

        let error = remove_worktree(&repo.root, &response.path, false)
            .expect_err("unreferenced contribution must survive");
        assert!(error.to_string().contains("retain the contribution"));
        assert_eq!(
            std::fs::read_to_string(response.path.join("result.txt")).expect("preserved result"),
            "worker result\n"
        );

        run(&response.path, &["branch", "retained-contribution"]);
        remove_worktree(&repo.root, &response.path, false).expect("retained contribution cleanup");
        let output = Command::new("git")
            .args(["show", "retained-contribution:result.txt"])
            .current_dir(&repo.root)
            .output()
            .expect("read retained result");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"worker result\n");
    }

    #[test]
    fn remove_worktree_preserves_ignored_and_hidden_untracked_contributions() {
        for ignored in [false, true] {
            let repo = TempRepo::init();
            run(&repo.root, &["config", "status.showUntrackedFiles", "no"]);
            if ignored {
                std::fs::write(repo.root.join(".gitignore"), "contribution.txt\n")
                    .expect("ignore rule");
                run(&repo.root, &["add", ".gitignore"]);
                run(
                    &repo.root,
                    &["commit", "-m", "ignore generated contribution"],
                );
            }
            let response = create_worktree(
                &bcode_config::BcodeConfig::default(),
                &create_request("Retain Contribution"),
                &repo.root,
            )
            .expect("worktree");
            let contribution = response.path.join("contribution.txt");
            std::fs::write(&contribution, "unintegrated worker result\n").expect("contribution");

            remove_worktree(&repo.root, &response.path, false)
                .expect_err("cleanup must preserve contributions");

            assert_eq!(
                std::fs::read_to_string(contribution).expect("retained contribution"),
                "unintegrated worker result\n"
            );
            assert!(
                list_worktrees(&repo.root)
                    .expect("registered worktrees")
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.path == response.path)
            );
        }
    }

    #[test]
    fn unavailable_worktree_status_is_not_clean() {
        let temp = TempDir::new().expect("directory without repository");
        assert!(super::worktree_is_dirty(temp.path()));
        assert!(super::worktree_is_dirty(&temp.path().join("missing")));
    }

    #[test]
    fn remove_worktree_refuses_main_worktree() {
        let repo = TempRepo::init();

        let error = remove_worktree(&repo.root, &repo.root, true)
            .expect_err("main worktree removal should be refused");

        assert!(error.to_string().contains("main worktree"));
    }
}
