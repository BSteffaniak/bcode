//! SHA-256 digests of executables, cached by file identity.
//!
//! A raw Cargo build identifies itself by the SHA-256 of its executable, and daemon
//! images are verified by theirs. Debug executables approach a gigabyte, so hashing
//! one on every process start dominated startup. Each digest is cached in the state
//! directory under the file's device and inode, together with its size and its
//! modification and status-change times in nanoseconds. Any write to the file, or
//! a replacement at the same path, changes one of those, so a cached digest is used
//! only for the exact bytes it was computed from. Anything else (a mismatch, an
//! unreadable or unwritable cache, a platform without these fields) hashes the file.
//! The cache never decides anything a hash would not: it can only skip work.

use std::fs;
use std::io::{Read, Seek as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::DaemonLifecycleError;

/// Directory under the state directory holding cached digests.
const CACHE_DIR: &str = "executable-digests";

/// Entries beyond this are pruned, oldest first, when a digest is recorded.
const MAX_ENTRIES: usize = 128;

/// The identity of a file's current bytes, as the file system reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileKey {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    key: FileKey,
    sha256: String,
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)] // Other platforms report no such identity.
fn file_key(metadata: &fs::Metadata) -> Option<FileKey> {
    use std::os::unix::fs::MetadataExt as _;
    Some(FileKey {
        dev: metadata.dev(),
        ino: metadata.ino(),
        len: metadata.len(),
        mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
        ctime_ns: i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
    })
}

#[cfg(not(unix))]
const fn file_key(_metadata: &fs::Metadata) -> Option<FileKey> {
    None
}

fn entry_path(cache: &Path, key: &FileKey) -> PathBuf {
    cache.join(format!("{}-{}.json", key.dev, key.ino))
}

fn cached(cache: &Path, key: &FileKey) -> Option<String> {
    let entry: Entry = serde_json::from_slice(&fs::read(entry_path(cache, key)).ok()?).ok()?;
    (entry.key == *key
        && entry.sha256.len() == 64
        && entry
            .sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(entry.sha256)
}

/// Record a digest; failures leave the cache as it was. The state directory is never
/// created for it: a process that has not created its state yet (one that is still
/// validating its configuration, say) leaves no trace there.
fn record(cache: &Path, key: &FileKey, sha256: &str) {
    let write = || -> std::io::Result<()> {
        if !cache.parent().is_some_and(Path::is_dir) {
            return Ok(());
        }
        match fs::create_dir(cache) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let path = entry_path(cache, key);
        let staged = path.with_extension(format!("{}.tmp", std::process::id()));
        let entry = Entry {
            key: *key,
            sha256: sha256.to_owned(),
        };
        fs::write(&staged, serde_json::to_vec(&entry)?)?;
        fs::rename(&staged, &path)
    };
    if write().is_ok() {
        prune(cache);
    }
}

fn prune(cache: &Path) {
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    if entries.len() <= MAX_ENTRIES {
        return;
    }
    entries.sort();
    for (_, path) in &entries[..entries.len() - MAX_ENTRIES] {
        let _ = fs::remove_file(path);
    }
}

fn sha256_from_start(file: &mut fs::File, path: &Path) -> Result<String, DaemonLifecycleError> {
    let io = |source| DaemonLifecycleError::Io {
        path: path.to_path_buf(),
        source,
    };
    file.rewind().map_err(io)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024].into_boxed_slice();
    loop {
        let read = file.read(&mut buffer).map_err(io)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Record `sha256`, already computed from `file`'s current bytes, under `state_dir`
/// (once that directory exists), so later processes reuse it.
pub fn remember(file: &fs::File, state_dir: &Path, sha256: &str) {
    if let Some(key) = file.metadata().ok().as_ref().and_then(file_key) {
        record(&state_dir.join(CACHE_DIR), &key, sha256);
    }
}

/// The lowercase SHA-256 of all of `file`'s bytes (read from its start), reusing the
/// digest cached under `state_dir` for exactly these bytes.
///
/// # Errors
///
/// Returns an error when the file cannot be read.
pub fn file_sha256(
    file: &mut fs::File,
    path: &Path,
    state_dir: &Path,
) -> Result<String, DaemonLifecycleError> {
    let cache = state_dir.join(CACHE_DIR);
    let before = file.metadata().ok().as_ref().and_then(file_key);
    if let Some(digest) = before.as_ref().and_then(|key| cached(&cache, key)) {
        return Ok(digest);
    }
    let digest = sha256_from_start(file, path)?;
    // Record only bytes that did not change while they were hashed.
    let after = file.metadata().ok().as_ref().and_then(file_key);
    if let Some(key) = before.filter(|key| Some(*key) == after) {
        record(&cache, &key, &digest);
    }
    Ok(digest)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{CACHE_DIR, file_sha256};
    use std::io::Write as _;

    fn digest(path: &std::path::Path, state: &std::path::Path) -> String {
        file_sha256(&mut std::fs::File::open(path).unwrap(), path, state).unwrap()
    }

    #[test]
    fn caches_exact_bytes_and_rehashes_any_change() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        let first = digest(&path, &state);
        assert_eq!(
            first,
            "a7937b64b8caa58f03721bb6bacf5c78cb235febe0e70b1b84cd99541461a08e"
        );
        assert_eq!(std::fs::read_dir(state.join(CACHE_DIR)).unwrap().count(), 1);
        assert_eq!(digest(&path, &state), first, "cached digest is reused");

        // An in-place write changes the modification and status-change times.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b" second")
            .unwrap();
        assert_ne!(digest(&path, &state), first);

        // A replacement at the same path is another file, hashed afresh.
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"first").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(digest(&path, &state), first);
    }

    #[test]
    fn an_absent_state_directory_is_never_created() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        assert_eq!(digest(&path, &state).len(), 64);
        assert!(!state.exists());
    }

    #[test]
    fn an_unusable_state_directory_still_hashes() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::write(&state, b"not a directory").unwrap();
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        assert_eq!(digest(&path, &state).len(), 64);
    }
}
