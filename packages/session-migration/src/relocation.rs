//! Explicit cross-location session relocation.
//!
//! Relocation moves one session's canonical storage from the state location that owns it to
//! another configured location. It is an explicit maintenance operation, never something a
//! normal read, attach, or catalog path performs (`Repair is explicit`).
//!
//! The sequence is ordered so that an interruption, including a power failure, always leaves one
//! complete copy:
//!
//! 1. Plan, without mutating anything.
//! 2. Take the staging directory in the destination, which excludes every other relocation of
//!    this session into it and every prune.
//! 3. Stage the session and its artifacts, verify them, and sync them to disk.
//! 4. Publish the artifacts. Without the session nothing refers to them yet.
//! 5. Publish the session with one rename. This is the step that moves the session.
//! 6. Only then retire the source with another rename, and delete it.
//!
//! When both locations are on one disk the source directory itself is renamed, which replaces the
//! copy in step 3 and all of steps 5 and 6.
//!
//! Relocation is **idempotent, but does not resume a copy**: an interrupted copy starts again from
//! zero, because treating partially copied canonical bytes as authoritative would be unsafe. An
//! interruption after step 5 leaves the session in both places. Repeating the relocation then only
//! removes the source, once it has shown that nothing would be lost: either the journal in the
//! staging directory proves that the destination was published from this unchanged source, or the
//! destination contains everything in the source. Anything else is reported as a conflict rather
//! than merged (`Canonical history is never silently merged`).
//!
//! This module owns discovery, classification, and the order of steps; `transfer` owns copying and
//! `staging` owns exclusive staging directories. Ownership coordination is injected by the caller,
//! because this crate must not depend on the session runtime's lease types — the same inversion
//! `recover_accidental_epoch_session_root` uses. That keeps relocation ownership-fenced without
//! inverting the dependency direction (`Dependencies point toward contracts`).

mod staging;
mod transfer;

pub use staging::{RelocationStagingEntry, RelocationStagingReport, prune_relocation_staging};

use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use staging::{
    SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION, SessionRelocationJournal, SessionRelocationStage,
    StagingClaim, published_journal, recorded_file_id, staging_path, unfinished_sessions,
};
use std::fmt::Display;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use thiserror::Error;
use transfer::{
    ArtifactPlan, DifferingArtifact, copy_tree, create_durable_directory, directory_identity,
    entry_exists, finish_directories, inventory, is_contained, is_occupied, plan_artifacts,
    rename_no_replace, sync_directory, sync_tree, tree_bytes, tree_digest,
};

/// Session-owned artifact directory name, a sibling of canonical session directories.
const SESSION_ARTIFACTS_DIR: &str = "session-artifacts";

/// Opens the content of an artifact, whatever form it is stored in.
///
/// The session runtime stores some artifacts compressed in a directory of their own and knows how
/// to read them, so the caller supplies this. It returns `None` for a directory that is not an
/// artifact, and `InvalidData`, `UnexpectedEof` or `Unsupported` for content it cannot decode.
pub type OpenArtifact = fn(&Path) -> std::io::Result<Option<Box<dyn Read>>>;

/// Why one session cannot be relocated right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRelocationBlock {
    /// A live owner still holds the session.
    BlockedByOwner,
    /// The destination already contains different storage for this session ID.
    ///
    /// Never resolved automatically: two canonical roots claiming one session ID is exactly the
    /// ambiguity that must be surfaced rather than merged.
    DestinationConflict,
    /// The source canonical storage is missing, or reading the source or destination failed.
    Unreadable,
    /// The session contains a symbolic link or special file, which is never dropped silently.
    UnsupportedFile,
    /// Another process is relocating this session or pruning its staging directory.
    InProgress,
}

/// One session's relocation classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRelocationEntry {
    /// Session under consideration.
    pub session_id: SessionId,
    /// Total canonical bytes to move.
    pub canonical_bytes: u64,
    /// Whether the source has an artifact directory for this session, treated as pinned by
    /// absolute recorded URIs.
    ///
    /// Absolute `file://` URIs already recorded in canonical history cannot be rewritten
    /// (`Event history is canonical`), so relocation gives the destination its own artifacts and
    /// retains the source ones, leaving the recorded path resolvable.
    pub has_pinned_artifacts: bool,
    /// Blocking reason, when this session cannot be relocated.
    pub blocked: Option<SessionRelocationBlock>,
    /// What exactly blocks this session, or what an earlier relocation left to do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SessionRelocationEntry {
    /// Return whether this session can be relocated as planned.
    #[must_use]
    pub const fn is_relocatable(&self) -> bool {
        self.blocked.is_none()
    }

    fn block(mut self, reason: SessionRelocationBlock, detail: Option<String>) -> Self {
        self.blocked = Some(reason);
        self.detail = detail;
        self
    }
}

/// Non-mutating relocation plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRelocationPlan {
    /// Sessions that can be relocated.
    pub relocatable: Vec<SessionRelocationEntry>,
    /// Sessions that cannot be relocated, with their reason.
    pub blocked: Vec<SessionRelocationEntry>,
}

impl SessionRelocationPlan {
    /// Return whether the plan would relocate nothing.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.relocatable.is_empty()
    }

    /// Return total canonical bytes the plan would move.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.relocatable.iter().fold(0, |total, entry| {
            total.saturating_add(entry.canonical_bytes)
        })
    }

    /// Return sessions whose artifacts stay readable at the source after relocation.
    #[must_use]
    pub fn pinned_artifact_sessions(&self) -> Vec<SessionId> {
        self.relocatable
            .iter()
            .filter(|entry| entry.has_pinned_artifacts)
            .map(|entry| entry.session_id)
            .collect()
    }
}

/// One session whose relocation was attempted and did not finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRelocationFailure {
    /// Session whose relocation failed.
    pub session_id: SessionId,
    /// What failed, in some cases with a note that the session is complete at the destination.
    pub error: String,
}

/// Outcome of one applied relocation. Every planned session is in exactly one of `relocated`,
/// `blocked`, and `failed`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRelocationReport {
    /// Sessions that are now at the destination and no longer at the source.
    pub relocated: Vec<SessionId>,
    /// Sessions skipped, with their reason.
    pub blocked: Vec<SessionRelocationEntry>,
    /// Sessions whose relocation failed. No data is lost, and repeating the relocation is safe.
    #[serde(default)]
    pub failed: Vec<SessionRelocationFailure>,
    /// Sessions in `relocated` whose artifacts also stay at the source.
    pub retained_pinned_artifacts: Vec<SessionId>,
    /// Older artifacts at the destination that differed and now have this name.
    #[serde(default)]
    pub kept_artifacts: Vec<PathBuf>,
}

/// Failures that prevent a relocation from being planned or started.
#[derive(Debug, Error)]
pub enum SessionRelocationError<E> {
    /// A location could not be prepared or enumerated.
    #[error("session relocation io failed at {}: {source}", path.display())]
    Io {
        /// Path being operated on.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// Source and destination resolve to the same location.
    #[error("session relocation source and destination are the same location: {}", root.display())]
    SameLocation {
        /// The shared root.
        root: PathBuf,
    },
    /// Injected ownership coordination failed.
    #[error("session relocation coordination failed: {0}")]
    Coordination(E),
}

impl<E> SessionRelocationError<E> {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// Why one session was not moved.
#[derive(Debug, Error)]
enum MoveError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the staged copy of {} does not match it, so the source was kept", path.display())]
    Verification { path: PathBuf },
    #[error("{detail}")]
    Blocked {
        reason: SessionRelocationBlock,
        detail: String,
    },
    #[error(
        "the session is complete at the destination, but the move is not finished ({0}); relocate it again to finish"
    )]
    Unfinished(Box<Self>),
}

impl MoveError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    const fn blocked(reason: SessionRelocationBlock, detail: String) -> Self {
        Self::Blocked { reason, detail }
    }

    fn conflict(destination: &Path) -> Self {
        Self::blocked(
            SessionRelocationBlock::DestinationConflict,
            format!(
                "{} already exists and differs from the source; resolve the conflict explicitly",
                destination.display()
            ),
        )
    }
}

/// Ownership decision for one session, supplied by the session runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRelocationOwnership {
    /// No live owner; relocation may proceed.
    Available,
    /// A live owner holds the session; relocation must refuse.
    BlockedByOwner,
}

/// Build a non-mutating relocation plan.
///
/// Nothing is copied, published, or deleted. No canonical database is opened and no lease is
/// taken beyond the caller's own ownership probe, so this is safe to run against a live location
/// (`Normal session reads are bounded and non-mutating`). A session that is in both locations is
/// read completely, to tell an unfinished relocation from a conflict, and so are artifacts that
/// are in both.
///
/// `sessions` selects which session IDs to consider; an empty slice plans every session found in
/// the source root and every unfinished relocation from it.
///
/// # Errors
///
/// Returns an error when discovery fails, the roots are identical, or the ownership probe fails.
pub fn plan_session_relocation<E>(
    source_root: &Path,
    destination_root: &Path,
    sessions: &[SessionId],
    open_artifact: OpenArtifact,
    mut ownership: impl FnMut(SessionId, &Path) -> Result<SessionRelocationOwnership, E>,
) -> Result<SessionRelocationPlan, SessionRelocationError<E>> {
    if same_root(source_root, destination_root) {
        return Err(SessionRelocationError::SameLocation {
            root: source_root.to_path_buf(),
        });
    }
    let mut candidates = if sessions.is_empty() {
        let mut found = canonical_session_ids(source_root)?;
        found.extend(unfinished_sessions(source_root, destination_root));
        found
    } else {
        sessions.to_vec()
    };
    candidates.sort_unstable();
    candidates.dedup();

    let mut plan = SessionRelocationPlan::default();
    for session_id in candidates {
        let entry = match classify(source_root, destination_root, session_id, open_artifact) {
            Ok(entry) => entry,
            Err(error) => {
                let entry = SessionRelocationEntry {
                    session_id,
                    canonical_bytes: 0,
                    has_pinned_artifacts: false,
                    blocked: None,
                    detail: None,
                };
                plan.blocked.push(match error {
                    MoveError::Blocked { reason, detail } => entry.block(reason, Some(detail)),
                    error => {
                        entry.block(SessionRelocationBlock::Unreadable, Some(error.to_string()))
                    }
                });
                continue;
            }
        };
        match ownership(session_id, source_root).map_err(SessionRelocationError::Coordination)? {
            SessionRelocationOwnership::BlockedByOwner => plan
                .blocked
                .push(entry.block(SessionRelocationBlock::BlockedByOwner, None)),
            SessionRelocationOwnership::Available => plan.relocatable.push(entry),
        }
    }
    Ok(plan)
}

/// Describe a session that can be relocated, or say what blocks it.
fn classify(
    source_root: &Path,
    destination_root: &Path,
    session_id: SessionId,
    open_artifact: OpenArtifact,
) -> Result<SessionRelocationEntry, MoveError> {
    let source_dir = source_root.join(session_id.to_string());
    let state = inspect_destination(source_root, destination_root, session_id)?;
    let (canonical_bytes, mut detail) = match state {
        DestinationState::Absent => {
            require_database(&source_dir)?;
            (tree_bytes(&inventory(&source_dir)?), None)
        }
        DestinationState::Published { .. } => (
            0,
            Some("already at the destination; only the source is left to remove".to_owned()),
        ),
    };
    let artifacts = session_artifact_dir(source_root, session_id);
    let has_pinned_artifacts = entry_exists(&artifacts)?;
    if let Some(differing) = state.differing_artifacts() {
        let kept = plan_artifacts(
            &artifacts,
            &session_artifact_dir(destination_root, session_id),
            open_artifact,
            differing,
        )?
        .kept_paths();
        if !kept.is_empty() {
            detail = Some(format!(
                "{} older artifact(s) at the destination differ and will be kept as {}",
                kept.len(),
                kept.iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(SessionRelocationEntry {
        session_id,
        canonical_bytes,
        has_pinned_artifacts,
        blocked: None,
        detail,
    })
}

/// How far a relocation of one session has already come.
enum DestinationState {
    /// The destination does not have the session.
    Absent,
    /// The destination has the session, and removing the source would lose nothing of it.
    Published {
        /// Whether the artifacts are known to have been published too.
        with_artifacts: bool,
    },
}

impl DestinationState {
    /// How to treat artifacts that differ, or `None` when the artifacts need no more work.
    const fn differing_artifacts(&self) -> Option<DifferingArtifact> {
        match self {
            // No session at the destination refers to what an earlier move left there.
            Self::Absent => Some(DifferingArtifact::SetAside),
            Self::Published {
                with_artifacts: false,
            } => Some(DifferingArtifact::Conflict),
            Self::Published {
                with_artifacts: true,
            } => None,
        }
    }
}

/// Classify the destination without changing anything. A conflict is an error.
fn inspect_destination(
    source_root: &Path,
    destination_root: &Path,
    session_id: SessionId,
) -> Result<DestinationState, MoveError> {
    let source_dir = source_root.join(session_id.to_string());
    let destination_dir = destination_root.join(session_id.to_string());
    // Read this first: a journal from a newer build must stop us before we discard its staging.
    let journal = published_journal(destination_root, session_id)?
        .filter(|journal| same_root(&journal.source_root, source_root));
    if !entry_exists(&destination_dir)? {
        return Ok(DestinationState::Absent);
    }
    if !entry_exists(&source_dir)? {
        return if journal.is_some() {
            Ok(DestinationState::Published {
                with_artifacts: true,
            })
        } else {
            Err(unreadable(&source_dir))
        };
    }
    // The destination may have been used since it was published. The journal still proves that it
    // continues this source, provided that the source itself did not change.
    if let Some(digest) = journal.and_then(|journal| journal.source_digest)
        && tree_digest(&source_dir, &inventory(&source_dir)?)? == digest
    {
        return Ok(DestinationState::Published {
            with_artifacts: true,
        });
    }
    if entry_exists(&destination_dir.join("session.db"))?
        && is_contained(&source_dir, &destination_dir)?
    {
        return Ok(DestinationState::Published {
            with_artifacts: false,
        });
    }
    Err(MoveError::conflict(&destination_dir))
}

/// Require canonical storage, which is a file or a directory depending on its format.
fn require_database(session_dir: &Path) -> Result<(), MoveError> {
    if entry_exists(&session_dir.join("session.db"))? {
        Ok(())
    } else {
        Err(unreadable(session_dir))
    }
}

fn unreadable(session_dir: &Path) -> MoveError {
    MoveError::blocked(
        SessionRelocationBlock::Unreadable,
        format!("{} has no canonical storage", session_dir.display()),
    )
}

/// Apply a relocation: staged and verified copy, atomic publish, then source removal.
///
/// `fence` must acquire and hold exclusive maintenance ownership of the session in both locations
/// for the duration of its callback, refusing every live owner, and invoke `apply` while that
/// ownership is held. Relocation touches no session outside that callback, so a session cannot be
/// moved out from under a live owner (`Active workflow execution is ownership-fenced`).
///
/// `apply` reports its own relocation failure through the returned outcome rather than through
/// the caller's error type, so the fence closure only has to decide ownership.
///
/// Only each session's directory and artifact directory are moved, so per-root derived state
/// such as catalogs and search indexes is not carried across (`Derived state is disposable`).
/// Per-root leases and locks are not moved either.
///
/// A symbolic link or special file in either directory blocks that session. An older artifact at
/// the destination that differs is kept under another name when the session itself is not there,
/// and blocks the session otherwise.
///
/// One session's failure does not stop the others; the report has an outcome for each.
///
/// # Errors
///
/// Returns an error, before touching any session, when the roots are identical or the destination
/// root cannot be created.
pub fn relocate_sessions<E, F>(
    source_root: &Path,
    destination_root: &Path,
    plan: &SessionRelocationPlan,
    open_artifact: OpenArtifact,
    fence: F,
) -> Result<SessionRelocationReport, SessionRelocationError<E>>
where
    E: Display,
    F: FnMut(SessionId, &mut dyn FnMut()) -> Result<SessionRelocationOwnership, E>,
{
    relocate_sessions_by(
        source_root,
        destination_root,
        plan,
        open_artifact,
        fence,
        MoveMethod::RenameOnOneDisk,
    )
}

/// How to bring a session directory to the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveMethod {
    /// Rename the source directory when both locations are on one disk, and copy it otherwise.
    RenameOnOneDisk,
    /// Always copy, so that tests cover the path between disks.
    #[cfg(test)]
    Copy,
}

fn relocate_sessions_by<E, F>(
    source_root: &Path,
    destination_root: &Path,
    plan: &SessionRelocationPlan,
    open_artifact: OpenArtifact,
    mut fence: F,
    method: MoveMethod,
) -> Result<SessionRelocationReport, SessionRelocationError<E>>
where
    E: Display,
    F: FnMut(SessionId, &mut dyn FnMut()) -> Result<SessionRelocationOwnership, E>,
{
    if same_root(source_root, destination_root) {
        return Err(SessionRelocationError::SameLocation {
            root: source_root.to_path_buf(),
        });
    }
    create_durable_directory(destination_root).map_err(|error| match error {
        MoveError::Io { path, source } => SessionRelocationError::io(path, source),
        error => SessionRelocationError::io(destination_root, std::io::Error::other(error)),
    })?;
    let mut report = SessionRelocationReport {
        blocked: plan.blocked.clone(),
        ..SessionRelocationReport::default()
    };
    for entry in &plan.relocatable {
        let session_id = entry.session_id;
        let mut outcome = None;
        let ownership = fence(session_id, &mut || {
            outcome = Some(relocate_one_session(
                source_root,
                destination_root,
                session_id,
                open_artifact,
                method,
            ));
        });
        // What the move did counts, whatever the fence says afterwards.
        match (outcome, ownership) {
            (Some(Ok(kept)), _) => {
                report.relocated.push(session_id);
                report.kept_artifacts.extend(kept);
                if session_artifact_dir(source_root, session_id).exists() {
                    report.retained_pinned_artifacts.push(session_id);
                }
            }
            (Some(Err(MoveError::Blocked { reason, detail })), _) => report
                .blocked
                .push(entry.clone().block(reason, Some(detail))),
            (Some(Err(error)), _) => report.failed.push(SessionRelocationFailure {
                session_id,
                error: error.to_string(),
            }),
            (None, Err(error)) => report.failed.push(SessionRelocationFailure {
                session_id,
                error: format!("could not take exclusive ownership of the session: {error}"),
            }),
            // A fence that reported availability without invoking `apply` performed no work; treat
            // it as blocked rather than reporting a relocation that never happened.
            (None, Ok(_)) => report.blocked.push(
                entry
                    .clone()
                    .block(SessionRelocationBlock::BlockedByOwner, None),
            ),
        }
    }
    Ok(report)
}

/// Relocate exactly one session's canonical storage and its session-owned artifacts.
///
/// Returns where older artifacts at the destination were kept.
fn relocate_one_session(
    source_root: &Path,
    destination_root: &Path,
    session_id: SessionId,
    open_artifact: OpenArtifact,
    method: MoveMethod,
) -> Result<Vec<PathBuf>, MoveError> {
    let Some(staging) = StagingClaim::acquire(destination_root, session_id, true)? else {
        return Err(MoveError::blocked(
            SessionRelocationBlock::InProgress,
            "another process is relocating this session; try again when it has finished".to_owned(),
        ));
    };
    abort_at_relocation_crash_boundary("staging_claimed");
    let result = SessionMove {
        source_root,
        destination_root,
        session_id,
        open_artifact,
        staging: &staging,
    }
    .run(method);
    match result {
        Ok(kept) => {
            // The move is complete. Leftover staging is inert, and prune reports it.
            let _ = staging.remove();
            Ok(kept)
        }
        Err(error) => {
            // Free the disk, but keep a journal that a repeated relocation needs.
            if matches!(published_journal(destination_root, session_id), Ok(None)) {
                let _ = staging.remove();
            }
            Err(error)
        }
    }
}

/// One session's move, holding its staging directory in the destination.
struct SessionMove<'a> {
    source_root: &'a Path,
    destination_root: &'a Path,
    session_id: SessionId,
    open_artifact: OpenArtifact,
    staging: &'a StagingClaim,
}

impl SessionMove<'_> {
    fn source_dir(&self) -> PathBuf {
        self.source_root.join(self.session_id.to_string())
    }

    fn destination_dir(&self) -> PathBuf {
        self.destination_root.join(self.session_id.to_string())
    }

    fn source_artifacts(&self) -> PathBuf {
        session_artifact_dir(self.source_root, self.session_id)
    }

    fn destination_artifacts(&self) -> PathBuf {
        session_artifact_dir(self.destination_root, self.session_id)
    }

    fn run(&self, method: MoveMethod) -> Result<Vec<PathBuf>, MoveError> {
        // Look again under the fence: either location may have changed since planning.
        let state = inspect_destination(self.source_root, self.destination_root, self.session_id)?;
        if matches!(state, DestinationState::Absent) {
            require_database(&self.source_dir())?;
        }
        let Some(differing) = state.differing_artifacts() else {
            self.finish_published()?;
            return Ok(Vec::new());
        };
        let artifacts = plan_artifacts(
            &self.source_artifacts(),
            &self.destination_artifacts(),
            self.open_artifact,
            differing,
        )?;
        let kept = artifacts
            .kept_paths()
            .into_iter()
            .map(|path| self.destination_artifacts().join(path))
            .collect();
        if matches!(state, DestinationState::Absent) {
            self.move_session(&artifacts, method)?;
        } else {
            // Without a journal nothing says that the destination got its modes or was synced.
            finish_directories(
                &self.source_dir(),
                &self.destination_dir(),
                &inventory(&self.source_dir())?,
            )?;
            sync_tree(&self.destination_dir())?;
            self.staging.clear()?;
            self.stage_artifacts(&artifacts)?;
            self.publish_artifacts(&artifacts)?;
            self.finish_published()?;
        }
        Ok(kept)
    }

    /// Bring the session and its artifacts to a destination that does not have the session.
    fn move_session(&self, artifacts: &ArtifactPlan, method: MoveMethod) -> Result<(), MoveError> {
        // Whatever an interrupted run left here is incomplete or no longer needed.
        self.staging.clear()?;
        self.write_journal(SessionRelocationStage::Copying, None, None)?;
        inventory(&self.source_dir())?;
        self.stage_artifacts(artifacts)?;
        abort_at_relocation_crash_boundary("artifacts_staged");

        let rename = method == MoveMethod::RenameOnOneDisk
            && directory_identity(&self.source_dir())?.volume()
                == directory_identity(self.destination_root)?.volume();
        if rename {
            self.write_journal(
                SessionRelocationStage::Verified,
                Some(recorded_file_id(&self.source_dir())?),
                None,
            )?;
        } else {
            self.stage_session()?;
        }
        abort_at_relocation_crash_boundary("before_publish");

        self.publish_artifacts(artifacts)?;
        abort_at_relocation_crash_boundary("artifacts_published");

        if rename {
            match self.publish(&self.source_dir()) {
                Ok(()) => {
                    abort_at_relocation_crash_boundary("source_renamed");
                    return self.sync_rename();
                }
                // One volume can still refuse renames, for example between bind mounts.
                Err(MoveError::Io { source, .. }) if source.kind() == ErrorKind::CrossesDevices => {
                    self.stage_session()?;
                }
                Err(error) => return Err(error),
            }
        }
        self.publish(&self.staging.session())?;
        abort_at_relocation_crash_boundary("before_source_unlink");
        self.finish_published()
    }

    fn stage_artifacts(&self, artifacts: &ArtifactPlan) -> Result<(), MoveError> {
        artifacts.stage(
            &self.source_artifacts(),
            &self.destination_artifacts(),
            &self.staging.artifacts(),
        )
    }

    fn publish_artifacts(&self, artifacts: &ArtifactPlan) -> Result<(), MoveError> {
        artifacts.publish(
            &self.source_artifacts(),
            &self.destination_artifacts(),
            &self.staging.artifacts(),
        )
    }

    /// Copy the session into staging and record that it is ready to be published.
    fn stage_session(&self) -> Result<(), MoveError> {
        let source = self.source_dir();
        let staged = self.staging.session();
        let digest = copy_tree(&source, &staged, &inventory(&source)?)?;
        self.staging.sync()?;
        abort_at_relocation_crash_boundary("session_staged");
        self.write_journal(
            SessionRelocationStage::Verified,
            Some(recorded_file_id(&staged)?),
            Some(digest),
        )
    }

    /// Make a complete session directory the canonical one at the destination.
    fn publish(&self, session: &Path) -> Result<(), MoveError> {
        let destination = self.destination_dir();
        rename_no_replace(session, &destination).map_err(|error| {
            if is_occupied(&error) {
                MoveError::conflict(&destination)
            } else {
                MoveError::io(&destination, error)
            }
        })
    }

    /// Sync both ends of the rename that moved the source itself.
    fn sync_rename(&self) -> Result<(), MoveError> {
        sync_directory(self.destination_root)
            .and_then(|()| sync_directory(self.source_root))
            .map_err(|error| MoveError::Unfinished(Box::new(error)))
    }

    /// Make publication durable, and only then remove the source.
    fn finish_published(&self) -> Result<(), MoveError> {
        self.staging
            .sync()
            .and_then(|()| sync_directory(self.destination_root))
            .and_then(|()| self.remove_source())
            .map_err(|error| MoveError::Unfinished(Box::new(error)))
    }

    /// Remove the source session directory, so that no reader ever finds a part of it.
    fn remove_source(&self) -> Result<(), MoveError> {
        let source = self.source_dir();
        let present = entry_exists(&source)?;
        if !present && !entry_exists(&staging_path(self.source_root, self.session_id))? {
            return Ok(());
        }
        let Some(retired) = StagingClaim::acquire(self.source_root, self.session_id, true)? else {
            return Err(MoveError::io(
                staging_path(self.source_root, self.session_id),
                ErrorKind::ResourceBusy.into(),
            ));
        };
        retired.clear()?;
        if present {
            let session = retired.session();
            rename_no_replace(&source, &session).map_err(|error| MoveError::io(&source, error))?;
            sync_directory(self.source_root)?;
            abort_at_relocation_crash_boundary("source_retired");
        }
        retired.remove()?;
        abort_at_relocation_crash_boundary("source_removed");
        Ok(())
    }

    fn write_journal(
        &self,
        stage: SessionRelocationStage,
        published_file_id: Option<String>,
        source_digest: Option<String>,
    ) -> Result<(), MoveError> {
        self.staging.write_journal(&SessionRelocationJournal {
            schema_version: SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION,
            session_id: self.session_id,
            source_root: self.source_root.to_path_buf(),
            destination_root: self.destination_root.to_path_buf(),
            stage,
            published_file_id,
            source_digest,
        })
    }
}

/// Return the session-owned artifact directory for one session under a sessions root.
#[must_use]
pub fn session_artifact_dir(sessions_root: &Path, session_id: SessionId) -> PathBuf {
    sessions_root
        .join(SESSION_ARTIFACTS_DIR)
        .join(session_id.to_string())
}

fn canonical_session_ids<E>(root: &Path) -> Result<Vec<SessionId>, SessionRelocationError<E>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(root)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|source| SessionRelocationError::io(root, source))?;
    Ok(entries
        .into_iter()
        // A linked session directory is planned too, so that it is reported rather than skipped.
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str()?.parse::<SessionId>().ok())
        .collect())
}

fn same_root(left: &Path, right: &Path) -> bool {
    let left = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let right = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    left == right
}

fn abort_at_relocation_crash_boundary(boundary: &str) {
    if std::env::var("BCODE_SESSION_RELOCATION_CRASH_PHASE").as_deref() == Ok(boundary) {
        std::process::abort();
    }
}

#[cfg(test)]
mod tests;
