//! Exact account dispatch and local inspection share the same owned credential mapping.

use super::{AuthMethodContribution, AuthVaultLifecycle, AuthVaultLifecycleError, BTreeMap};
use bcode_provider_auth_models::managed::{AuthReadiness, ManagedAuthFailure};
use zeroize::Zeroize as _;

fn readiness(method: &AuthMethodContribution, values: &BTreeMap<String, String>) -> AuthReadiness {
    if values.is_empty() {
        return AuthReadiness::LoginRequired;
    }
    match method {
        AuthMethodContribution::SecretFields { fields, .. }
            if fields.iter().all(|field| {
                values
                    .get(&field.credential_id)
                    .map_or(field.optional, |value| {
                        !value.trim().is_empty() && field.validation.validate_secret(value).is_ok()
                    })
            }) =>
        {
            AuthReadiness::Ready
        }
        // Only the provider can assess token expiry and refresh semantics.
        AuthMethodContribution::Interactive { credentials, .. }
            if credentials.iter().all(|field| {
                values
                    .get(&field.credential_id)
                    .is_some_and(|value| !value.trim().is_empty())
            }) =>
        {
            AuthReadiness::Unknown
        }
        _ => AuthReadiness::LoginRequired,
    }
}

impl AuthVaultLifecycle<'_> {
    /// Explicitly inspect this account only. Never verifies remotely or exposes vault errors.
    #[must_use]
    pub fn local_readiness(&self) -> AuthReadiness {
        self.inspect_local().unwrap_or(AuthReadiness::Blocked {
            failure: ManagedAuthFailure::Uncertain,
        })
    }

    pub(super) fn inspect_local(&self) -> Result<AuthReadiness, AuthVaultLifecycleError> {
        let mut values = self.read()?;
        let status = readiness(self.method, &values);
        for value in values.values_mut() {
            value.zeroize();
        }
        Ok(status)
    }

    /// Materialize only the selected vault profile for provider dispatch. No environment,
    /// pool, or default account lookup is performed. Never return this to a frontend.
    ///
    /// # Errors
    /// Fails for unavailable custody, invalid mappings or incomplete credentials.
    pub fn materialize_exact(
        &self,
    ) -> Result<bcode_model::ProviderAuthContext, AuthVaultLifecycleError> {
        self.materialize_values(self.read()?)
    }

    pub(crate) fn materialize_values(
        &self,
        mut values: BTreeMap<String, String>,
    ) -> Result<bcode_model::ProviderAuthContext, AuthVaultLifecycleError> {
        let keys = self.credential_storage_keys()?;
        if values.keys().any(|id| !keys.contains_key(id))
            || !matches!(
                readiness(self.method, &values),
                AuthReadiness::Ready | AuthReadiness::Unknown
            )
        {
            for value in values.values_mut() {
                value.zeroize();
            }
            return Err(AuthVaultLifecycleError::InvalidCredential);
        }
        let profile = &self.resolved.profile;
        Ok(bcode_model::ProviderAuthContext {
            profile: Some(self.resolved.profile_name.clone()),
            backend: Some(profile.backend.clone()),
            scheme: profile.scheme.clone(),
            storage: values
                .keys()
                .map(|id| {
                    (
                        id.clone(),
                        bcode_model::ProviderAuthStorageRef {
                            backend: profile.backend.clone(),
                            profile: self.storage_profile().to_owned(),
                            key: keys[id].clone(),
                            vault: profile.settings.get("vault").cloned(),
                        },
                    )
                })
                .collect(),
            credentials: values
                .into_iter()
                .map(|(id, value)| {
                    (
                        id,
                        bcode_model::ProviderAuthCredential {
                            value,
                            source: None,
                        },
                    )
                })
                .collect(),
            ..Default::default()
        })
    }
}
