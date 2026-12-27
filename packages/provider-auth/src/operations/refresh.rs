//! Single-profile durable refresh admission and host service routing.

use super::{
    AuthCredentialCustody, AuthVaultLifecycle, RegisteredAuthProviderOwner,
    RetainedAuthRequestCustody,
};
use crate::{
    ResolvedAuthProfile,
    custody_storage::{AuthCustodyStorage, AuthRefreshIntent, CustodyStorageError},
    lifecycle::AuthVaultLifecycleError,
};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_provider_auth_models::host_contract::client::{
    AbandonRefreshEndpoint, BeginRefreshEndpoint, CommitRefreshEndpoint, DispatchRefreshEndpoint,
};
use bcode_provider_auth_models::{
    AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION, AuthCredentialUpdateResponse, AuthRefreshAttemptRequest,
    AuthRefreshAttemptResponse, AuthRefreshBeginRequest, AuthRefreshBeginResponse,
    AuthRefreshCommitRequest,
};
use std::collections::{BTreeMap, BTreeSet};
use zeroize::Zeroize as _;

pub mod fence;
pub mod native;

const fn unavailable() -> AuthVaultLifecycleError {
    AuthVaultLifecycleError::RefreshBlocked
}

fn validate_refresh_selection(
    provider_id: &str,
    profile_name: &str,
    resolved: &ResolvedAuthProfile,
) -> Result<(), AuthVaultLifecycleError> {
    if provider_id != resolved.provider_id {
        return Err(AuthVaultLifecycleError::InvalidCredential);
    }
    if profile_name != resolved.profile_name {
        return Err(AuthVaultLifecycleError::InvalidCredential);
    }
    Ok(())
}

pub enum RefreshOperation {
    Begin(AuthRefreshBeginRequest),
    Dispatch(AuthRefreshAttemptRequest),
    Abandon(AuthRefreshAttemptRequest),
    Commit(AuthRefreshCommitRequest),
}

impl RetainedAuthRequestCustody {
    pub(super) fn refresh_lifecycle(
        &self,
        resolved: &ResolvedAuthProfile,
    ) -> Result<AuthVaultLifecycle<'_>, AuthVaultLifecycleError> {
        if resolved.profile_name != self.resolved.profile_name
            || resolved.provider_id != self.resolved.provider_id
            || resolved.owner_plugin_id != self.resolved.owner_plugin_id
            || resolved.profile != self.resolved.profile
            || resolved.source != self.resolved.source
        {
            return Err(AuthVaultLifecycleError::InvalidCredential);
        }
        AuthVaultLifecycle::new(
            &self.resolved,
            &self.resolved.provider_id,
            &self.resolved.owner_plugin_id,
            &self.method,
        )
    }

    fn validate_refresh_record(
        lifecycle: &AuthVaultLifecycle<'_>,
        record: &BTreeMap<String, Option<String>>,
    ) -> Result<(), AuthVaultLifecycleError> {
        let keys = lifecycle.credential_storage_keys()?;
        if keys.keys().collect::<BTreeSet<_>>() != record.keys().collect::<BTreeSet<_>>()
            || keys.values().collect::<BTreeSet<_>>().len() != keys.len()
        {
            return Err(AuthVaultLifecycleError::InvalidCredential);
        }
        Ok(())
    }

    pub(super) fn begin_owned_refresh(
        &self,
        resolved: &ResolvedAuthProfile,
        request: &AuthRefreshBeginRequest,
    ) -> Result<AuthRefreshBeginResponse, AuthVaultLifecycleError> {
        request
            .validate()
            .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        validate_refresh_selection(&request.provider_id, &request.profile, resolved)?;
        let lifecycle = self.refresh_lifecycle(resolved)?;
        Self::validate_refresh_record(&lifecycle, &request.credentials)?;
        let storage = self.storage.lock().map_err(|_| unavailable())?;
        let mut active = self.active_refresh.lock().map_err(|_| unavailable())?;
        if active.is_some() {
            return Err(unavailable());
        }
        storage.ensure_no_refresh().map_err(|_| unavailable())?;
        storage
            .ensure_no_provisioning()
            .map_err(|_| unavailable())?;
        let identities = self
            .identities
            .iter()
            .map(|value| value.as_str())
            .collect::<Vec<_>>();
        let mut current = lifecycle.read_from_custody_with_device(
            storage.as_ref(),
            &identities,
            self.passphrase.as_ref().map(|value| value.as_str()),
            self.device_source.as_deref(),
        )?;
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
        // A fresh host-owned random identity is independent of credentials and process lifetime.
        let entropy = sshenv_vault::crypto::generate_data_key();
        let intent = AuthRefreshIntent {
            version: 1,
            attempt: hex::encode(&entropy[..]),
            profile_binding: super::provisioning_binding(resolved)?,
        };
        storage.begin_refresh(&intent).map_err(|_| unavailable())?;
        *active = Some(intent.attempt.clone());
        drop(active);
        drop(storage);
        Ok(AuthRefreshBeginResponse {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            attempt: intent.attempt,
        })
    }

    /// Confirm that `request` names the active attempt. This custody has no staged admission:
    /// its fence already counts as dispatched, so nothing more is recorded.
    pub(super) fn dispatch_owned_refresh(
        &self,
        resolved: &ResolvedAuthProfile,
        request: &AuthRefreshAttemptRequest,
    ) -> Result<AuthRefreshAttemptResponse, AuthVaultLifecycleError> {
        self.validate_attempt(resolved, request)?;
        let active = self.active_refresh.lock().map_err(|_| unavailable())?;
        if active.as_deref() != Some(request.attempt.as_str()) {
            return Err(AuthVaultLifecycleError::RefreshStale);
        }
        drop(active);
        Ok(AuthRefreshAttemptResponse {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
        })
    }

    pub(super) fn abandon_owned_refresh(
        &self,
        resolved: &ResolvedAuthProfile,
        request: &AuthRefreshAttemptRequest,
    ) -> Result<AuthRefreshAttemptResponse, AuthVaultLifecycleError> {
        self.validate_attempt(resolved, request)?;
        let storage = self.storage.lock().map_err(|_| unavailable())?;
        let mut active = self.active_refresh.lock().map_err(|_| unavailable())?;
        if active.as_deref() != Some(request.attempt.as_str()) {
            return Err(AuthVaultLifecycleError::RefreshStale);
        }
        let intent = storage.refresh_intent().map_err(|_| unavailable())?;
        if intent.attempt != request.attempt {
            return Err(AuthVaultLifecycleError::RefreshStale);
        }
        storage.finish_refresh(&intent).map_err(|_| unavailable())?;
        *active = None;
        drop(active);
        drop(storage);
        Ok(AuthRefreshAttemptResponse {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
        })
    }

    fn validate_attempt(
        &self,
        resolved: &ResolvedAuthProfile,
        request: &AuthRefreshAttemptRequest,
    ) -> Result<(), AuthVaultLifecycleError> {
        request
            .validate()
            .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        validate_refresh_selection(&request.provider_id, &request.profile, resolved)?;
        self.refresh_lifecycle(resolved).map(|_| ())
    }

    pub(super) fn commit_owned_refresh(
        &self,
        resolved: &ResolvedAuthProfile,
        request: AuthRefreshCommitRequest,
    ) -> Result<AuthCredentialUpdateResponse, AuthVaultLifecycleError> {
        request
            .validate()
            .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        validate_refresh_selection(&request.provider_id, &request.profile, resolved)?;
        let lifecycle = self.refresh_lifecycle(resolved)?;
        Self::validate_refresh_record(&lifecycle, &request.credentials)?;
        let mut storage = self.storage.lock().map_err(|_| unavailable())?;
        let mut active = self.active_refresh.lock().map_err(|_| unavailable())?;
        if active.as_deref() != Some(request.attempt.as_str()) {
            return Err(unavailable());
        }
        let intent = storage.refresh_intent().map_err(|_| unavailable())?;
        if intent.attempt != request.attempt
            || intent.profile_binding != super::provisioning_binding(resolved)?
        {
            return Err(AuthVaultLifecycleError::InvalidCredential);
        }
        // Commit is single-use even if validation/publication subsequently fails. Restarted
        // owners cannot revive an old remote attempt from the durable fence alone.
        *active = None;
        drop(active);
        self.publish_refresh_record(&lifecycle, storage.as_mut(), &intent, request.credentials)
    }

    /// Publish a freshly enrolled complete record for this exact owner and clear its refresh fence.
    /// This is a trusted host maintenance operation, not a plugin service or implicit retry.
    /// The host must authorize explicit re-enrollment and settle/cancel outstanding invocation work
    /// before calling; an old remote exchange must never be interpreted as the fresh enrollment.
    ///
    /// # Errors
    /// Fails when there is no refresh fence. Foreign profiles, incomplete records, unresolved
    /// device provisioning, and uncertain writes preserve the fence. Interrupted rotation is not recovered by replaying the remote exchange.
    pub fn reenroll_after_refresh(
        &self,
        resolved: &ResolvedAuthProfile,
        credentials: BTreeMap<String, Option<String>>,
    ) -> Result<AuthCredentialUpdateResponse, AuthVaultLifecycleError> {
        let lifecycle = self.refresh_lifecycle(resolved)?;
        bcode_provider_auth_models::AuthCredentialUpdateRequest {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            provider_id: resolved.provider_id.clone(),
            profile: resolved.profile_name.clone(),
            credentials: credentials.clone(),
        }
        .validate()
        .map_err(|_| AuthVaultLifecycleError::InvalidCredential)?;
        Self::validate_refresh_record(&lifecycle, &credentials)?;
        let mut storage = self.storage.lock().map_err(|_| unavailable())?;
        let intent = storage.refresh_intent().map_err(|_| unavailable())?;
        if intent.profile_binding != super::provisioning_binding(resolved)? {
            return Err(AuthVaultLifecycleError::InvalidCredential);
        }
        *self.active_refresh.lock().map_err(|_| unavailable())? = None;
        *self.active_enrollment.lock().map_err(|_| unavailable())? = None;
        self.publish_refresh_record(&lifecycle, storage.as_mut(), &intent, credentials)
    }

    pub(super) fn publish_refresh_record(
        &self,
        lifecycle: &AuthVaultLifecycle<'_>,
        storage: &mut dyn AuthCustodyStorage,
        intent: &AuthRefreshIntent,
        credentials: BTreeMap<String, Option<String>>,
    ) -> Result<AuthCredentialUpdateResponse, AuthVaultLifecycleError> {
        let updated_credentials = credentials.keys().cloned().collect();
        let identities = self
            .identities
            .iter()
            .map(|value| value.as_str())
            .collect::<Vec<_>>();
        // Only this validated commit bypasses the refresh admission guard. Device provisioning
        // and vault policy still run unchanged, and the fence remains until durable publication.
        lifecycle.update_with(credentials, |changes| {
            lifecycle.persist_to_custody(
                &mut RefreshCommitStorage(storage),
                &identities,
                self.passphrase.as_ref().map(|value| value.as_str()),
                changes,
                self.key_source.as_deref(),
                self.device_source.as_deref(),
            )
        })?;
        storage.finish_refresh(intent).map_err(|_| unavailable())?;
        Ok(AuthCredentialUpdateResponse {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            updated_credentials,
        })
    }
}

struct RefreshCommitStorage<'a>(&'a mut dyn AuthCustodyStorage);
impl AuthCustodyStorage for RefreshCommitStorage<'_> {
    fn read(&self) -> Result<Vec<u8>, CustodyStorageError> {
        self.0.read()
    }
    fn compare_and_publish(
        &mut self,
        expected: &[u8],
        ciphertext: &[u8],
    ) -> Result<(), CustodyStorageError> {
        self.0.compare_and_publish(expected, ciphertext)
    }
    fn ensure_no_refresh(&self) -> Result<(), CustodyStorageError> {
        Ok(())
    }
    fn ensure_no_provisioning(&self) -> Result<(), CustodyStorageError> {
        self.0.ensure_no_provisioning()
    }
    fn begin_provisioning(
        &self,
        intent: &super::AuthProvisioningIntent,
    ) -> Result<(), CustodyStorageError> {
        self.0.begin_provisioning(intent)
    }
    fn provisioning_intent(&self) -> Result<super::AuthProvisioningIntent, CustodyStorageError> {
        self.0.provisioning_intent()
    }
    fn finish_provisioning(&self) -> Result<(), CustodyStorageError> {
        self.0.finish_provisioning()
    }
}

/// Route typed refresh operations using canonical plugin/provider/profile authorization.
///
/// Pass the same retained custody used for request materialization and credential updates.
/// Without custody, the resolved profile's native vault is used, coordinated by a durable fence
/// stored beside it; there is never an unfenced fallback.
#[must_use]
pub fn resolve_refresh_service_request_with_custody<'registry>(
    config: &bcode_config::BcodeConfig,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    caller_plugin_id: &str,
    registered_provider: impl FnOnce(&str) -> Option<RegisteredAuthProviderOwner<'registry>>,
    call: &NestedCall,
    custody: Option<&dyn AuthCredentialCustody>,
) -> ServiceOutcome {
    if !is_refresh_operation(call) {
        return ServiceOutcome::Unsupported;
    }
    let operation = read_operation(call);
    let Some(operation) = operation else {
        return ServiceOutcome::failed("invalid_request", "invalid credential refresh request");
    };
    let (provider_id, profile) = match &operation {
        RefreshOperation::Begin(value) => (&value.provider_id, &value.profile),
        RefreshOperation::Dispatch(value) | RefreshOperation::Abandon(value) => {
            (&value.provider_id, &value.profile)
        }
        RefreshOperation::Commit(value) => (&value.provider_id, &value.profile),
    };
    let Some(registered) = registered_provider(provider_id) else {
        return ServiceOutcome::failed(
            "auth_provider_unregistered",
            "authentication provider is not registered",
        );
    };
    if registered.plugin_id != caller_plugin_id {
        return ServiceOutcome::failed(
            "auth_owner_mismatch",
            "authentication provider is owned by another plugin",
        );
    }
    let Ok(resolved) = crate::resolve_auth_provider_profile(
        config,
        provider_id,
        caller_plugin_id,
        Some(profile),
        runtime,
    ) else {
        return ServiceOutcome::failed(
            "auth_profile_unavailable",
            "credential refresh profile is unavailable",
        );
    };
    let Some(method) = registered
        .methods
        .iter()
        .find(|method| Some(method.method_id()) == resolved.profile.scheme.as_deref())
    else {
        return ServiceOutcome::failed(
            "auth_profile_unavailable",
            "credential refresh method is unavailable",
        );
    };
    let result = if let Some(custody) = custody {
        match operation {
            RefreshOperation::Begin(value) => custody
                .begin_refresh(&resolved, value)
                .map(|value| ServiceOutcome::answer::<BeginRefreshEndpoint>(&value)),
            RefreshOperation::Dispatch(value) => custody
                .dispatch_refresh(&resolved, value)
                .map(|value| ServiceOutcome::answer::<DispatchRefreshEndpoint>(&value)),
            RefreshOperation::Abandon(value) => custody
                .abandon_refresh(&resolved, value)
                .map(|value| ServiceOutcome::answer::<AbandonRefreshEndpoint>(&value)),
            RefreshOperation::Commit(value) => custody
                .commit_refresh(&resolved, value)
                .map(|value| ServiceOutcome::answer::<CommitRefreshEndpoint>(&value)),
        }
    } else {
        native::resolve(&resolved, method, operation)
    };
    match result {
        Ok(answer) => answer,
        Err(AuthVaultLifecycleError::RefreshUnsupported) => ServiceOutcome::failed(
            "auth_refresh_unavailable",
            "durable refresh coordination is unavailable",
        ),
        Err(AuthVaultLifecycleError::RefreshStale) => ServiceOutcome::failed(
            "auth_refresh_stale",
            "credential snapshot changed; reload before retrying",
        ),
        Err(AuthVaultLifecycleError::VaultBusy) => ServiceOutcome::failed(
            "auth_refresh_busy",
            "the credential vault is busy with another credential operation; retry",
        ),
        Err(_) => ServiceOutcome::failed(
            "auth_refresh_blocked",
            "an earlier credential refresh of this auth profile is still running or did not finish; retry, and sign in to the profile again if it persists",
        ),
    }
}

/// Whether `call` belongs to the refresh protocol.
pub(super) fn is_refresh_operation(call: &NestedCall) -> bool {
    call.names::<BeginRefreshEndpoint>()
        || call.names::<DispatchRefreshEndpoint>()
        || call.names::<AbandonRefreshEndpoint>()
        || call.names::<CommitRefreshEndpoint>()
}

/// Read one valid refresh call.
fn read_operation(call: &NestedCall) -> Option<RefreshOperation> {
    if let Some(call) = call.read::<BeginRefreshEndpoint>() {
        return Some(call.request)
            .filter(|value| value.validate().is_ok())
            .map(RefreshOperation::Begin);
    }
    if let Some(call) = call.read::<DispatchRefreshEndpoint>() {
        return Some(call.request)
            .filter(|value| value.validate().is_ok())
            .map(RefreshOperation::Dispatch);
    }
    if let Some(call) = call.read::<AbandonRefreshEndpoint>() {
        return Some(call.request)
            .filter(|value| value.validate().is_ok())
            .map(RefreshOperation::Abandon);
    }
    call.read::<CommitRefreshEndpoint>()
        .map(|call| call.request)
        .filter(|value| value.validate().is_ok())
        .map(RefreshOperation::Commit)
}
