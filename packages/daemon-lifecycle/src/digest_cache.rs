//! SHA-256 digests of executables, reused for exactly the bytes they were computed from.
//!
//! A raw Cargo build identifies itself by the SHA-256 of its executable, daemon images
//! are verified by theirs, and installed-Bcode clients verify the executable they attach
//! through. Debug executables reach several gigabytes, so hashing one dominated every
//! launch. A digest is therefore reused, in this process and (through a cache in the
//! state directory) in later ones, keyed by the file's device and inode together with
//! its size and its modification and status-change times in nanoseconds.
//!
//! Reuse is safe because a key is only ever recorded for a file that had *settled*: its
//! last change predates the moment it was observed by more than the timestamp
//! granularity of its file system (100 ms where timestamps carry sub-second precision,
//! two seconds where they do not). Any later write, truncation, permission change or
//! rename stamps a status-change time at or after that observation, which the owner of
//! the file cannot set back, and replacing the file at its path names another inode.
//! So a recorded key cannot describe different bytes unless the system clock moves
//! backwards. The key is taken before hashing and must be unchanged afterwards, so bytes
//! that change while they are hashed are never recorded. Anything else (an unsettled
//! file, a mismatch, an unreadable, malformed or older-format entry, a platform without
//! these fields) hashes the file. The cache never decides anything a hash would not: it
//! can only skip work.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest as _, Sha256};

use crate::DaemonLifecycleError;

/// Directory under the state directory holding cached digests.
const CACHE_DIR: &str = "executable-digests";

/// Entries beyond this are pruned, oldest first, when a digest is recorded.
const MAX_ENTRIES: usize = 128;

/// Digests this process remembers; more are dropped, lowest key first.
const MEMO_LIMIT: usize = 64;

/// Format of a cache entry. Entries of other formats (including the earlier one, which
/// did not require settled files) are ignored.
const ENTRY_SCHEMA: u32 = 2;

/// How long after its last change a file with sub-second timestamps has settled.
const FINE_SETTLE: Duration = Duration::from_millis(100);

/// How long after its last change a file with whole-second timestamps has settled.
const COARSE_SETTLE: Duration = Duration::from_secs(2);

/// Files at least this large wait (at most [`FINE_SETTLE`]) to settle rather than
/// being hashed without a reusable key: hashing them costs far more than the wait.
const SETTLE_WAIT_MIN_LEN: u64 = 256 * 1024 * 1024;

const NANOS_PER_SECOND: i128 = 1_000_000_000;

/// The identity of a file's current bytes, as the file system reports it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
struct FileKey {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl FileKey {
    /// The margin past the file's last change after which any further change is
    /// guaranteed to stamp a later time.
    const fn settle_margin(&self) -> Duration {
        if self.mtime_ns % NANOS_PER_SECOND == 0 && self.ctime_ns % NANOS_PER_SECOND == 0 {
            COARSE_SETTLE
        } else {
            FINE_SETTLE
        }
    }

    /// How long until the file settles, measured from `observed_ns` (wall-clock
    /// nanoseconds); zero when it already has.
    fn unsettled_for(&self, observed_ns: i128) -> Duration {
        let margin = i128::try_from(self.settle_margin().as_nanos()).unwrap_or(i128::MAX);
        let settles_at = self.mtime_ns.max(self.ctime_ns).saturating_add(margin);
        let remaining = settles_at.saturating_sub(observed_ns);
        if remaining < 0 {
            Duration::ZERO
        } else {
            // A remainder exactly zero has not settled yet: wait a nanosecond more.
            Duration::from_nanos(u64::try_from(remaining).unwrap_or(u64::MAX).max(1))
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    #[serde(default)]
    schema: u32,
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
        mtime_ns: i128::from(metadata.mtime()) * NANOS_PER_SECOND
            + i128::from(metadata.mtime_nsec()),
        ctime_ns: i128::from(metadata.ctime()) * NANOS_PER_SECOND
            + i128::from(metadata.ctime_nsec()),
    })
}

#[cfg(not(unix))]
const fn file_key(_metadata: &fs::Metadata) -> Option<FileKey> {
    None
}

/// Wall-clock nanoseconds since the Unix epoch, or `None` before it.
fn now_ns() -> Option<i128> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i128::try_from(elapsed.as_nanos()).ok())
}

/// The file's key, when it has settled as of now. A large file that will settle within
/// [`FINE_SETTLE`] is waited for, since hashing it takes far longer than that.
fn settled_key(file: &fs::File) -> Option<FileKey> {
    let key = file.metadata().ok().as_ref().and_then(file_key)?;
    let wait = key.unsettled_for(now_ns()?);
    if wait.is_zero() {
        return Some(key);
    }
    if key.len < SETTLE_WAIT_MIN_LEN || wait > FINE_SETTLE {
        return None;
    }
    std::thread::sleep(wait);
    let key = file.metadata().ok().as_ref().and_then(file_key)?;
    key.unsettled_for(now_ns()?).is_zero().then_some(key)
}

static MEMO: Mutex<BTreeMap<FileKey, String>> = Mutex::new(BTreeMap::new());

fn memoized(key: &FileKey) -> Option<String> {
    MEMO.lock().ok()?.get(key).cloned()
}

fn memoize(key: FileKey, sha256: &str) {
    if let Ok(mut memo) = MEMO.lock() {
        memo.insert(key, sha256.to_owned());
        while memo.len() > MEMO_LIMIT {
            memo.pop_first();
        }
    }
}

fn entry_path(cache: &Path, key: &FileKey) -> PathBuf {
    cache.join(format!("{}-{}.json", key.dev, key.ino))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn cached(cache: &Path, key: &FileKey) -> Option<String> {
    let entry: Entry = serde_json::from_slice(&fs::read(entry_path(cache, key)).ok()?).ok()?;
    (entry.schema == ENTRY_SCHEMA && entry.key == *key && is_sha256_hex(&entry.sha256))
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
        match bcode_confined_fs::create_private_dir(cache) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let path = entry_path(cache, key);
        let staged = path.with_extension(format!("{}.tmp", std::process::id()));
        let entry = Entry {
            schema: ENTRY_SCHEMA,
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

#[cfg(test)]
thread_local! {
    static COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Full digests computed on this thread, for tests that bound hashing work.
#[cfg(test)]
pub fn computed_on_this_thread() -> usize {
    COMPUTED.with(std::cell::Cell::get)
}

fn sha256_from_start(file: &mut fs::File, path: &Path) -> Result<String, DaemonLifecycleError> {
    #[cfg(test)]
    COMPUTED.with(|computed| computed.set(computed.get() + 1));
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

/// Whether this process is a Cargo test harness: its executable sits where Cargo builds unit and
/// integration test binaries.
fn cargo_test_harness() -> bool {
    static HARNESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HARNESS.get_or_init(|| {
        std::env::current_exe().is_ok_and(|executable| is_cargo_build_output(&executable))
    })
}

/// Whether Cargo compiled to `executable` itself, rather than linking or copying a finished
/// program there: `PROFILE/deps/NAME-HASH`, or `PROFILE/build/PACKAGE/HASH/out/NAME-HASH` since
/// Rust 1.101.
fn is_cargo_build_output(executable: &Path) -> bool {
    let Some(directory) = executable.parent() else {
        return false;
    };
    if directory.file_name().is_some_and(|name| name == "deps") {
        return true;
    }
    let unit = directory.parent();
    let build = unit.and_then(Path::parent).and_then(Path::parent);
    directory.file_name().is_some_and(|name| name == "out")
        && build
            .and_then(Path::file_name)
            .is_some_and(|name| name == "build")
        && unit
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .zip(executable.file_stem().and_then(std::ffi::OsStr::to_str))
            .is_some_and(|(hash, name)| {
                name.strip_suffix(hash)
                    .is_some_and(|name| name.ends_with('-'))
            })
}

/// The persistent cache under `state_dir`, unless that would be the user's real state.
///
/// A test harness reaches the implicit default state directory whenever it derives its own
/// artifact identity, and must never write the user's state there. In a test harness the
/// cache therefore lives only under a state directory selected explicitly: one passed in that
/// is not the default, or the default once `BCODE_STATE_DIR` selects it.
fn persistent_cache(state_dir: &Path) -> Option<PathBuf> {
    cache_location(
        state_dir,
        cargo_test_harness(),
        std::env::var_os(bcode_config::BCODE_STATE_DIR_ENV).is_some(),
        &bcode_config::default_state_dir,
    )
}

/// [`persistent_cache`] for a process that is (`harness`) a test harness or not, with the
/// state directory selected explicitly (`explicit`) or not, and its `default` state directory.
fn cache_location(
    state_dir: &Path,
    harness: bool,
    explicit: bool,
    default: &dyn Fn() -> PathBuf,
) -> Option<PathBuf> {
    let implicit = || !explicit && state_dir == default();
    (!(harness && implicit())).then(|| state_dir.join(CACHE_DIR))
}

/// Record `sha256` under `state_dir` (once that directory exists) for later processes,
/// when this process verified it for `file`'s current, settled bytes.
pub fn remember(file: &fs::File, state_dir: &Path, sha256: &str) {
    let Some(key) = file.metadata().ok().as_ref().and_then(file_key) else {
        return;
    };
    if memoized(&key).as_deref() == Some(sha256)
        && let Some(cache) = persistent_cache(state_dir)
    {
        record(&cache, &key, sha256);
    }
}

/// The lowercase SHA-256 of all of `file`'s bytes (read from its start), reusing a
/// digest this process or the cache under `state_dir` holds for exactly these bytes.
///
/// # Errors
///
/// Returns an error when the file cannot be read.
pub fn file_sha256(
    file: &mut fs::File,
    path: &Path,
    state_dir: &Path,
) -> Result<String, DaemonLifecycleError> {
    let cache = persistent_cache(state_dir);
    let before = settled_key(file);
    if let Some(key) = &before {
        if let Some(digest) = memoized(key) {
            tracing::trace!(target: "bcode_daemon_lifecycle::startup", phase = "executable_digest", source = "process", "executable digest reused");
            return Ok(digest);
        }
        if let Some(digest) = cache.as_deref().and_then(|cache| cached(cache, key)) {
            memoize(*key, &digest);
            tracing::debug!(target: "bcode_daemon_lifecycle::startup", phase = "executable_digest", source = "cache", "executable digest reused");
            return Ok(digest);
        }
    }
    let started = Instant::now();
    let digest = sha256_from_start(file, path)?;
    // Reuse only bytes that had settled and did not change while they were hashed.
    let after = file.metadata().ok().as_ref().and_then(file_key);
    let reusable = before.filter(|key| Some(*key) == after);
    tracing::debug!(
        target: "bcode_daemon_lifecycle::startup",
        phase = "executable_digest",
        source = "computed",
        bytes = after.map_or(0, |key| key.len),
        elapsed_us = started.elapsed().as_micros(),
        reusable = reusable.is_some(),
        "executable digest computed"
    );
    if let Some(key) = reusable {
        memoize(key, &digest);
        if let Some(cache) = &cache {
            record(cache, &key, &digest);
        }
    }
    Ok(digest)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{CACHE_DIR, computed_on_this_thread, file_sha256};
    use std::io::Write as _;

    fn digest(path: &std::path::Path, state: &std::path::Path) -> String {
        file_sha256(&mut std::fs::File::open(path).unwrap(), path, state).unwrap()
    }

    /// Let a just-written file settle, so its digest may be reused.
    fn settle() {
        std::thread::sleep(super::COARSE_SETTLE + std::time::Duration::from_millis(50));
    }

    #[test]
    fn test_binaries_are_recognized_in_every_layout_of_cargo() {
        let output = |path: &str| super::is_cargo_build_output(std::path::Path::new(path));
        assert!(output("/work/target/debug/deps/bcode_cli-2dd560d0ae9ed157"));
        assert!(output(
            "/work/target/debug/build/bcode_cli/2dd560d0ae9ed157/out/bcode_cli-2dd560d0ae9ed157"
        ));
        assert!(output(
            "/work/target/debug/build/bcode_cli/2dd560d0ae9ed157/out/bcode_cli-2dd560d0ae9ed157.exe"
        ));
        // Finished programs, and programs that a build script or a person put in an `out` folder.
        assert!(!output("/work/target/debug/bcode"));
        assert!(!output("/home/someone/.local/bin/bcode"));
        assert!(!output("/work/build/bcode/release/out/bcode"));
        assert!(!output("/out/bcode-2dd560d0ae9ed157"));
    }

    /// Test binaries derive their artifact identity through this cache: they must never
    /// write the user's real state directory.
    #[test]
    fn a_test_harness_never_caches_in_the_implicit_state_directory() {
        assert!(super::cargo_test_harness());
        let default = bcode_config::default_state_dir();
        let explicit = std::env::var_os(bcode_config::BCODE_STATE_DIR_ENV).is_some();
        assert_eq!(
            super::persistent_cache(&default),
            explicit.then(|| default.join(CACHE_DIR))
        );
        let chosen = tempfile::tempdir().unwrap();
        assert_eq!(
            super::persistent_cache(chosen.path()),
            Some(chosen.path().join(CACHE_DIR))
        );
        // Every combination: only a test harness on the implicit default is refused.
        let user = std::path::PathBuf::from("/home/someone/.local/state/bcode");
        let default = || user.clone();
        let at = |dir: &std::path::Path, harness, explicit| {
            super::cache_location(dir, harness, explicit, &default)
        };
        assert_eq!(at(&user, true, false), None);
        assert_eq!(at(&user, true, true), Some(user.join(CACHE_DIR)));
        assert_eq!(at(&user, false, false), Some(user.join(CACHE_DIR)));
        assert_eq!(
            at(chosen.path(), true, false),
            Some(chosen.path().join(CACHE_DIR))
        );
    }

    #[test]
    fn caches_exact_bytes_and_rehashes_any_change() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        settle();
        let first = digest(&path, &state);
        assert_eq!(
            first,
            "a7937b64b8caa58f03721bb6bacf5c78cb235febe0e70b1b84cd99541461a08e"
        );
        assert_eq!(std::fs::read_dir(state.join(CACHE_DIR)).unwrap().count(), 1);
        let computed = computed_on_this_thread();
        assert_eq!(digest(&path, &state), first, "cached digest is reused");
        assert_eq!(computed_on_this_thread(), computed, "and not recomputed");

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
    fn a_recently_changed_file_is_hashed_every_time() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        let computed = computed_on_this_thread();
        let first = digest(&path, &state);
        // Rewritten within its timestamp granularity, the same key could name other bytes.
        std::fs::write(&path, b"other").unwrap();
        assert_ne!(digest(&path, &state), first);
        assert_eq!(computed_on_this_thread(), computed + 2);
        assert!(
            !state.join(CACHE_DIR).exists(),
            "nothing unsettled is recorded"
        );
    }

    #[test]
    fn entries_of_another_format_are_not_trusted() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = root.path().join("executable");
        std::fs::write(&path, b"first").unwrap();
        settle();
        let first = digest(&path, &state);
        let entry = std::fs::read_dir(state.join(CACHE_DIR))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
        value["sha256"] = serde_json::Value::String("0".repeat(64));
        // A forged entry of the current format is what the cache would believe; one of an
        // older format (which did not require settled files) is not.
        value.as_object_mut().unwrap().remove("schema");
        std::fs::write(&entry, serde_json::to_vec(&value).unwrap()).unwrap();
        super::MEMO.lock().unwrap().clear();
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
