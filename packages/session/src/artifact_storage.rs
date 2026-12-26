//! Physical artifact containers and atomic maintenance publication.
//!
//! A compressed artifact occupies the same logical path as the raw file, but is a directory with
//! one versioned payload. Old raw-file readers fail closed on the directory. The payload is
//! authoritative artifact content, not a disposable sidecar or a session-history replacement.

use crate::artifact_compression::ArtifactCompression;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::artifact_reader::prepare_artifact_transition;
use crate::artifact_reader::{ArtifactEncoding, ArtifactReader};
use bcode_session_models::{MAX_SESSION_ARTIFACT_RANGE_BYTES, SessionId};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(crate) mod confined;

const PAYLOAD: &str = "content.v1.zstd";

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "artifact storage requires maintenance",
    )
}

fn confined(path: &Path, root: &Path) -> io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(root) || fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(invalid());
    }
    Ok(canonical)
}

#[cfg(unix)]
fn open_content(path: &Path, root: &Path) -> io::Result<(File, ArtifactEncoding)> {
    let relative = path.strip_prefix(root).map_err(|_| invalid())?;
    let file = confined::open_relative(root, relative)?;
    let metadata = file.metadata()?;
    if metadata.is_file() {
        return Ok((file, ArtifactEncoding::Raw));
    }
    if !metadata.is_dir()
        || confined::container_names(&file)? != [std::ffi::OsString::from(PAYLOAD)]
    {
        return Err(invalid());
    }
    let payload = confined::open_child(&file, c"content.v1.zstd", false)?;
    if !payload.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok((payload, ArtifactEncoding::ChunkedZstd))
}

#[cfg(not(unix))]
fn open_content(path: &Path, root: &Path) -> io::Result<(File, ArtifactEncoding)> {
    let path = confined(path, root)?;
    let metadata = fs::symlink_metadata(&path)?;
    let (file, encoding) = if metadata.is_file() {
        (File::open(&path)?, ArtifactEncoding::Raw)
    } else if metadata.is_dir() {
        // An unsupported container must not be treated as empty, raw, or an older version.
        let mut entries = fs::read_dir(&path)?;
        let entry = entries.next().ok_or_else(invalid)??;
        if entry.file_name() != PAYLOAD || entries.next().is_some() {
            return Err(invalid());
        }
        let payload = confined(&entry.path(), &path)?;
        if !fs::symlink_metadata(&payload)?.is_file() {
            return Err(invalid());
        }
        (File::open(payload)?, ArtifactEncoding::ChunkedZstd)
    } else {
        return Err(invalid());
    };
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok((file, encoding))
}

/// Read bounded logical bytes from raw or versioned container storage.
///
/// # Errors
///
/// Rejects unconfined paths, invalid ranges, unknown containers, corrupt compressed content or I/O.
/// Caller must retain session ownership through the actual blocking operation.
pub fn read_artifact_range(
    root: &Path,
    path: &Path,
    offset: u64,
    length: u32,
) -> io::Result<(u64, Vec<u8>)> {
    if length == 0 || length > MAX_SESSION_ARTIFACT_RANGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid artifact range length",
        ));
    }
    let supplied_root = root;
    let root = root.canonicalize()?;
    let relative = path
        .strip_prefix(supplied_root)
        .or_else(|_| path.strip_prefix(&root))
        .map_err(|_| invalid())?;
    let path = root.join(relative);
    let (file, encoding) = open_content(&path, &root)?;
    let mut reader = ArtifactReader::new(file, encoding)?;
    let total = reader.logical_bytes();
    if offset > total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "artifact offset exceeds logical length",
        ));
    }
    reader.seek(SeekFrom::Start(offset))?;
    let mut bytes =
        vec![0; usize::try_from((total - offset).min(u64::from(length))).map_err(|_| invalid())?];
    reader.read_exact(&mut bytes)?;
    Ok((total, bytes))
}

/// Open the logical content of one stored artifact, raw or in a compressed container.
///
/// Returns `None` for a directory that is not an artifact container. The caller must have confined
/// `path` and must retain session ownership while reading.
///
/// # Errors
///
/// * `path` cannot be inspected or opened.
/// * `path` is neither a regular file nor a directory.
/// * A compressed container is damaged or unsupported.
pub fn open_stored_artifact(path: &Path) -> io::Result<Option<ArtifactReader<File>>> {
    if fs::symlink_metadata(path)?.is_dir() {
        let names = fs::read_dir(path)?
            .take(2)
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        if names != [PAYLOAD] {
            return Ok(None);
        }
    }
    let path = path.canonicalize()?;
    let (file, encoding) = open_content(&path, path.parent().ok_or_else(invalid)?)?;
    ArtifactReader::new(file, encoding).map(Some)
}

/// Result of explicit offline artifact maintenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactStorageOutcome {
    /// No replacement was performed because the candidate did not save enough file bytes, or the
    /// session or artifact is younger than the requested age.
    Unchanged,
    /// The candidate was published at the original path.
    Compressed {
        /// File-byte reduction at the authoritative path, excluding filesystem allocation rounding.
        /// Not reclaimed disk: retained prior representations and open readers can keep the source
        /// allocated, while the candidate and filesystem metadata consume additional blocks.
        saved_bytes: u64,
        /// Retained prior representation if post-publication cleanup failed. Never authoritative.
        retained_backup: Option<PathBuf>,
    },
}

async fn acquire_maintenance(
    root: &Path,
    session_id: SessionId,
) -> io::Result<crate::lease::SessionMaintenanceGuard> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = root.canonicalize()?;
        let session = confined(&root.join(session_id.to_string()), &root)?;
        let maintenance = crate::lease::acquire_session_maintenance_guard(&root, session_id)
            .map_err(io::Error::other)?;
        crate::db_path::resolve_existing_session_db(&session.join("session.db"))?;
        Ok(maintenance)
    })
    .await
    .map_err(|_| io::Error::other("artifact maintenance acquisition failed"))?
}

/// Initialize unknown access age conservatively for an otherwise valid idle session.
///
/// This is explicit maintenance metadata, not canonical history repair. Existing access records
/// are never reset or refreshed by discovery, so routine scanning cannot keep sessions hot.
///
/// # Errors
/// Refuses active ownership, unsupported/damaged session storage or access state, and IO failures.
pub async fn initialize_maintenance_access(
    root: &Path,
    session_id: SessionId,
    now_ms: u64,
) -> io::Result<()> {
    initialize_maintenance_access_cancellable(
        root,
        session_id,
        now_ms,
        ArtifactMaintenanceCancellation::default(),
    )
    .await
}

/// Initialize unknown age while retaining registered-reader admission and daemon health.
///
/// Existing records are never refreshed. Cancellation is cooperative: callers must await this
/// future after requesting cancellation so admission outlives the final blocking metadata write.
///
/// # Errors
/// Refuses active ownership/readers, unhealthy acknowledgement, cancellation, incompatible or
/// damaged storage/access metadata, and IO failures. No metadata is initialized on refusal.
pub async fn initialize_maintenance_access_cancellable(
    root: &Path,
    session_id: SessionId,
    now_ms: u64,
    cancellation: ArtifactMaintenanceCancellation,
) -> io::Result<()> {
    cancellation.check()?;
    let maintenance = acquire_maintenance(root, session_id).await?;
    let admission = cancellation.admit_tracking(root, session_id).await?;
    let db = crate::db::SessionDb::open_existing_turso_in_root(session_id, root)
        .await
        .map_err(io::Error::other)?;
    let valid = db.artifact_maintenance_page(None).await;
    let closed = db.database().close().await;
    closed.map_err(io::Error::other)?;
    valid.map_err(io::Error::other)?;
    drop(db);
    cancellation.check()?;
    let root = root.to_path_buf();
    run_cancellable_artifact_work(cancellation.clone(), move || {
        // These capabilities move into the blocking task, not its cancellable async waiter.
        let _maintenance = maintenance;
        let _admission = admission;
        cancellation.check()?;
        crate::storage_access::initialize_session_access(&root, session_id, now_ms)
    })
    .await
}

/// One finite artifact sweep page; subsequent pages retain `through_sequence`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactMaintenancePage {
    /// Captured canonical high-water mark, unchanged while a sweep advances.
    pub through_sequence: u64,
    /// Bounded candidate identities.
    pub references: Vec<(String, String)>,
}

/// Discover candidates under a stable canonical high-water mark.
///
/// # Errors
/// Rejects foreign ownership, unsupported storage, stale projections and IO failures.
pub async fn maintenance_candidates_through(
    root: &Path,
    session_id: SessionId,
    after: Option<(&str, &str)>,
    through: Option<u64>,
) -> io::Result<ArtifactMaintenancePage> {
    let _maintenance = acquire_maintenance(root, session_id).await?;
    let db = crate::db::SessionDb::open_existing_turso_in_root(session_id, root)
        .await
        .map_err(io::Error::other)?;
    let result = async {
        let through_sequence = match through {
            Some(tail) => tail,
            None => db.last_event_sequence().await?.unwrap_or_default(),
        };
        let references = db
            .artifact_maintenance_page_through(after, through_sequence)
            .await?;
        Ok::<_, crate::db::SessionDbError>(ArtifactMaintenancePage {
            through_sequence,
            references,
        })
    }
    .await;
    db.database().close().await.map_err(io::Error::other)?;
    result.map_err(io::Error::other)
}

/// Return a bounded page of finalized artifact identities for offline maintenance.
///
/// # Errors
/// Fails for foreign ownership, unavailable storage, stale projections, or unsupported contracts.
pub async fn maintenance_candidates(
    root: &Path,
    session_id: SessionId,
    after: Option<(&str, &str)>,
) -> io::Result<Vec<(String, String)>> {
    Ok(
        maintenance_candidates_through(root, session_id, after, None)
            .await?
            .references,
    )
}

/// Verify a finalized artifact reference and compress it under one maintenance fence.
///
/// Uses the current session database boundary, rejects stale projections and unsupported writer
/// contracts, and requires explicit completeness and a logical length matching the stored content.
/// Relative, invocation-capability, and historical local references use the same session-owned
/// resolver as application reads, followed by confinement beneath the owning artifact root.
///
/// # Errors
///
/// Returns an error for ownership, compatibility, projection, reference, length, codec or I/O
/// failures. No publication occurs when finalization cannot be verified.
pub async fn compress_finalized_artifact(
    sessions_root: &Path,
    session_id: SessionId,
    artifact_id: &str,
    reference_key: &str,
    compression: ArtifactCompression,
    minimum_saved_bytes: u64,
) -> io::Result<ArtifactStorageOutcome> {
    compress_finalized_artifact_with_age(
        sessions_root,
        session_id,
        artifact_id,
        reference_key,
        compression,
        minimum_saved_bytes,
        None,
    )
    .await
}

/// Cancellation shared between an async maintenance caller and its blocking codec work.
#[derive(Debug, Clone, Default)]
pub struct ArtifactMaintenanceCancellation {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    acknowledgement: Option<crate::storage_daemon_registration::StorageDaemonAcknowledgement>,
}

impl ArtifactMaintenanceCancellation {
    /// Whether daemon-owned work requires admission independently of its age filter.
    #[must_use]
    pub const fn requires_tracking_admission(&self) -> bool {
        self.acknowledgement.is_some()
    }

    /// Attach exact live-daemon health to the operation; all cancellation checkpoints recheck it.
    #[must_use]
    pub fn with_acknowledgement(
        mut self,
        acknowledgement: crate::storage_daemon_registration::StorageDaemonAcknowledgement,
    ) -> Self {
        self.acknowledgement = Some(acknowledgement);
        self
    }

    /// Request cancellation before publication. Committed publication is never rolled back.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Check daemon admission without modifying participant records. Execution must reacquire it.
    ///
    /// # Errors
    /// Reports busy admission, unacknowledged daemons, or invalid/unavailable evidence.
    pub async fn check_tracking_admission(&self, root: &Path, id: SessionId) -> io::Result<()> {
        let _admission = self.admit_tracking(root, id).await?;
        self.check()
    }

    /// Acquire reader-excluding admission for an actual maintenance operation.
    ///
    /// Retain the returned guard through database closure and all blocking I/O. This does not
    /// acquire exclusive session ownership; the caller must independently hold that ownership.
    ///
    /// # Errors
    /// Returns cancellation, unhealthy acknowledgement, busy readers, or invalid tracking evidence.
    pub async fn admit_tracking(
        &self,
        root: &Path,
        id: SessionId,
    ) -> io::Result<crate::storage_admission::StorageMaintenanceAdmission> {
        self.check()?;
        acquire_tracking_admission(root, id).await
    }

    /// Check cooperative cancellation and the retained daemon acknowledgement.
    ///
    /// # Errors
    /// Returns an error when cancellation was requested or acknowledgement is no longer healthy.
    pub fn check(&self) -> io::Result<()> {
        if let Some(acknowledgement) = &self.acknowledgement {
            acknowledgement.check()?;
        }
        if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "artifact maintenance cancelled",
            ))
        } else {
            Ok(())
        }
    }
}

type TrackingAdmission = crate::storage_admission::StorageMaintenanceAdmission;

struct CancelAbandonedWaiter(Option<ArtifactMaintenanceCancellation>);

impl Drop for CancelAbandonedWaiter {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.0 {
            cancellation.cancel();
        }
    }
}

async fn run_cancellable_artifact_work<T: Send + 'static>(
    cancellation: ArtifactMaintenanceCancellation,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let mut waiter = CancelAbandonedWaiter(Some(cancellation));
    let result = tokio::task::spawn_blocking(work).await;
    // A completed operation must not poison a token reused by its caller. An abandoned waiter
    // instead drops the armed guard; the task retains its authority until it observes cancellation.
    waiter.0 = None;
    result.map_err(|_| io::Error::other("artifact maintenance task failed"))?
}

/// Compress a finalized reference only if its durable access age still meets the supplied policy.
///
/// `age` is `(now_ms, minimum_age_ms)`; `None` skips the check.
///
/// # Errors
/// Returns an error for unknown/stale access evidence or any finalized maintenance failure.
#[allow(clippy::too_many_arguments)]
pub async fn compress_finalized_artifact_with_age(
    sessions_root: &Path,
    session_id: SessionId,
    artifact_id: &str,
    reference_key: &str,
    compression: ArtifactCompression,
    minimum_saved_bytes: u64,
    age: Option<(u64, u64)>,
) -> io::Result<ArtifactStorageOutcome> {
    compress_finalized_artifact_cancellable(
        sessions_root,
        session_id,
        artifact_id,
        reference_key,
        compression,
        minimum_saved_bytes,
        age,
        ArtifactMaintenanceCancellation::default(),
    )
    .await
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(
        clippy::unused_async,
        reason = "portable async admission interface rejects unsupported platforms"
    )
)]
pub(crate) async fn acquire_tracking_admission(
    root: &Path,
    id: SessionId,
) -> io::Result<crate::storage_admission::StorageMaintenanceAdmission> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            crate::storage_admission::StorageAdmissionRegistry::admit_session_maintenance(&root, id)
        })
        .await
        .map_err(|_| io::Error::other("storage tracking admission task failed"))?
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (root, id);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "automatic artifact maintenance unavailable",
        ))
    }
}

fn access_age_allows(
    root: &Path,
    session_id: SessionId,
    now_ms: u64,
    minimum_age_ms: u64,
) -> io::Result<bool> {
    let crate::storage_access::StorageAccessObservation::Recorded(record) =
        crate::storage_access::observe_session_access(root, session_id)?
    else {
        return Err(invalid());
    };
    Ok(now_ms
        .checked_sub(record.observed_at_ms)
        .is_some_and(|elapsed| elapsed >= minimum_age_ms))
}

fn verify_reference_checksum(
    reader: &mut impl std::io::Read,
    expected: Option<&str>,
    cancellation: &ArtifactMaintenanceCancellation,
) -> io::Result<()> {
    use sha2::{Digest as _, Sha256};
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        cancellation.check()?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if !hex::encode(digest.finalize()).eq_ignore_ascii_case(expected) {
        return Err(artifact_failure(
            bcode_session_models::ArtifactCompressionFailureReason::ChecksumMismatch,
        ));
    }
    Ok(())
}

/// Typed safe error marker carried internally by artifact maintenance I/O errors.
#[derive(Debug)]
struct ArtifactFailure(bcode_session_models::ArtifactCompressionFailureReason);
impl std::fmt::Display for ArtifactFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}
impl std::error::Error for ArtifactFailure {}

fn original_content_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        artifact_failure(bcode_session_models::ArtifactCompressionFailureReason::ContentMissing)
    } else {
        error
    }
}

fn artifact_failure(reason: bcode_session_models::ArtifactCompressionFailureReason) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, ArtifactFailure(reason))
}

/// Classify an artifact error without exposing paths, provider content, or engine messages.
#[must_use]
pub fn artifact_failure_reason(
    error: &io::Error,
) -> bcode_session_models::ArtifactCompressionFailureReason {
    use bcode_session_models::ArtifactCompressionFailureReason as Reason;
    if let Some(marker) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<ArtifactFailure>())
    {
        return marker.0;
    }
    match error.kind() {
        io::ErrorKind::NotFound => Reason::NotFound,
        io::ErrorKind::PermissionDenied => Reason::PermissionDenied,
        io::ErrorKind::WouldBlock => Reason::Busy,
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => Reason::InvalidData,
        io::ErrorKind::Interrupted => Reason::Cancelled,
        io::ErrorKind::TimedOut => Reason::Timeout,
        io::ErrorKind::Unsupported => Reason::Unsupported,
        _ => Reason::Io,
    }
}

async fn maintenance_admission(
    cancellation: &ArtifactMaintenanceCancellation,
    root: &Path,
    id: SessionId,
    age_filtered: bool,
) -> io::Result<Option<TrackingAdmission>> {
    if age_filtered || cancellation.requires_tracking_admission() {
        cancellation
            .admit_tracking(root, id)
            .await
            .map(Some)
            .map_err(|_| {
                artifact_failure(
                    bcode_session_models::ArtifactCompressionFailureReason::AdmissionUnavailable,
                )
            })
    } else {
        Ok(None)
    }
}

/// Run verified maintenance with end-to-end cooperative cancellation.
///
/// # Errors
/// Returns the same safety/IO failures as age-checked maintenance, or `Interrupted` if cancelled
/// before publication. Age-based calls additionally require a complete clean admission registry;
/// active, dirty, unknown, or over-budget registries block publication. The registry guard is moved
/// into blocking work and held until physical completion. The caller must await cancellation.
#[allow(clippy::too_many_arguments)]
pub async fn compress_finalized_artifact_cancellable(
    sessions_root: &Path,
    session_id: SessionId,
    artifact_id: &str,
    reference_key: &str,
    compression: ArtifactCompression,
    minimum_saved_bytes: u64,
    age: Option<(u64, u64)>,
    cancellation: ArtifactMaintenanceCancellation,
) -> io::Result<ArtifactStorageOutcome> {
    use bcode_session_models::ArtifactCompressionFailureReason as Reason;
    cancellation.check()?;
    let root = sessions_root.canonicalize()?;
    // Age-based calls are automatic policy work. Admission is enforced here so a scheduler cannot
    // bypass failed tracking by calling the storage operation directly.
    let admission = maintenance_admission(&cancellation, &root, session_id, age.is_some()).await?;
    let maintenance = acquire_maintenance(&root, session_id)
        .await
        .map_err(|_| artifact_failure(Reason::OwnershipUnavailable))?;
    cancellation.check()?;
    if let Some((now_ms, minimum_age_ms)) = age
        && !access_age_allows(&root, session_id, now_ms, minimum_age_ms)?
    {
        return Ok(ArtifactStorageOutcome::Unchanged);
    }
    let db = crate::db::SessionDb::open_existing_turso_in_root(session_id, &root)
        .await
        .map_err(io::Error::other)?;
    let reference_result = db
        .finalized_artifact_reference(artifact_id, reference_key)
        .await;
    let finalized_age = if age.is_some() {
        match &reference_result {
            Ok(Some(reference)) => Some(
                db.artifact_finalized_at_ms(reference.finalized_event_seq)
                    .await,
            ),
            _ => None,
        }
    } else {
        None
    };
    let close_result = db.database().close().await;
    close_result.map_err(io::Error::other)?;
    if let (Some((now_ms, minimum_age_ms)), Some(timestamp)) = (age, finalized_age) {
        let timestamp = timestamp.map_err(io::Error::other)?;
        if now_ms
            .checked_sub(timestamp)
            .is_none_or(|elapsed| elapsed < minimum_age_ms)
        {
            return Ok(ArtifactStorageOutcome::Unchanged);
        }
    }
    let reference = reference_result
        .map_err(|_| artifact_failure(Reason::ReferenceInspection))?
        .ok_or_else(|| artifact_failure(Reason::ReferenceMissing))?;
    if reference.complete != Some(true) || reference.availability.as_deref() != Some("complete") {
        return Err(artifact_failure(Reason::NotFinalized));
    }
    let artifacts = confined(
        &root.join("session-artifacts").join(session_id.to_string()),
        &root,
    )
    .map_err(original_content_error)?;
    let resolved = crate::artifact_reference::resolve_artifact_reference(
        &reference
            .storage_uri
            .ok_or_else(|| artifact_failure(Reason::InvalidReference))?,
        &artifacts,
    )
    .map_err(|_| artifact_failure(Reason::InvalidReference))?;
    let resolved = confined(&resolved, &artifacts).map_err(original_content_error)?;
    let relative = resolved
        .strip_prefix(&artifacts)
        .map_err(|_| invalid())?
        .to_path_buf();
    let expected_bytes = reference
        .byte_len
        .ok_or_else(|| artifact_failure(Reason::MissingLength))?;
    let expected_checksum = reference.checksum_sha256;
    run_cancellable_artifact_work(cancellation.clone(), move || {
        cancellation.check()?;
        cancellation.check()?;
        let artifacts = confined(
            &root.join("session-artifacts").join(session_id.to_string()),
            &root,
        )?;
        let (file, encoding) =
            open_content(&artifacts.join(&relative), &artifacts).map_err(original_content_error)?;
        let mut reader = ArtifactReader::new(file, encoding)?;
        if reader.logical_bytes() != expected_bytes {
            return Err(artifact_failure(Reason::LengthMismatch));
        }
        verify_reference_checksum(&mut reader, expected_checksum.as_deref(), &cancellation)?;
        drop(reader);
        let result = compress_artifact_with_maintenance(
            &root,
            session_id,
            &relative,
            compression,
            minimum_saved_bytes,
            || cancellation.check(),
            maintenance,
        );
        drop(admission);
        result
    })
    .await
}

/// Compress one finalized artifact during explicit offline maintenance.
///
/// Acquires the owning session's maintenance fence before opening any artifact, verifies the
/// candidate against original content, syncs it, and atomically exchanges the two representations.
/// The logical path remains authoritative before and after a crash. Staging paths are never read
/// as fallback. Cancellation before exchange leaves the original intact; after exchange publication
/// is committed and cleanup is best-effort. Readers must hold session ownership, and callers must
/// have established that this artifact is finalized and belongs to the current canonical session.
///
/// # Errors
///
/// Fails without publication for unsupported platforms, active/unverifiable ownership, missing
/// canonical storage, path escape, existing staging residue, nonregular input, insufficient
/// integrity, cancellation, or I/O. A post-exchange sync error reports failure with the original
/// path still authoritative and the prior representation retained for explicit maintenance.
pub fn compress_session_artifact(
    sessions_root: &Path,
    session_id: SessionId,
    relative_artifact_path: &Path,
    compression: ArtifactCompression,
    minimum_saved_bytes: u64,
    mut check_cancelled: impl FnMut() -> io::Result<()>,
) -> io::Result<ArtifactStorageOutcome> {
    check_cancelled()?;
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic artifact exchange is unavailable",
        ));
    }
    if relative_artifact_path
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || relative_artifact_path.as_os_str().is_empty()
    {
        return Err(invalid());
    }
    let sessions_root = sessions_root.canonicalize()?;
    let session = confined(&sessions_root.join(session_id.to_string()), &sessions_root)?;
    let maintenance = crate::lease::acquire_session_maintenance_guard(&sessions_root, session_id)
        .map_err(io::Error::other)?;
    crate::db_path::resolve_existing_session_db(&session.join("session.db"))?;
    compress_artifact_with_maintenance(
        &sessions_root,
        session_id,
        relative_artifact_path,
        compression,
        minimum_saved_bytes,
        check_cancelled,
        maintenance,
    )
}

/// Deliberately conservative scratch allowance, not a prediction of compression ratio or codec
/// layout. Keep the complete source, allow twice the logical content for candidate expansion, and
/// leave a filesystem cushion. Checked arithmetic rejects impossible work before staging exists.
#[cfg(unix)]
fn artifact_scratch_bytes(logical_bytes: u64) -> io::Result<u64> {
    logical_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(crate::storage_usage::MIN_MAINTENANCE_HEADROOM_BYTES))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "artifact scratch allowance overflow",
            )
        })
}

#[cfg(unix)]
fn compress_artifact_with_maintenance(
    sessions_root: &Path,
    session_id: SessionId,
    relative_artifact_path: &Path,
    compression: ArtifactCompression,
    minimum_saved_bytes: u64,
    mut check_cancelled: impl FnMut() -> io::Result<()>,
    _maintenance: crate::lease::SessionMaintenanceGuard,
) -> io::Result<ArtifactStorageOutcome> {
    let root = confined(
        &sessions_root
            .join("session-artifacts")
            .join(session_id.to_string()),
        sessions_root,
    )?;
    let path = confined(&root.join(relative_artifact_path), &root)?;
    let parent = path.parent().ok_or_else(invalid)?;
    let parent_handle = confined::open_parent(&root, parent)?;
    let name = path
        .file_name()
        .ok_or_else(invalid)?
        .to_str()
        .ok_or_else(invalid)?;
    let staging = parent.join(format!(".{name}.compression-pending"));
    let (mut original, encoding) = open_content(&path, &root)?;
    let source_name = std::ffi::CString::new(name).map_err(|_| invalid())?;
    let staging_name =
        std::ffi::CString::new(format!(".{name}.compression-pending")).map_err(|_| invalid())?;
    let source_object = confined::open_child(&parent_handle, &source_name, false)?;
    let source_content = if source_object.metadata()?.is_dir() {
        confined::open_child(&source_object, c"content.v1.zstd", false)?
    } else {
        source_object.try_clone()?
    };
    if !confined::same_object(&original, &source_content)? {
        return Err(invalid());
    }
    ensure_artifact_headroom(&parent_handle, &mut original, encoding)?;
    check_cancelled()?;
    let (staging_object, mut candidate) =
        confined::create_candidate(&parent_handle, &staging_name)?;
    let result = (|| {
        let outcome = prepare_artifact_transition(
            &mut original,
            encoding,
            &mut candidate,
            compression,
            minimum_saved_bytes,
            &mut check_cancelled,
        )?;
        let Some(saved_bytes) = outcome.saved_bytes else {
            return Ok(None);
        };
        candidate.sync_all()?;
        staging_object.sync_all()?;
        check_cancelled()?;
        Ok(Some(saved_bytes))
    })();
    let saved_bytes = match result {
        Ok(Some(saved_bytes)) => saved_bytes,
        Ok(None) => {
            confined::remove_owned(
                &parent_handle,
                &staging_name,
                &staging_object,
                Some(&candidate),
            )?;
            return Ok(ArtifactStorageOutcome::Unchanged);
        }
        Err(error) => {
            let _ = confined::remove_owned(
                &parent_handle,
                &staging_name,
                &staging_object,
                Some(&candidate),
            );
            return Err(error);
        }
    };
    #[cfg(test)]
    crash_boundary("prepared");
    confined::verify_child(&parent_handle, &source_name, &source_object)?;
    confined::verify_child(&parent_handle, &staging_name, &staging_object)?;
    confined::verify_child(&staging_object, c"content.v1.zstd", &candidate)?;
    exchange(&parent_handle, parent, &path, &staging)?;
    #[cfg(test)]
    crash_boundary("exchanged");
    parent_handle.sync_all()?;
    #[cfg(test)]
    crash_boundary("committed");
    drop(original);
    let retained_backup = if confined::remove_owned(
        &parent_handle,
        &staging_name,
        &source_object,
        Some(&source_content),
    )
    .is_ok()
    {
        parent_handle.sync_all()?;
        None
    } else {
        Some(staging)
    };
    Ok(ArtifactStorageOutcome::Compressed {
        saved_bytes,
        retained_backup,
    })
}

#[cfg(unix)]
fn ensure_artifact_headroom(
    parent: &File,
    original: &mut File,
    encoding: ArtifactEncoding,
) -> io::Result<()> {
    let scratch_bytes =
        artifact_scratch_bytes(ArtifactReader::new(original, encoding)?.logical_bytes())?;
    crate::storage_usage::ensure_storage_headroom(parent, scratch_bytes)
}

#[cfg(not(unix))]
fn compress_artifact_with_maintenance(
    _sessions_root: &Path,
    _session_id: SessionId,
    _relative_artifact_path: &Path,
    _compression: ArtifactCompression,
    _minimum_saved_bytes: u64,
    _check_cancelled: impl FnMut() -> io::Result<()>,
    _maintenance: crate::lease::SessionMaintenanceGuard,
) -> io::Result<ArtifactStorageOutcome> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "confined artifact publication unavailable",
    ))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
fn crash_boundary(phase: &str) {
    if std::env::var("BCODE_ARTIFACT_CRASH_PHASE").as_deref() == Ok(phase) {
        // Exit without unwinding: neither local cleanup nor lease destructors may run.
        std::process::exit(91);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn exchange(parent: &File, parent_path: &Path, left: &Path, right: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let pinned = parent.metadata()?;
    let current = fs::symlink_metadata(parent_path)?;
    if !current.is_dir()
        || pinned.dev() != current.dev()
        || pinned.ino() != current.ino()
        || left.parent() != Some(parent_path)
        || right.parent() != Some(parent_path)
    {
        return Err(invalid());
    }
    let left = std::ffi::CString::new(left.file_name().ok_or_else(invalid)?.as_bytes())
        .map_err(|_| invalid())?;
    let right = std::ffi::CString::new(right.file_name().ok_or_else(invalid)?.as_bytes())
        .map_err(|_| invalid())?;
    // SAFETY: names are single NUL-terminated components and parent is a pinned directory handle.
    // Neither syscall traverses a tool-controlled parent path during atomic exchange.
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            left.as_ptr(),
            parent.as_raw_fd(),
            right.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            left.as_ptr(),
            parent.as_raw_fd(),
            right.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn stored_artifacts_open_alike_raw_and_compressed() {
        let root = tempfile::tempdir().expect("root");
        let content = vec![42; 600_000];
        let raw = root.path().join("raw");
        fs::write(&raw, &content).expect("raw");
        let container = root.path().join("container");
        fs::create_dir(&container).expect("container");
        crate::artifact_compression::encode_artifact(
            &mut content.as_slice(),
            &mut File::create(container.join(PAYLOAD)).expect("payload"),
            content.len() as u64,
            ArtifactCompression::Light,
            || Ok(()),
        )
        .expect("encode");
        for path in [&raw, &container] {
            let mut read = Vec::new();
            open_stored_artifact(path)
                .expect("open")
                .expect("artifact")
                .read_to_end(&mut read)
                .expect("read");
            assert_eq!(read, content);
        }
        assert!(
            open_stored_artifact(root.path())
                .expect("directory")
                .is_none()
        );
        fs::write(container.join(PAYLOAD), b"damaged").expect("damage");
        let error = open_stored_artifact(&container).err().expect("damaged");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        ));
    }

    #[cfg(unix)]
    #[test]
    fn scratch_allowance_keeps_source_and_rejects_overflow() {
        let cushion = crate::storage_usage::MIN_MAINTENANCE_HEADROOM_BYTES;
        assert_eq!(artifact_scratch_bytes(0).expect("empty"), cushion);
        assert_eq!(
            artifact_scratch_bytes(4096).expect("allowance"),
            8192 + cushion
        );
        assert_eq!(
            artifact_scratch_bytes(u64::MAX)
                .expect_err("overflow")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn artifact_diagnostics_are_typed_and_secret_safe() {
        use bcode_session_models::ArtifactCompressionFailureReason as Reason;
        for (kind, reason) in [
            (io::ErrorKind::NotFound, Reason::NotFound),
            (io::ErrorKind::PermissionDenied, Reason::PermissionDenied),
            (io::ErrorKind::WouldBlock, Reason::Busy),
            (io::ErrorKind::Interrupted, Reason::Cancelled),
        ] {
            let error = io::Error::new(kind, "secret path and credentials");
            assert_eq!(artifact_failure_reason(&error), reason);
        }
        let error = artifact_failure(Reason::MissingLength);
        assert_eq!(artifact_failure_reason(&error), Reason::MissingLength);
        let error = verify_reference_checksum(
            &mut b"actual".as_slice(),
            Some(&"0".repeat(64)),
            &ArtifactMaintenanceCancellation::default(),
        )
        .expect_err("mismatch");
        assert_eq!(artifact_failure_reason(&error), Reason::ChecksumMismatch);
    }

    #[test]
    fn reference_checksum_rejects_damaged_or_malformed_original_evidence() {
        use sha2::{Digest as _, Sha256};
        let bytes = b"original terminal output";
        let expected = hex::encode(Sha256::digest(bytes));
        let cancellation = ArtifactMaintenanceCancellation::default();
        verify_reference_checksum(&mut bytes.as_slice(), Some(&expected), &cancellation)
            .expect("checksum");
        verify_reference_checksum(
            &mut bytes.as_slice(),
            Some(&expected.to_uppercase()),
            &cancellation,
        )
        .expect("uppercase");
        assert!(
            verify_reference_checksum(
                &mut b"damaged terminal output".as_slice(),
                Some(&expected),
                &cancellation
            )
            .is_err()
        );
        for bad in ["", "abc123", &"g".repeat(64)] {
            assert!(
                verify_reference_checksum(&mut bytes.as_slice(), Some(bad), &cancellation).is_err()
            );
        }
        cancellation.cancel();
        assert_eq!(
            verify_reference_checksum(&mut bytes.as_slice(), Some(&expected), &cancellation)
                .expect_err("cancelled")
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[tokio::test]
    async fn abandoned_conversion_waiter_signals_cancellation_without_releasing_task_ownership() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let owned_root = root.path().to_path_buf();
        let cancellation = ArtifactMaintenanceCancellation::default();
        let work_cancellation = cancellation.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, finish) = std::sync::mpsc::channel();
        let (done, completed) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(run_cancellable_artifact_work(
            cancellation.clone(),
            move || {
                let maintenance = crate::lease::acquire_session_maintenance_guard(&owned_root, id)
                    .map_err(io::Error::other)?;
                started.send(()).expect("started");
                finish
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("finish");
                let result = work_cancellation.check();
                drop(maintenance);
                done.send(result.as_ref().err().map(io::Error::kind))
                    .expect("done");
                result
            },
        ));
        ready.await.expect("ready");
        waiter.abort();
        assert!(waiter.await.expect_err("aborted").is_cancelled());
        assert_eq!(
            cancellation.check().expect_err("cancel requested").kind(),
            io::ErrorKind::Interrupted
        );
        let probe_root = root.path().to_path_buf();
        assert!(
            tokio::task::spawn_blocking(move || crate::lease::acquire_session_lease(
                &probe_root,
                id,
                &crate::lease::SessionLeaseOwnerContext::default()
            )
            .is_err())
            .await
            .expect("ownership probe")
        );
        release.send(()).expect("release task");
        assert_eq!(
            completed.await.expect("completed"),
            Some(io::ErrorKind::Interrupted)
        );
        drop(
            crate::lease::acquire_session_maintenance_guard(root.path(), id)
                .expect("ownership released"),
        );
    }

    #[tokio::test]
    async fn completed_conversion_does_not_cancel_shared_token() {
        let cancellation = ArtifactMaintenanceCancellation::default();
        assert_eq!(
            run_cancellable_artifact_work(cancellation.clone(), || Ok(42))
                .await
                .expect("complete"),
            42
        );
        cancellation.check().expect("not cancelled");
    }

    #[tokio::test]
    async fn cancelled_verified_maintenance_does_not_touch_missing_storage() {
        let root = tempfile::tempdir().expect("root");
        let cancellation = ArtifactMaintenanceCancellation::default();
        cancellation.cancel();
        let id = SessionId::new();
        let error = compress_finalized_artifact_cancellable(
            root.path(),
            id,
            "artifact",
            "recording",
            ArtifactCompression::Light,
            1,
            None,
            cancellation,
        )
        .await
        .expect_err("cancelled");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read_dir(root.path()).expect("root entries").count(), 0);
    }

    #[test]
    fn publication_rejects_replaced_parent_without_touching_replacement() {
        let root = tempfile::tempdir().expect("root");
        let parent = root.path().join("parent");
        fs::create_dir(&parent).expect("parent");
        fs::write(parent.join("raw"), b"original").expect("raw");
        fs::create_dir(parent.join("candidate")).expect("candidate");
        let pinned = File::open(&parent).expect("pin");
        fs::rename(&parent, root.path().join("moved")).expect("move parent");
        fs::create_dir(&parent).expect("replacement");
        fs::write(parent.join("raw"), b"replacement").expect("replacement raw");
        fs::create_dir(parent.join("candidate")).expect("replacement candidate");
        assert!(
            exchange(
                &pinned,
                &parent,
                &parent.join("raw"),
                &parent.join("candidate")
            )
            .is_err()
        );
        assert_eq!(
            fs::read(parent.join("raw")).expect("untouched replacement"),
            b"replacement"
        );
        assert_eq!(
            fs::read(root.path().join("moved/raw")).expect("untouched original"),
            b"original"
        );
    }

    #[tokio::test]
    async fn directory_layout_admits_maintenance_and_rejects_unknown_format() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let directory = root.path().join(id.to_string()).join("session.db");
        fs::create_dir_all(&directory).expect("directory");
        fs::write(directory.join("data.db"), b"fixture").expect("database");
        fs::write(directory.join("format"), b"BCODE_SESSION_DB 1\n").expect("format");
        let maintenance = acquire_maintenance(root.path(), id).await.expect("admit");
        assert!(crate::lease::acquire_session_maintenance_guard(root.path(), id).is_err());
        drop(maintenance);
        fs::write(directory.join("format"), b"BCODE_SESSION_DB 2\n").expect("future");
        assert!(acquire_maintenance(root.path(), id).await.is_err());
        assert_eq!(fs::read(directory.join("data.db")).unwrap(), b"fixture");
        assert_eq!(
            fs::read(directory.join("format")).unwrap(),
            b"BCODE_SESSION_DB 2\n"
        );
        // Failed representation validation must release the maintenance lease.
        assert!(crate::lease::acquire_session_maintenance_guard(root.path(), id).is_ok());
    }

    #[tokio::test]
    async fn verified_maintenance_rejects_corrupt_canonical_storage_without_publication() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let session = root.path().join(id.to_string());
        fs::create_dir(&session).expect("session");
        fs::write(session.join("session.db"), b"not a database").expect("database");
        let artifacts = root.path().join("session-artifacts").join(id.to_string());
        fs::create_dir_all(&artifacts).expect("artifacts");
        let bytes = vec![42; 100_000];
        fs::write(artifacts.join("recording"), &bytes).expect("raw");
        assert!(
            compress_finalized_artifact(
                root.path(),
                id,
                "artifact",
                "recording",
                ArtifactCompression::Light,
                1
            )
            .await
            .is_err()
        );
        assert_eq!(
            fs::read(artifacts.join("recording")).expect("unchanged"),
            bytes
        );
        assert!(!artifacts.join(".recording.compression-pending").exists());
    }

    #[test]
    fn crash_child() {
        let Ok(root) = std::env::var("BCODE_ARTIFACT_CRASH_ROOT") else {
            return;
        };
        let id: SessionId = std::env::var("BCODE_ARTIFACT_CRASH_SESSION")
            .expect("session")
            .parse()
            .expect("id");
        compress_session_artifact(
            Path::new(&root),
            id,
            Path::new("recording"),
            ArtifactCompression::Light,
            1,
            || Ok(()),
        )
        .expect("child compression");
        panic!("crash boundary was not reached");
    }

    #[test]
    fn process_crashes_keep_exactly_one_logical_authority() {
        for phase in ["prepared", "exchanged", "committed"] {
            let root = tempfile::tempdir().expect("root");
            let id = SessionId::new();
            let session = root.path().join(id.to_string());
            fs::create_dir(&session).expect("session");
            fs::write(session.join("session.db"), b"fixture").expect("database");
            let artifacts = root.path().join("session-artifacts").join(id.to_string());
            fs::create_dir_all(&artifacts).expect("artifacts");
            let bytes = "terminal crash fixture 世界\n".repeat(40_000).into_bytes();
            let path = artifacts.join("recording");
            fs::write(&path, &bytes).expect("original");
            let status =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "artifact_storage::tests::crash_child",
                        "--nocapture",
                    ])
                    .env("BCODE_ARTIFACT_CRASH_ROOT", root.path())
                    .env("BCODE_ARTIFACT_CRASH_SESSION", id.to_string())
                    .env("BCODE_ARTIFACT_CRASH_PHASE", phase)
                    .status()
                    .expect("child");
            assert_eq!(status.code(), Some(91), "{phase}");
            assert_eq!(path.is_file(), phase == "prepared");
            let pending = artifacts.join(".recording.compression-pending");
            assert!(pending.exists());
            let mut actual = Vec::new();
            let mut offset = 0;
            while offset < bytes.len() as u64 {
                let (_, block) = read_artifact_range(&artifacts, &path, offset, 65536)
                    .expect("authoritative read");
                offset += block.len() as u64;
                actual.extend(block);
            }
            assert_eq!(actual, bytes, "{phase}");
            // Process death released maintenance ownership, but residue blocks a new conversion.
            assert!(crate::lease::acquire_session_maintenance_guard(root.path(), id).is_ok());
            assert!(
                compress_session_artifact(
                    root.path(),
                    id,
                    Path::new("recording"),
                    ArtifactCompression::Deep,
                    1,
                    || Ok(())
                )
                .is_err()
            );
            assert!(pending.exists());
            assert_eq!(
                fs::read(session.join("session.db")).expect("database unchanged"),
                b"fixture"
            );
        }
    }

    #[test]
    fn publishes_at_same_path_and_reads_original_bytes() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let session = root.path().join(id.to_string());
        fs::create_dir(&session).expect("session");
        fs::write(session.join("session.db"), b"fixture").expect("database");
        let artifacts = root.path().join("session-artifacts").join(id.to_string());
        fs::create_dir_all(&artifacts).expect("artifacts");
        let bytes = "terminal 世界\n".repeat(100_000).into_bytes();
        let path = artifacts.join("recording.bin");
        fs::write(&path, &bytes).expect("original");
        // An older daemon may already have opened the raw inode before maintenance starts.
        // Atomic publication must neither invalidate that descriptor nor expose compressed bytes.
        let mut old_reader = File::open(&path).expect("pre-transition raw reader");
        let outcome = compress_session_artifact(
            root.path(),
            id,
            Path::new("recording.bin"),
            ArtifactCompression::Light,
            4096,
            || Ok(()),
        )
        .expect("compress");
        assert!(matches!(
            outcome,
            ArtifactStorageOutcome::Compressed {
                retained_backup: None,
                ..
            }
        ));
        assert!(path.is_dir());
        assert!(fs::read(&path).is_err());
        for offset in [0, 262_140, bytes.len() as u64 - 7] {
            let (total, actual) =
                read_artifact_range(&artifacts, &path, offset, 32).expect("range");
            assert_eq!(total, bytes.len() as u64);
            let start = usize::try_from(offset).expect("offset");
            assert_eq!(actual, bytes[start..bytes.len().min(start + 32)]);
        }
        let _ = compress_session_artifact(
            root.path(),
            id,
            Path::new("recording.bin"),
            ArtifactCompression::Deep,
            1,
            || Ok(()),
        )
        .expect("deep");
        assert_eq!(
            read_artifact_range(&artifacts, &path, 0, 32)
                .expect("deep read")
                .1,
            bytes[..32]
        );
        // A cached path used after either transition must fail as a raw-file read. A descriptor
        // opened before publication still addresses the original inode, even after backup cleanup.
        assert!(fs::read(&path).is_err());
        for offset in [0, 262_140, bytes.len() as u64 - 7] {
            old_reader.seek(SeekFrom::Start(offset)).expect("old seek");
            let mut actual = [0; 7];
            old_reader.read_exact(&mut actual).expect("old raw read");
            let start = usize::try_from(offset).expect("offset");
            assert_eq!(actual, bytes[start..start + 7]);
        }
        drop(old_reader);
        assert_eq!(
            fs::read(session.join("session.db")).expect("canonical"),
            b"fixture"
        );
    }

    #[test]
    fn cancellation_and_staging_residue_preserve_raw_authority() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let session = root.path().join(id.to_string());
        fs::create_dir(&session).expect("session");
        fs::write(session.join("session.db"), b"fixture").expect("database");
        let artifacts = root.path().join("session-artifacts").join(id.to_string());
        fs::create_dir_all(&artifacts).expect("artifacts");
        let path = artifacts.join("recording");
        let bytes = vec![42; 1_000_000];
        fs::write(&path, &bytes).expect("raw");
        let mut calls = 0;
        assert!(
            compress_session_artifact(
                root.path(),
                id,
                Path::new("recording"),
                ArtifactCompression::Light,
                1,
                || {
                    calls += 1;
                    if calls == 4 {
                        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
                    } else {
                        Ok(())
                    }
                }
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).expect("original"), bytes);
        let pending = artifacts.join(".recording.compression-pending");
        assert!(!pending.exists());
        fs::create_dir(&pending).expect("residue");
        fs::write(pending.join("unknown"), b"preserve").expect("unknown");
        assert!(
            compress_session_artifact(
                root.path(),
                id,
                Path::new("recording"),
                ArtifactCompression::Light,
                1,
                || Ok(())
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).expect("original"), bytes);
        assert_eq!(
            fs::read(pending.join("unknown")).expect("preserved"),
            b"preserve"
        );
    }

    #[test]
    fn refuses_live_owner_and_unknown_container() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let session = root.path().join(id.to_string());
        fs::create_dir(&session).expect("session");
        fs::write(session.join("session.db"), b"fixture").expect("database");
        let _owner = crate::lease::acquire_session_lease(
            root.path(),
            id,
            &crate::lease::SessionLeaseOwnerContext::default(),
        )
        .expect("owner");
        assert!(
            compress_session_artifact(
                root.path(),
                id,
                Path::new("recording"),
                ArtifactCompression::Light,
                1,
                || Ok(())
            )
            .is_err()
        );
        let unknown = root.path().join("unknown");
        fs::create_dir(&unknown).expect("unknown");
        fs::write(unknown.join("content.v99.zstd"), b"future").expect("future");
        assert!(read_artifact_range(root.path(), &unknown, 0, 1).is_err());
    }
}
