//! Bounded collection of cached daemon images.
//!
//! Every process that pins its executable publishes a copy under `daemon-images/` the first
//! time its build runs against a state location, so each new build adds one image. Collection
//! keeps every image a live process uses plus the few most recently used others, and removes
//! the rest, so the cache stays bounded however many builds run.
//!
//! Liveness comes from per-image lease files: a process using an image holds a shared lock on
//! its lease until it exits (the kernel releases it on exit or crash). Processes take that lock
//! only while holding the global image lock shared, and collection runs only while holding the
//! global image lock exclusively. So while collection runs no lease can be acquired, and an
//! image whose lease collection can lock exclusively has no user and cannot gain one before
//! collection finishes.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{DaemonLifecycleError, image_lease_path, open_image_lease};

/// Unused images kept besides live ones, so returning to a recently used build does not
/// republish it.
///
/// Live images are never counted or removed. The bound is a count, not bytes: an image is one
/// executable (up to about 1 GB for a debug build), so this caps unused images at a few GB.
pub const RETAINED_UNUSED_DAEMON_IMAGES: usize = 3;

const PUBLICATION_LOCK_FILE: &str = "publication.lock";

struct UnusedImage {
    /// The image directory (or a legacy bare executable) to remove.
    entry: PathBuf,
    directory: bool,
    executable: PathBuf,
    /// Exclusively locked: proves the image unused for as long as it is held.
    _lease: fs::File,
    last_used: SystemTime,
}

/// Remove unused daemon images beyond the `retain_unused` most recently used ones.
///
/// The caller holds the global image lock exclusively and supplies retention evidence:
/// executables named by daemon records or the current process, and artifact identities whose
/// images must all be kept. Images without a lease file predate leases and are kept, since
/// nothing proves them unused. An image's last use is its lease's modification time, which
/// every acquisition of the lease refreshes.
///
/// # Errors
///
/// Returns an error when removing an image fails.
pub fn collect_daemon_images(
    state_dir: &Path,
    retained: &BTreeSet<PathBuf>,
    retained_artifact_ids: &BTreeSet<String>,
    retain_unused: usize,
) -> Result<usize, DaemonLifecycleError> {
    let root = state_dir.join("daemon-images");
    let namespaces = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(DaemonLifecycleError::Io { path: root, source }),
    };
    let mut namespace_dirs = Vec::new();
    let mut unused = Vec::new();
    for namespace in namespaces.flatten() {
        if !namespace.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        // The namespace directory name is the artifact identity that owns these images. Durable
        // work fenced to this artifact keeps every image under it, because recovery requires
        // launching a daemon of exactly this identity.
        if namespace
            .file_name()
            .to_str()
            .is_some_and(|artifact_id| retained_artifact_ids.contains(artifact_id))
        {
            continue;
        }
        namespace_dirs.push(namespace.path());
        let Ok(images) = fs::read_dir(namespace.path()) else {
            continue;
        };
        for image in images.flatten() {
            let entry = image.path();
            let directory = image.file_type().is_ok_and(|kind| kind.is_dir());
            let executable = if directory {
                entry.join(if cfg!(windows) { "bcode.exe" } else { "bcode" })
            } else {
                entry.clone()
            };
            if retained.contains(&executable) {
                continue;
            }
            // Missing or unreadable leases (pre-lease images, publication locks, interrupted
            // temporaries) and held leases (live users) all preserve the image.
            let Ok(lease) = open_image_lease(state_dir, &executable, false) else {
                continue;
            };
            if lease.try_lock().is_err() {
                continue;
            }
            let last_used = lease
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            unused.push(UnusedImage {
                entry,
                directory,
                executable,
                _lease: lease,
                last_used,
            });
        }
    }
    unused.sort_by(|left, right| {
        right
            .last_used
            .cmp(&left.last_used)
            .then_with(|| left.entry.cmp(&right.entry))
    });
    let mut removed = 0;
    for image in unused.into_iter().skip(retain_unused) {
        remove_image(state_dir, &image)?;
        removed += 1;
    }
    for namespace in namespace_dirs {
        remove_empty_namespace(&namespace);
    }
    Ok(removed)
}

fn remove_image(state_dir: &Path, image: &UnusedImage) -> Result<(), DaemonLifecycleError> {
    if image.directory {
        fs::remove_dir_all(&image.entry)
    } else {
        fs::remove_file(&image.entry)
    }
    .map_err(|source| DaemonLifecycleError::Io {
        path: image.entry.clone(),
        source,
    })?;
    // Unlinking the lease cannot split its lock domain: it is locked exclusively here, and no
    // process can open it until the global image lock is released.
    if let Ok(lease_path) = image_lease_path(state_dir, &image.executable) {
        let _ = fs::remove_file(&lease_path);
        let leases = state_dir.join("daemon-image-leases");
        for directory in lease_path.ancestors().skip(1) {
            if directory == leases || !directory.starts_with(&leases) {
                break;
            }
            if fs::remove_dir(directory).is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// Remove an artifact namespace left with no images.
///
/// Its publication lock is only taken under the global image lock held shared, so no process
/// holds or waits on it while collection runs.
fn remove_empty_namespace(namespace: &Path) {
    let Ok(entries) = fs::read_dir(namespace) else {
        return;
    };
    let mut entries = entries.flatten();
    if entries.any(|entry| entry.file_name() != PUBLICATION_LOCK_FILE) {
        return;
    }
    let _ = fs::remove_file(namespace.join(PUBLICATION_LOCK_FILE));
    let _ = fs::remove_dir(namespace);
}
