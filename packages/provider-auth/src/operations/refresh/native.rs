//! Durable coordination for refresh of an explicitly selected native sshenv vault.
//! The vault remains authoritative; the adjacent directory contains only ownership/fence data.

use super::{
    RefreshOperation,
    fence::{self, FenceOwner},
    unavailable, validate_refresh_selection,
};
use crate::{
    ResolvedAuthProfile,
    custody_storage::{CredentialCustodyStorage, CustodyStorageError},
    lifecycle::{AuthVaultLifecycle, AuthVaultLifecycleError},
};
use bcode_plugin_sdk::ServiceOutcome;
use bcode_provider_auth_models::{
    AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION, AuthCredentialUpdateResponse, AuthMethodContribution,
    AuthRefreshAttemptResponse, AuthRefreshBeginRequest, AuthRefreshBeginResponse,
    AuthRefreshCommitRequest,
    host_contract::client::{
        AbandonRefreshEndpoint, BeginRefreshEndpoint, CommitRefreshEndpoint,
        DispatchRefreshEndpoint,
    },
};
use std::path::Path;
use std::time::Duration;
use zeroize::Zeroize as _;

/// Longest a credential change waits for readers and other changes of the vault.
const WRITE_WAIT: Duration = Duration::from_secs(2);
/// Longest a completed rotation waits; giving up would lose the only valid refresh credential.
const COMMIT_WAIT: Duration = Duration::from_secs(10);

/// What a recorded dispatch or an ended attempt answers.
const ATTEMPT_RESPONSE: AuthRefreshAttemptResponse = AuthRefreshAttemptResponse {
    schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
};

fn coordinate(
    vault: &Path,
    wait: Duration,
) -> Result<CredentialCustodyStorage, AuthVaultLifecycleError> {
    CredentialCustodyStorage::native_coordinator(vault, wait).map_err(|error| match error {
        CustodyStorageError::Busy => AuthVaultLifecycleError::VaultBusy,
        _ => unavailable(),
    })
}

/// Exclude every other credential operation of the vault, whatever fences exist.
///
/// Only a complete sign-in may proceed past its own profile's fence.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::VaultBusy`] when another operation outlasts the bounded
/// wait, and [`AuthVaultLifecycleError::RefreshBlocked`] for unverifiable coordination.
pub fn sign_in_guard(vault: &Path) -> Result<CredentialCustodyStorage, AuthVaultLifecycleError> {
    coordinate(vault, WRITE_WAIT)
}

/// Exclude every other credential operation of the vault to change `owner`'s credentials.
///
/// Refresh attempts of `owner` that were admitted but not dispatched in time are ended.
///
/// # Errors
/// Fails as [`sign_in_guard`] does, and with [`AuthVaultLifecycleError::RefreshBlocked`] while
/// an unfinished refresh fences `owner`.
pub fn guard(
    vault: &Path,
    owner: &FenceOwner,
) -> Result<CredentialCustodyStorage, AuthVaultLifecycleError> {
    let coordinator = sign_in_guard(vault)?;
    fence::exclude(&coordinator, owner)?;
    Ok(coordinator)
}

/// One refresh operation's ownership-checked profile.
struct Target<'a> {
    resolved: &'a ResolvedAuthProfile,
    lifecycle: AuthVaultLifecycle<'a>,
    owner: FenceOwner,
    binding: String,
}

pub fn resolve(
    resolved: &ResolvedAuthProfile,
    method: &AuthMethodContribution,
    operation: RefreshOperation,
) -> Result<ServiceOutcome, AuthVaultLifecycleError> {
    let lifecycle = AuthVaultLifecycle::new(
        resolved,
        &resolved.provider_id,
        &resolved.owner_plugin_id,
        method,
    )?;
    let target = Target {
        resolved,
        owner: lifecycle.fence_owner()?,
        binding: super::super::provisioning_binding(resolved)?,
        lifecycle,
    };
    match operation {
        RefreshOperation::Begin(request) => target.begin(&request),
        RefreshOperation::Dispatch(request) => {
            request
                .validate()
                .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
            validate_refresh_selection(&request.provider_id, &request.profile, resolved)?;
            let storage = coordinate(&target.lifecycle.vault_path(), WRITE_WAIT)?;
            fence::dispatch(&storage, &target.owner, &target.binding, &request.attempt)?;
            Ok(ServiceOutcome::answer::<DispatchRefreshEndpoint>(
                &ATTEMPT_RESPONSE,
            ))
        }
        RefreshOperation::Abandon(request) => {
            request
                .validate()
                .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
            validate_refresh_selection(&request.provider_id, &request.profile, resolved)?;
            let storage = coordinate(&target.lifecycle.vault_path(), WRITE_WAIT)?;
            fence::finish(&storage, &target.owner, &target.binding, &request.attempt)?;
            Ok(ServiceOutcome::answer::<AbandonRefreshEndpoint>(
                &ATTEMPT_RESPONSE,
            ))
        }
        RefreshOperation::Commit(request) => target.commit(request),
    }
}

impl Target<'_> {
    fn begin(
        &self,
        request: &AuthRefreshBeginRequest,
    ) -> Result<ServiceOutcome, AuthVaultLifecycleError> {
        request
            .validate()
            .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        validate_refresh_selection(&request.provider_id, &request.profile, self.resolved)?;
        super::super::RetainedAuthRequestCustody::validate_refresh_record(
            &self.lifecycle,
            &request.credentials,
        )?;
        let storage = guard(&self.lifecycle.vault_path(), &self.owner)?;
        let mut current = self.lifecycle.read_uncoordinated()?;
        let matches = request
            .credentials
            .iter()
            .all(|(id, value)| current.get(id) == value.as_ref());
        for value in current.values_mut() {
            value.zeroize();
        }
        if !matches {
            return Err(AuthVaultLifecycleError::RefreshStale);
        }
        let attempt = fence::admit(
            &storage,
            &self.owner,
            self.binding.clone(),
            request.staged.unwrap_or(false),
        )?;
        Ok(ServiceOutcome::answer::<BeginRefreshEndpoint>(
            &AuthRefreshBeginResponse {
                schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
                attempt,
            },
        ))
    }

    fn commit(
        &self,
        request: AuthRefreshCommitRequest,
    ) -> Result<ServiceOutcome, AuthVaultLifecycleError> {
        request
            .validate()
            .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        validate_refresh_selection(&request.provider_id, &request.profile, self.resolved)?;
        super::super::RetainedAuthRequestCustody::validate_refresh_record(
            &self.lifecycle,
            &request.credentials,
        )?;
        let storage = coordinate(&self.lifecycle.vault_path(), COMMIT_WAIT)?;
        fence::verify(&storage, &self.owner, &self.binding, &request.attempt)?;
        let updated_credentials = request.credentials.keys().cloned().collect();
        self.lifecycle.update_with(request.credentials, |changes| {
            self.lifecycle
                .persist_storage_updates_uncoordinated(changes)
        })?;
        fence::finish(&storage, &self.owner, &self.binding, &request.attempt)?;
        Ok(ServiceOutcome::answer::<CommitRefreshEndpoint>(
            &AuthCredentialUpdateResponse {
                schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
                updated_credentials,
            },
        ))
    }
}

/// Coordinate a read of `owner`'s credentials with refresh of a vault that has refresh
/// coordination.
///
/// Readers share the coordinator with each other, so concurrent reads (parallel model rounds,
/// delegated children, compaction) never fail on one another; they are excluded only by an
/// exclusive credential change and by an unfinished refresh of `owner` itself.
///
/// # Errors
/// Returns [`AuthVaultLifecycleError::VaultBusy`] when an exclusive credential operation
/// outlasts the bounded wait, and [`AuthVaultLifecycleError::RefreshBlocked`] for a refresh
/// fence or unverifiable coordination.
pub fn read_guard(
    vault: &Path,
    owner: &FenceOwner,
) -> Result<Option<CredentialCustodyStorage>, AuthVaultLifecycleError> {
    let mut name = vault.as_os_str().to_os_string();
    name.push(".refresh");
    match std::fs::symlink_metadata(std::path::PathBuf::from(name)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => {
            let reader =
                CredentialCustodyStorage::native_reader(vault).map_err(|error| match error {
                    CustodyStorageError::Busy => AuthVaultLifecycleError::VaultBusy,
                    _ => unavailable(),
                })?;
            if fence::is_fenced(&reader, owner)? {
                return Err(unavailable());
            }
            Ok(Some(reader))
        }
    }
}
