//! Shared auth-pool runtime state.
//!
//! The `mark_*`, `record_*` and `clear_*` functions are best-effort: a change that cannot be saved is
//! logged and dropped. A damaged state file is kept aside, never overwritten.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static STATE_LOCK: Mutex<()> = Mutex::new(());
/// Longest a change waits for another process to finish its own.
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// Interval between a waiting change's attempts.
const LOCK_RETRY: Duration = Duration::from_millis(5);

/// Auth-pool runtime state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPoolState {
    /// Per-pool/profile observed state keyed as `<pool>/<profile>`.
    #[serde(default)]
    pub entries: BTreeMap<String, AuthPoolProfileState>,
    /// Per-pool routing state.
    #[serde(default)]
    pub pools: BTreeMap<String, AuthPoolRoutingState>,
    /// Disposable session-local authentication failures; never preferences or credentials.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_auth_failures: BTreeMap<String, crate::session_routing::SessionAuthFailure>,
}

/// Per-pool routing cursor state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPoolRoutingState {
    /// Last successfully selected profile.
    #[serde(default)]
    pub last_selected_profile: Option<String>,
}

/// Observed per-profile auth-pool state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPoolProfileState {
    /// Unix timestamp until which this profile should be treated as quota-limited.
    #[serde(default)]
    pub cooldown_until_unix: u64,
    /// Human-readable cooldown reason.
    #[serde(default)]
    pub reason: String,
    /// Last provider error observed for this profile.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Source of reset/cooldown timing.
    #[serde(default)]
    pub reset_source: Option<String>,
    /// Last successful use timestamp.
    #[serde(default)]
    pub last_success_unix: Option<u64>,
    /// Last priming success timestamp.
    #[serde(default)]
    pub primed_unix: Option<u64>,
    /// Provider-selected applicable priming windows; absent means discovery is unknown.
    #[serde(default)]
    pub priming_windows: Option<BTreeMap<String, Vec<String>>>,
    /// Provider-confirmed usage windows keyed by meter id, then window id.
    #[serde(default)]
    pub usage_windows: BTreeMap<String, BTreeMap<String, AuthPoolUsageWindowState>>,
}

/// Provider-confirmed usage window state for one profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPoolUsageWindowState {
    /// Provider meter id.
    #[serde(default)]
    pub meter_id: String,
    /// Provider window id within the meter.
    #[serde(default)]
    pub window_id: String,
    /// Window length in seconds when known.
    #[serde(default)]
    pub window_duration_secs: Option<u64>,
    /// Provider reset timestamp in Unix seconds when known.
    #[serde(default)]
    pub resets_at_unix: Option<u64>,
    /// Provider-rounded usage percentage when known.
    #[serde(default)]
    pub used_percent: Option<u32>,
    /// Local observation timestamp in Unix seconds.
    #[serde(default)]
    pub observed_at_unix: u64,
    /// Last successful Bcode priming/use timestamp for this provider window.
    #[serde(default)]
    pub primed_at_unix: Option<u64>,
    /// Provider/source identifier for this observation.
    #[serde(default)]
    pub source: Option<String>,
}

/// Whether an auth profile is outside local cooldown.
#[must_use]
pub fn is_profile_available(pool: Option<&str>, profile: Option<&str>) -> bool {
    let Some(key) = state_key(pool, profile) else {
        return true;
    };
    with_state(|state| {
        state
            .entries
            .get(&key)
            .is_none_or(|entry| entry.cooldown_until_unix <= now_unix())
    })
}

/// Mark a profile as quota-limited for a duration.
pub fn mark_profile_quota_limited(
    pool: Option<&str>,
    profile: Option<&str>,
    reason: &str,
    message: &str,
    cooldown: Duration,
) {
    mark_profile_quota_limited_until(
        pool,
        profile,
        reason,
        message,
        now_unix().saturating_add(cooldown.as_secs()),
        None,
    );
}

/// Mark a profile as quota-limited until an absolute Unix timestamp.
pub fn mark_profile_quota_limited_until(
    pool: Option<&str>,
    profile: Option<&str>,
    reason: &str,
    message: &str,
    cooldown_until_unix: u64,
    reset_source: Option<&str>,
) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        let entry = state.entries.entry(key).or_default();
        entry.cooldown_until_unix = cooldown_until_unix;
        entry.reason = reason.to_string();
        entry.last_error = Some(message.to_string());
        entry.reset_source = reset_source.map(ToString::to_string);
    });
}

/// Return the current cooldown deadline for a profile, when active.
#[must_use]
pub fn profile_cooldown_until(pool: Option<&str>, profile: Option<&str>) -> Option<u64> {
    let key = state_key(pool, profile)?;
    with_state(|state| {
        state
            .entries
            .get(&key)
            .map(|entry| entry.cooldown_until_unix)
            .filter(|until| *until > now_unix())
    })
}

/// Clear local quota-limited state for a profile.
pub fn clear_profile_quota_limited(pool: Option<&str>, profile: Option<&str>) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.cooldown_until_unix = 0;
            entry.reason.clear();
            entry.last_error = None;
            entry.reset_source = None;
        }
    });
}

/// Record a successful profile use.
pub fn mark_profile_success(pool: Option<&str>, profile: Option<&str>) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        state.entries.entry(key).or_default().last_success_unix = Some(now_unix());
    });
}

/// Record a successful priming use.
pub fn mark_profile_primed(pool: Option<&str>, profile: Option<&str>) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        let now = now_unix();
        let entry = state.entries.entry(key).or_default();
        entry.last_success_unix = Some(now);
        entry.primed_unix = Some(now);
    });
}

/// Whether a profile needs priming according to provider usage windows or fallback interval.
#[must_use]
pub fn profile_needs_priming_with_windows(
    pool: Option<&str>,
    profile: Option<&str>,
    required_windows: &BTreeMap<String, Vec<String>>,
    fallback_reprime_after: Option<Duration>,
) -> bool {
    let Some(key) = state_key(pool, profile) else {
        return false;
    };
    with_state(|state| {
        profile_needs_priming_with_windows_in_state(
            state,
            &key,
            required_windows,
            fallback_reprime_after,
            now_unix(),
        )
    })
}

/// Whether a profile needs priming according to optional reprime interval.
#[must_use]
pub fn profile_needs_priming(
    pool: Option<&str>,
    profile: Option<&str>,
    reprime_after: Option<Duration>,
) -> bool {
    let Some(key) = state_key(pool, profile) else {
        return false;
    };
    with_state(|state| profile_needs_priming_in_state(state, &key, reprime_after, now_unix()))
}

/// Record provider-selected applicable priming windows after successful discovery.
pub fn record_profile_priming_windows(
    pool: Option<&str>,
    profile: Option<&str>,
    windows: Option<&BTreeMap<String, Vec<String>>>,
) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        state.entries.entry(key).or_default().priming_windows = windows.cloned();
    });
}

/// Record provider-confirmed usage windows for a profile.
pub fn record_profile_usage_windows(
    pool: Option<&str>,
    profile: Option<&str>,
    meters: &[bcode_model::AuthUsageMeterSnapshot],
) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        let entry = state.entries.entry(key).or_default();
        for meter in meters {
            let windows = entry
                .usage_windows
                .entry(meter.meter_id.clone())
                .or_default();
            for window in &meter.windows {
                windows.insert(
                    window.window_id.clone(),
                    AuthPoolUsageWindowState {
                        meter_id: meter.meter_id.clone(),
                        window_id: window.window_id.clone(),
                        resets_at_unix: window.resets_at_unix,
                        window_duration_secs: window.window_duration_secs,
                        used_percent: window.used_percent,
                        observed_at_unix: window.observed_at_unix,
                        primed_at_unix: None,
                        source: window.source.clone(),
                    },
                );
            }
        }
    });
}

/// Record that a successful request should count as touching current provider usage windows.
pub fn mark_profile_usage_windows_primed(
    pool: Option<&str>,
    profile: Option<&str>,
    required_windows: &BTreeMap<String, Vec<String>>,
) {
    let Some(key) = state_key(pool, profile) else {
        return;
    };
    observe_state(|state| {
        let now = now_unix();
        let entry = state.entries.entry(key).or_default();
        entry.last_success_unix = Some(now);
        entry.primed_unix = Some(now);
        let targets = usage_window_targets(entry, required_windows);
        for (meter_id, window_id) in targets {
            let window = entry
                .usage_windows
                .entry(meter_id.clone())
                .or_default()
                .entry(window_id.clone())
                .or_insert_with(|| AuthPoolUsageWindowState {
                    meter_id: meter_id.clone(),
                    window_id: window_id.clone(),
                    observed_at_unix: now,
                    ..AuthPoolUsageWindowState::default()
                });
            window.primed_at_unix = Some(now);
            window.observed_at_unix = window.observed_at_unix.max(now);
        }
    });
}

/// Return last selected profile for a pool.
#[must_use]
pub fn last_selected_profile(pool: Option<&str>) -> Option<String> {
    let pool = pool.filter(|value| !value.trim().is_empty())?;
    with_state(|state| {
        state
            .pools
            .get(pool)
            .and_then(|entry| entry.last_selected_profile.clone())
    })
}

/// Mark the routing cursor for a pool.
pub fn mark_pool_selected(pool: Option<&str>, profile: Option<&str>) {
    let Some(pool) = pool.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    let Some(profile) = profile.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    observe_state(|state| mark_pool_selected_in_state(state, pool, profile));
}

/// Clear the round-robin cursor so a newly preferred profile is selected next.
pub fn clear_pool_routing_cursor(pool: Option<&str>) {
    let Some(pool) = pool.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    observe_state(|state| {
        if let Some(entry) = state.pools.get_mut(pool) {
            entry.last_selected_profile = None;
        }
    });
}

/// Why auth-pool state could not be read or changed.
#[derive(Debug, thiserror::Error)]
pub enum AuthPoolStateError {
    /// Another process held the state for longer than the bounded wait.
    #[error("auth-pool state is in use by another process; retry")]
    Busy,
    /// The state file or its directory could not be read or written.
    #[error("auth-pool state is unavailable: {0}")]
    Io(#[from] std::io::Error),
    /// The state file does not hold valid state. Reading leaves it untouched.
    #[error("auth-pool state at {path} is damaged ({reason})")]
    Damaged {
        /// The damaged file.
        path: String,
        /// Where decoding failed.
        reason: serde_json::Error,
    },
}

/// A saved change of auth-pool state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPoolStateChange<T> {
    /// Result of the change.
    pub value: T,
    /// Where the previous state file is kept, if it was damaged and state started empty.
    pub damaged_state: Option<PathBuf>,
}

/// Remove all observed state (cooldown, priming, and usage) for one profile or an entire pool,
/// returning the number of profile entries removed.
///
/// # Errors
///
/// Returns an error if the change could not be saved:
///
/// * Another process holds the state for too long.
/// * The state cannot be read or written, or damaged state cannot be kept aside.
pub fn reset_cooldowns(
    pool: &str,
    profile: Option<&str>,
) -> Result<AuthPoolStateChange<usize>, AuthPoolStateError> {
    mutate_state(|state| reset_cooldowns_in_state(state, pool, profile))
}

/// Load the shared auth-pool state file.
///
/// Falls back to the legacy file. State that cannot be read is logged and treated as empty; use
/// [`try_load_state`] to report it.
#[must_use]
pub fn load_state() -> AuthPoolState {
    try_load_state().unwrap_or_else(|error| {
        tracing::warn!(%error, "auth-pool state ignored");
        AuthPoolState::default()
    })
}

/// Load the shared auth-pool state file, or the legacy file if there is none.
///
/// # Errors
///
/// * The file exists but cannot be read.
/// * The file is damaged.
pub fn try_load_state() -> Result<AuthPoolState, AuthPoolStateError> {
    load_state_at(&state_path(), &legacy_state_path())
}

fn load_state_at(path: &Path, legacy: &Path) -> Result<AuthPoolState, AuthPoolStateError> {
    for path in [path, legacy] {
        match fs::read(path) {
            Ok(contents) => {
                return serde_json::from_slice(&contents).map_err(|reason| {
                    AuthPoolStateError::Damaged {
                        path: path.display().to_string(),
                        reason,
                    }
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(AuthPoolState::default())
}

fn with_state<T>(f: impl FnOnce(&AuthPoolState) -> T) -> T {
    let _guard = STATE_LOCK.lock().ok();
    let state = load_state();
    f(&state)
}

/// Own the state at `path`, waiting a bounded time for another process's short change.
fn observation_lock(path: &Path) -> Result<fs::File, AuthPoolStateError> {
    bcode_confined_fs::create_private_dir_all(
        path.parent()
            .ok_or_else(|| std::io::Error::other("missing parent"))?,
    )?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(fs::TryLockError::WouldBlock) => return Err(AuthPoolStateError::Busy),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// Apply a best-effort change of observed state; a change that is not saved is logged.
pub(crate) fn observe_state(change: impl FnOnce(&mut AuthPoolState)) {
    if let Err(error) = mutate_state(change) {
        tracing::warn!(%error, "auth-pool state change dropped");
    }
}

fn mutate_state<T>(
    change: impl FnOnce(&mut AuthPoolState) -> T,
) -> Result<AuthPoolStateChange<T>, AuthPoolStateError> {
    let _guard = STATE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    mutate_state_at(&state_path(), &legacy_state_path(), change)
}

fn mutate_state_at<T>(
    path: &Path,
    legacy: &Path,
    change: impl FnOnce(&mut AuthPoolState) -> T,
) -> Result<AuthPoolStateChange<T>, AuthPoolStateError> {
    let _ownership = observation_lock(path)?;
    let (mut state, damaged_state) = match load_state_at(path, legacy) {
        Ok(state) => (state, None),
        Err(error @ AuthPoolStateError::Damaged { .. }) => {
            let kept = keep_damaged_state(path, legacy)?;
            tracing::warn!(%error, kept = %kept.display(), "damaged auth-pool state kept aside");
            (AuthPoolState::default(), Some(kept))
        }
        Err(error) => return Err(error),
    };
    let value = change(&mut state);
    save_state(path, &state)?;
    Ok(AuthPoolStateChange {
        value,
        damaged_state,
    })
}

/// Move the damaged state at `path` out of the way of the next save, and return where it is.
/// Nothing overwrites the legacy file, so that one stays in place.
fn keep_damaged_state(path: &Path, legacy: &Path) -> Result<PathBuf, AuthPoolStateError> {
    if !path.try_exists()? {
        return Ok(legacy.to_owned());
    }
    let now = now_unix();
    for attempt in 0..100 {
        let kept = path.with_extension(format!("damaged-{now}-{attempt}.json"));
        // The caller owns the state, so no other writer can take the name in between.
        if !kept.try_exists()? {
            fs::rename(path, &kept)?;
            return Ok(kept);
        }
    }
    Err(std::io::Error::other("too many damaged copies").into())
}

fn state_key(pool: Option<&str>, profile: Option<&str>) -> Option<String> {
    let pool = pool.filter(|value| !value.trim().is_empty())?;
    let profile = profile.filter(|value| !value.trim().is_empty())?;
    Some(format!("{pool}/{profile}"))
}

fn state_path() -> PathBuf {
    bcode_config::default_state_dir()
        .join("provider")
        .join("auth-pool-state.json")
}

fn legacy_state_path() -> PathBuf {
    bcode_config::default_state_dir()
        .join("provider")
        .join("openai-compatible-auth-pool-state.json")
}

/// Retained native observation ownership for local account lifecycle operations.
///
/// Acquire after runtime registry and account-settings transactions. Never calls the
/// permissive `load_state` fallback: damaged or unsupported state fails closed.
///
/// While this is held, do not call this module's free functions other than [`load_state`] on the
/// same thread: they wait for the same lock and can deadlock.
pub struct AuthPoolStateTransaction {
    _ownership: ObservationOwnership,
    path: PathBuf,
    legacy: PathBuf,
}

impl AuthPoolStateTransaction {
    /// Acquire the selected native observation store.
    ///
    /// # Errors
    /// Fails if ownership or a trustworthy bounded snapshot is unavailable.
    pub fn acquire() -> Result<Self, bcode_config::ConfigError> {
        Self::acquire_at(state_path(), legacy_state_path())
    }

    /// Acquire explicit observation paths, sharing native writers' lock discipline.
    ///
    /// # Errors
    /// Fails on lock contention, unsupported state or I/O errors.
    pub fn acquire_at(path: PathBuf, legacy: PathBuf) -> Result<Self, bcode_config::ConfigError> {
        let invalid = observation_error;
        let guard = STATE_LOCK.try_lock().map_err(|_| invalid())?;
        let parent = path.parent().ok_or_else(invalid)?;
        bcode_confined_fs::create_private_dir_all(parent).map_err(|_| invalid())?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .map_err(|_| invalid())?;
        file.try_lock().map_err(|_| invalid())?;
        let transaction = Self {
            _ownership: ObservationOwnership {
                _guard: guard,
                _file: file,
            },
            path,
            legacy,
        };
        transaction.snapshot()?;
        Ok(transaction)
    }

    /// Read bounded observations without repair or lossy deserialization.
    ///
    /// # Errors
    /// Fails on corrupt, oversized, unreadable or unsupported observations.
    pub fn snapshot(&self) -> Result<AuthPoolState, bcode_config::ConfigError> {
        use std::io::Read as _;
        let invalid = observation_error;
        let file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::File::open(&self.legacy) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(AuthPoolState::default());
                    }
                    Err(_) => return Err(invalid()),
                }
            }
            Err(_) => return Err(invalid()),
        };
        let mut bytes = Vec::new();
        file.take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(invalid());
        }
        let original: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let state: AuthPoolState =
            serde_json::from_value(original.clone()).map_err(|_| invalid())?;
        let supported = serde_json::to_value(&state).map_err(|_| invalid())?;
        if !observation_fields_preserved(&original, &supported) {
            return Err(invalid());
        }
        Ok(state)
    }

    /// Compare and publish observations atomically while retaining ownership.
    ///
    /// # Errors
    /// Rejects changed state or an oversized replacement; publication I/O errors may have an
    /// uncertain durable outcome.
    pub fn commit(
        &mut self,
        expected: &AuthPoolState,
        replacement: &AuthPoolState,
    ) -> Result<(), bcode_config::ConfigError> {
        use std::io::Write as _;
        let invalid = observation_error;
        if self.snapshot()? != *expected {
            return Err(invalid());
        }
        if expected == replacement {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(replacement).map_err(|_| invalid())?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(invalid());
        }
        let parent = self.path.parent().ok_or_else(invalid)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| invalid())?;
        temporary.write_all(&bytes).map_err(|_| invalid())?;
        temporary.as_file().sync_all().map_err(|_| invalid())?;
        bcode_confined_fs::persist(temporary, &self.path).map_err(|_| invalid())?;
        bcode_confined_fs::sync_directory_path(parent).map_err(|_| invalid())?;
        Ok(())
    }
}

fn observation_error() -> bcode_config::ConfigError {
    bcode_config::ConfigError::Composition {
        message: "auth observations unavailable or unsupported; explicit maintenance required"
            .into(),
    }
}

fn observation_fields_preserved(
    original: &serde_json::Value,
    supported: &serde_json::Value,
) -> bool {
    match (original, supported) {
        (serde_json::Value::Object(original), serde_json::Value::Object(supported)) => {
            original.iter().all(|(key, value)| {
                supported
                    .get(key)
                    .is_some_and(|next| observation_fields_preserved(value, next))
            })
        }
        (serde_json::Value::Array(original), serde_json::Value::Array(supported)) => {
            original.len() == supported.len()
                && original
                    .iter()
                    .zip(supported)
                    .all(|(value, next)| observation_fields_preserved(value, next))
        }
        _ => original == supported,
    }
}

pub(crate) struct ObservationOwnership {
    _guard: std::sync::MutexGuard<'static, ()>,
    _file: fs::File,
}

/// Copy observations without removing the source, making retries after interruption safe.
///
/// # Errors
/// Rejects unsupported/corrupt state, conflicting destination observations or failed atomic writes.
pub(crate) fn preserve_pool_observations(
    source: &str,
    destination: &str,
) -> Result<ObservationOwnership, bcode_config::ConfigError> {
    use std::io::{Read as _, Write as _};
    let invalid = || bcode_config::ConfigError::Composition {
        message: "Auth-pool observations are incompatible or unavailable; existing state preserved"
            .into(),
    };
    let guard = STATE_LOCK.lock().map_err(|_| invalid())?;
    let file = observation_lock(&state_path()).map_err(|_| invalid())?;
    let ownership = ObservationOwnership {
        _guard: guard,
        _file: file,
    };
    let path = state_path();
    let input = if path.exists() {
        path.clone()
    } else {
        legacy_state_path()
    };
    let mut bytes = Vec::new();
    match fs::File::open(&input) {
        Ok(file) => {
            file.take(8 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| invalid())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(ownership),
        Err(_) => return Err(invalid()),
    }
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(invalid());
    }
    let original: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let mut state: AuthPoolState =
        serde_json::from_value(original.clone()).map_err(|_| invalid())?;
    if serde_json::to_value(&state).map_err(|_| invalid())? != original {
        return Err(invalid());
    }
    copy_pool_observations(&mut state, source, destination).map_err(|()| invalid())?;
    let parent = path.parent().ok_or_else(invalid)?;
    bcode_confined_fs::create_private_dir_all(parent).map_err(|_| invalid())?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| invalid())?;
    serde_json::to_writer_pretty(&mut temporary, &state).map_err(|_| invalid())?;
    temporary.flush().map_err(|_| invalid())?;
    temporary.as_file().sync_all().map_err(|_| invalid())?;
    bcode_confined_fs::persist(temporary, &path).map_err(|_| invalid())?;
    Ok(ownership)
}

fn copy_pool_observations(
    state: &mut AuthPoolState,
    source: &str,
    destination: &str,
) -> Result<(), ()> {
    let mut next = state.clone();
    let prefix = format!("{source}/");
    for (key, value) in &state.entries {
        if let Some(profile) = key.strip_prefix(&prefix) {
            let target = format!("{destination}/{profile}");
            if next
                .entries
                .get(&target)
                .is_some_and(|existing| existing != value)
            {
                return Err(());
            }
            next.entries.insert(target, value.clone());
        }
    }
    if let Some(routing) = state.pools.get(source) {
        if next
            .pools
            .get(destination)
            .is_some_and(|existing| existing != routing)
        {
            return Err(());
        }
        next.pools.insert(destination.to_owned(), routing.clone());
    }
    *state = next;
    Ok(())
}

fn save_state(path: &Path, state: &AuthPoolState) -> Result<(), AuthPoolStateError> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temporary, state).map_err(std::io::Error::from)?;
    temporary.as_file().sync_all()?;
    bcode_confined_fs::persist(temporary, path)?;
    Ok(())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub(crate) fn profile_needs_priming_in_state(
    state: &AuthPoolState,
    key: &str,
    reprime_after: Option<Duration>,
    now: u64,
) -> bool {
    let Some(primed_unix) = state.entries.get(key).and_then(|entry| entry.primed_unix) else {
        return true;
    };
    reprime_after.is_some_and(|duration| now.saturating_sub(primed_unix) >= duration.as_secs())
}

pub(crate) fn profile_needs_priming_with_windows_in_state(
    state: &AuthPoolState,
    key: &str,
    required_windows: &BTreeMap<String, Vec<String>>,
    fallback_reprime_after: Option<Duration>,
    now: u64,
) -> bool {
    let Some(entry) = state.entries.get(key) else {
        return true;
    };
    let targets = usage_window_targets(entry, required_windows);
    if targets.is_empty() {
        return profile_needs_priming_in_state(state, key, fallback_reprime_after, now);
    }
    targets
        .iter()
        .any(|(meter_id, window_id)| usage_window_needs_priming(entry, meter_id, window_id, now))
}

fn usage_window_needs_priming(
    entry: &AuthPoolProfileState,
    meter_id: &str,
    window_id: &str,
    now: u64,
) -> bool {
    let Some(window) = entry
        .usage_windows
        .get(meter_id)
        .and_then(|windows| windows.get(window_id))
    else {
        return true;
    };
    if window
        .resets_at_unix
        .is_some_and(|resets_at| resets_at <= now)
    {
        return true;
    }
    window.used_percent.is_none_or(|percent| percent == 0)
}

fn usage_window_targets(
    entry: &AuthPoolProfileState,
    required_windows: &BTreeMap<String, Vec<String>>,
) -> BTreeSet<(String, String)> {
    let mut targets = BTreeSet::new();
    for (meter_id, windows) in required_windows {
        for window_id in windows {
            targets.insert((meter_id.clone(), window_id.clone()));
        }
    }
    if !targets.is_empty() {
        return targets;
    }
    if let Some(windows) = &entry.priming_windows {
        for (meter_id, windows) in windows {
            for window_id in windows {
                targets.insert((meter_id.clone(), window_id.clone()));
            }
        }
        return targets;
    }
    for (meter_id, windows) in &entry.usage_windows {
        for window_id in windows.keys() {
            targets.insert((meter_id.clone(), window_id.clone()));
        }
    }
    targets
}

pub(crate) fn mark_pool_selected_in_state(state: &mut AuthPoolState, pool: &str, profile: &str) {
    state
        .pools
        .entry(pool.to_string())
        .or_default()
        .last_selected_profile = Some(profile.to_string());
}

pub(crate) fn reset_cooldowns_in_state(
    state: &mut AuthPoolState,
    pool: &str,
    profile: Option<&str>,
) -> usize {
    if let Some(profile) = profile {
        let key = format!("{pool}/{profile}");
        return usize::from(state.entries.remove(&key).is_some());
    }
    let prefix = format!("{pool}/");
    let before = state.entries.len();
    state.entries.retain(|key, _| !key.starts_with(&prefix));
    before.saturating_sub(state.entries.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooldowns(entries: usize) -> AuthPoolState {
        AuthPoolState {
            entries: (0..entries)
                .map(|index| (format!("pool/{index}"), AuthPoolProfileState::default()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_change_waits_for_a_busy_lock_and_reports_when_it_is_not_saved() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        let legacy = root.path().join("legacy.json");
        save_state(&path, &cooldowns(2)).unwrap();
        let reset = |state: &mut AuthPoolState| reset_cooldowns_in_state(state, "pool", None);

        let held = observation_lock(&path).unwrap();
        assert!(matches!(
            mutate_state_at(&path, &legacy, reset),
            Err(AuthPoolStateError::Busy)
        ));
        assert_eq!(load_state_at(&path, &legacy).unwrap(), cooldowns(2));

        std::thread::scope(|scope| {
            let change = scope.spawn(|| mutate_state_at(&path, &legacy, reset));
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
            assert_eq!(change.join().unwrap().unwrap().value, 2);
        });
        assert_eq!(load_state_at(&path, &legacy).unwrap(), cooldowns(0));
    }

    #[test]
    fn damaged_state_is_reported_and_kept_aside_by_the_next_change() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        let legacy = root.path().join("legacy.json");
        let mark = |state: &mut AuthPoolState| mark_pool_selected_in_state(state, "pool", "one");
        let mut kept = BTreeSet::new();
        for damage in [&b"{\"entries\":"[..], &b"\xff\xfe"[..]] {
            fs::write(&path, damage).unwrap();
            assert!(matches!(
                load_state_at(&path, &legacy),
                Err(AuthPoolStateError::Damaged { .. })
            ));
            assert_eq!(fs::read(&path).unwrap(), damage, "reading changes nothing");
            let change = mutate_state_at(&path, &legacy, mark).unwrap();
            let copy = change.damaged_state.expect("kept aside");
            assert_eq!(fs::read(&copy).unwrap(), damage);
            assert!(kept.insert(copy), "no copy replaces another");
            let state = load_state_at(&path, &legacy).unwrap();
            assert!(state.pools.contains_key("pool"));
        }

        // The legacy file is only ever read.
        fs::remove_file(&path).unwrap();
        fs::write(&legacy, b"damaged").unwrap();
        let change = mutate_state_at(&path, &legacy, mark).unwrap();
        assert_eq!(change.damaged_state.as_deref(), Some(legacy.as_path()));
        assert_eq!(fs::read(&legacy).unwrap(), b"damaged");
    }

    #[test]
    fn unreadable_state_is_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        fs::create_dir(&path).unwrap();
        let legacy = root.path().join("legacy.json");
        assert!(matches!(
            mutate_state_at(&path, &legacy, |_| ()),
            Err(AuthPoolStateError::Io(_))
        ));
        assert!(path.is_dir());
    }

    #[test]
    fn reconciliation_observation_copy_is_retryable_and_rejects_conflicts_without_changes() {
        let mut state = AuthPoolState::default();
        state.entries.insert(
            "old/one".into(),
            AuthPoolProfileState {
                cooldown_until_unix: 100,
                ..Default::default()
            },
        );
        state.pools.insert(
            "old".into(),
            AuthPoolRoutingState {
                last_selected_profile: Some("one".into()),
            },
        );
        copy_pool_observations(&mut state, "old", "chosen").unwrap();
        assert_eq!(state.entries["old/one"], state.entries["chosen/one"]);
        let after = state.clone();
        copy_pool_observations(&mut state, "old", "chosen").unwrap();
        assert_eq!(state, after);
        state
            .entries
            .get_mut("chosen/one")
            .unwrap()
            .cooldown_until_unix = 200;
        let before = state.clone();
        assert!(copy_pool_observations(&mut state, "old", "chosen").is_err());
        assert_eq!(state, before);
    }

    #[test]
    fn provider_targets_exclude_missing_secondary_and_unrelated_cached_meters() {
        let mut state = AuthPoolState::default();
        let entry = state.entries.entry("pool/account".into()).or_default();
        entry.priming_windows = Some(BTreeMap::from([("weekly".into(), vec!["main".into()])]));
        entry.usage_windows.insert(
            "weekly".into(),
            BTreeMap::from([(
                "main".into(),
                AuthPoolUsageWindowState {
                    used_percent: Some(10),
                    resets_at_unix: Some(200),
                    ..Default::default()
                },
            )]),
        );
        entry.usage_windows.insert(
            "unrelated".into(),
            BTreeMap::from([("other".into(), AuthPoolUsageWindowState::default())]),
        );
        assert!(!profile_needs_priming_with_windows_in_state(
            &state,
            "pool/account",
            &BTreeMap::new(),
            None,
            100
        ));
        assert!(profile_needs_priming_with_windows_in_state(
            &state,
            "pool/account",
            &BTreeMap::from([("weekly".into(), vec!["missing".into()])]),
            None,
            100
        ));
    }

    #[test]
    fn provider_window_with_zero_usage_still_needs_priming_even_when_locally_marked() {
        let state = AuthPoolState {
            entries: BTreeMap::from([(
                "openai/openai-2".to_string(),
                AuthPoolProfileState {
                    primed_unix: Some(1_000),
                    usage_windows: BTreeMap::from([(
                        "codex".to_string(),
                        BTreeMap::from([(
                            "primary".to_string(),
                            AuthPoolUsageWindowState {
                                meter_id: "codex".to_string(),
                                window_id: "primary".to_string(),
                                resets_at_unix: Some(2_000),
                                used_percent: Some(0),
                                primed_at_unix: Some(1_000),
                                ..AuthPoolUsageWindowState::default()
                            },
                        )]),
                    )]),
                    ..AuthPoolProfileState::default()
                },
            )]),
            pools: BTreeMap::new(),
            session_auth_failures: BTreeMap::new(),
        };
        let required_windows = BTreeMap::from([("codex".to_string(), vec!["primary".to_string()])]);

        assert!(profile_needs_priming_with_windows_in_state(
            &state,
            "openai/openai-2",
            &required_windows,
            None,
            1_500,
        ));
    }

    #[test]
    fn provider_window_with_verified_usage_does_not_need_priming() {
        let state = AuthPoolState {
            entries: BTreeMap::from([(
                "openai/openai-2".to_string(),
                AuthPoolProfileState {
                    usage_windows: BTreeMap::from([(
                        "codex".to_string(),
                        BTreeMap::from([(
                            "primary".to_string(),
                            AuthPoolUsageWindowState {
                                meter_id: "codex".to_string(),
                                window_id: "primary".to_string(),
                                resets_at_unix: Some(2_000),
                                used_percent: Some(1),
                                ..AuthPoolUsageWindowState::default()
                            },
                        )]),
                    )]),
                    ..AuthPoolProfileState::default()
                },
            )]),
            pools: BTreeMap::new(),
            session_auth_failures: BTreeMap::new(),
        };
        let required_windows = BTreeMap::from([("codex".to_string(), vec!["primary".to_string()])]);

        assert!(!profile_needs_priming_with_windows_in_state(
            &state,
            "openai/openai-2",
            &required_windows,
            None,
            1_500,
        ));
    }
}
