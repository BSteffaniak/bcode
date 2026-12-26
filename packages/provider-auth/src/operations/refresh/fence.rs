//! Durable refresh fences of the storage profiles in one native vault.
//!
//! A fence names one admitted refresh attempt of one storage profile. It lives in the vault's
//! coordination directory and changes only under exclusive coordination.
//!
//! * The first fence uses the record that every build knows, so a build that fences the whole
//!   vault keeps out while a refresh runs. A second profile's fence gets a record of its own.
//! * A fence that was not dispatched proves that the refresh credential never left the process.
//!   It only serializes refreshes, so it ends by itself. The next change removes its record.
//! * A dispatched fence is ambiguous until its attempt is committed or abandoned, or until a new
//!   sign-in replaces the credentials.

use crate::{
    AuthProfileSource, ResolvedAuthProfile,
    custody_storage::{AuthRefreshIntent, CredentialCustodyStorage, CustodyStorageError, REFRESH},
    lifecycle::AuthVaultLifecycleError,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a fence that was not dispatched serializes refreshes.
const ADMISSION_LEASE: Duration = Duration::from_secs(10);
/// Current record version. Version 1 is the vault-wide fence of older builds.
const VERSION: u64 = 2;

/// Identity under which one storage profile's fences are found.
pub struct FenceOwner {
    storage: String,
    bindings: Vec<String>,
}

impl FenceOwner {
    /// Identify fences by storage profile alone. Vault-wide fences of older builds cannot be
    /// attributed this way and are ignored; admission of a refresh still honors them.
    pub fn storage(storage_profile: &str) -> Self {
        Self {
            storage: hex::encode(sha2::Sha256::digest(storage_profile.as_bytes())),
            bindings: Vec::new(),
        }
    }

    /// Identify fences of an ownership-checked profile, including those of older builds.
    ///
    /// Older builds recorded only a hash of the whole resolved profile. Sign-in may resolve the
    /// same profile from its other source or with its device-seal setting overridden, so the
    /// spellings without that setting are recognized as well.
    pub fn resolved(
        resolved: &ResolvedAuthProfile,
        storage_profile: &str,
    ) -> Result<Self, AuthVaultLifecycleError> {
        let mut owner = Self::storage(storage_profile);
        for source in [AuthProfileSource::Declarative, AuthProfileSource::Runtime] {
            let mut spelling = resolved.clone();
            spelling.source = source;
            owner
                .bindings
                .push(crate::operations::provisioning_binding(&spelling)?);
            if spelling.profile.settings.remove("device_seal").is_some() {
                owner
                    .bindings
                    .push(crate::operations::provisioning_binding(&spelling)?);
            }
        }
        Ok(owner)
    }

    /// Record for this profile's fence while another profile's fence holds the common record.
    fn own_record(&self) -> String {
        format!("{REFRESH}-{}", self.storage)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceRecord {
    version: u64,
    attempt: String,
    /// Hash of the resolved profile that was admitted; a commit must resolve to the same.
    profile_binding: String,
    /// Hash of the fenced storage profile's name.
    storage_profile: String,
    /// Whether the refresh credential may have left the process.
    dispatched: bool,
    admitted_unix: u64,
}

enum Held {
    Current(FenceRecord),
    /// Vault-wide fence of an older build; whether it was dispatched is unknown.
    Legacy(AuthRefreshIntent),
    /// Unreadable record of an interrupted write by an older build, or damaged storage.
    Damaged,
}

impl Held {
    fn parse(bytes: &[u8]) -> Result<Self, AuthVaultLifecycleError> {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return Ok(Self::Damaged);
        };
        match value.get("version").and_then(serde_json::Value::as_u64) {
            Some(1) => Ok(serde_json::from_value::<AuthRefreshIntent>(value)
                .ok()
                .filter(|intent| intent.validate().is_ok())
                .map_or(Self::Damaged, Self::Legacy)),
            Some(VERSION) => Ok(serde_json::from_value(value).map_or(Self::Damaged, Self::Current)),
            // A newer build's fence has unknown rules, so nothing may proceed past it.
            Some(_) => Err(AuthVaultLifecycleError::RefreshBlocked),
            None => Ok(Self::Damaged),
        }
    }

    fn belongs_to(&self, owner: &FenceOwner) -> bool {
        match self {
            Self::Current(record) => record.storage_profile == owner.storage,
            Self::Legacy(intent) => owner.bindings.contains(&intent.profile_binding),
            Self::Damaged => true,
        }
    }

    fn blocks(&self, now: u64) -> bool {
        match self {
            Self::Current(record) if !record.dispatched => now
                .checked_sub(record.admitted_unix)
                .is_some_and(|age| age < ADMISSION_LEASE.as_secs()),
            Self::Current(_) | Self::Legacy(_) | Self::Damaged => true,
        }
    }
}

const fn storage_error(error: &CustodyStorageError) -> AuthVaultLifecycleError {
    match error {
        CustodyStorageError::Busy => AuthVaultLifecycleError::VaultBusy,
        _ => AuthVaultLifecycleError::RefreshBlocked,
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Find every fence of `owner`, with the name of its record.
fn held(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
) -> Result<Vec<(String, Held)>, AuthVaultLifecycleError> {
    let mut fences = Vec::new();
    for name in [REFRESH.to_owned(), owner.own_record()] {
        if let Some(bytes) = storage
            .read_record(&name)
            .map_err(|error| storage_error(&error))?
        {
            let fence = Held::parse(&bytes)?;
            if fence.belongs_to(owner) {
                fences.push((name, fence));
            }
        }
    }
    Ok(fences)
}

/// Whether an unfinished refresh currently blocks `owner`'s credentials.
///
/// # Errors
/// Fails closed when the fences cannot be read or a newer build wrote them.
pub fn is_fenced(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
) -> Result<bool, AuthVaultLifecycleError> {
    let now = now_unix();
    Ok(held(storage, owner)?
        .iter()
        .any(|(_, fence)| fence.blocks(now)))
}

/// Require that no unfinished refresh blocks `owner`, and end its expired admissions.
///
/// Call before changing credentials: an attempt admitted for the previous ones can then no
/// longer be dispatched, however late its provider connects.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::RefreshBlocked`] while an unfinished refresh blocks the
/// profile, and fails when the fences cannot be read or removed.
pub fn exclude(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
) -> Result<(), AuthVaultLifecycleError> {
    if is_fenced(storage, owner)? {
        return Err(AuthVaultLifecycleError::RefreshBlocked);
    }
    clear(storage, owner)
}

/// Admit one refresh attempt and return its identity.
///
/// An attempt that is not `staged` counts as dispatched at once.
///
/// # Errors
/// Fails while an unfinished refresh blocks the profile, and when the fence cannot be stored.
pub fn admit(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
    profile_binding: String,
    staged: bool,
) -> Result<String, AuthVaultLifecycleError> {
    exclude(storage, owner)?;
    let common = storage
        .read_record(REFRESH)
        .map_err(|error| storage_error(&error))?;
    let name = if common.is_none() {
        REFRESH.to_owned()
    } else {
        owner.own_record()
    };
    let entropy = sshenv_vault::crypto::generate_data_key();
    let record = FenceRecord {
        version: VERSION,
        attempt: hex::encode(&entropy[..]),
        profile_binding,
        storage_profile: owner.storage.clone(),
        dispatched: !staged,
        admitted_unix: now_unix(),
    };
    write(storage, &name, &record)?;
    Ok(record.attempt)
}

/// Record that the refresh credential of `attempt` is about to leave the process.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::RefreshStale`] when the attempt no longer holds the fence.
pub fn dispatch(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
    profile_binding: &str,
    attempt: &str,
) -> Result<(), AuthVaultLifecycleError> {
    let (name, fence) = attempted(storage, owner, profile_binding, attempt)?;
    if let Held::Current(mut record) = fence {
        record.dispatched = true;
        write(storage, &name, &record)?;
    }
    Ok(())
}

/// Verify that `attempt` still holds the fence.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::RefreshStale`] when it does not.
pub fn verify(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
    profile_binding: &str,
    attempt: &str,
) -> Result<(), AuthVaultLifecycleError> {
    attempted(storage, owner, profile_binding, attempt).map(|_| ())
}

/// Remove the fence that `attempt` holds.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::RefreshStale`] when the attempt no longer holds the fence.
pub fn finish(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
    profile_binding: &str,
    attempt: &str,
) -> Result<(), AuthVaultLifecycleError> {
    let (name, _) = attempted(storage, owner, profile_binding, attempt)?;
    storage
        .remove_record(&name)
        .map_err(|error| storage_error(&error))
}

/// Remove every fence of `owner`. Its attempts can then neither be dispatched nor committed.
///
/// Call only when the fenced credentials were replaced or no attempt was dispatched.
///
/// # Errors
/// Fails when the fences cannot be read or removed.
pub fn clear(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
) -> Result<(), AuthVaultLifecycleError> {
    for (name, _) in held(storage, owner)? {
        storage
            .remove_record(&name)
            .map_err(|error| storage_error(&error))?;
    }
    Ok(())
}

fn attempted(
    storage: &CredentialCustodyStorage,
    owner: &FenceOwner,
    profile_binding: &str,
    attempt: &str,
) -> Result<(String, Held), AuthVaultLifecycleError> {
    held(storage, owner)?
        .into_iter()
        .find(|(_, fence)| match fence {
            Held::Current(record) => {
                record.attempt == attempt && record.profile_binding == profile_binding
            }
            Held::Legacy(intent) => {
                intent.attempt == attempt && intent.profile_binding == profile_binding
            }
            Held::Damaged => false,
        })
        .ok_or(AuthVaultLifecycleError::RefreshStale)
}

fn write(
    storage: &CredentialCustodyStorage,
    name: &str,
    record: &FenceRecord,
) -> Result<(), AuthVaultLifecycleError> {
    let bytes = serde_json::to_vec(record).map_err(|_| AuthVaultLifecycleError::RefreshBlocked)?;
    storage
        .write_record(name, &bytes)
        .map_err(|error| storage_error(&error))
}

#[cfg(all(test, not(feature = "custody-simulation")))]
mod tests;
