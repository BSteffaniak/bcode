//! Account management never publishes routing decisions.

use super::{
    AuthProviderContribution, BcodeConfig, EnrollmentError, EnrollmentPlan, metadata_for_primary,
};
use crate::ResolvedAuthProfile;
use bcode_config::{ConfigError, RuntimeAuthTransaction};

impl EnrollmentPlan {
    pub(in crate::enrollment) fn validate_named(
        &self,
        config: &BcodeConfig,
        provider: &AuthProviderContribution,
        existing: Option<&ResolvedAuthProfile>,
    ) -> Result<(), EnrollmentError> {
        let target = &self.metadata;
        let name = &self.result.profile;
        if self.prepared.publish_runtime != existing.is_none()
            || existing.is_some_and(|profile| profile != &self.original)
            || target.storage_profile.trim().is_empty()
            || target.vault.as_os_str().is_empty()
        {
            return Err(EnrollmentError::DestinationConflict);
        }
        // An account with a different display name can still write to the same
        // vault slot. Check declarative, registry and pool-only accounts alike.
        let aliases = |other: &str, storage: &str, vault: &std::path::Path| {
            other != name && storage == target.storage_profile && vault == target.vault
        };
        for (other, profile) in &config.auth.profiles {
            let storage = profile.settings.get("profile").unwrap_or(other);
            let vault = profile.settings.get("vault").map_or_else(
                bcode_config::default_auth_vault_path,
                std::path::PathBuf::from,
            );
            if aliases(other, storage, &vault) {
                return Err(EnrollmentError::DestinationConflict);
            }
        }
        if self
            .expected
            .profiles
            .iter()
            .any(|(other, profile)| aliases(other, &profile.storage_profile, &profile.vault))
        {
            return Err(EnrollmentError::DestinationConflict);
        }
        let primary = metadata_for_primary(&self.original);
        for pool in self.expected.pools.values() {
            for member in &pool.profiles {
                if aliases(&member.auth_profile, &member.storage_profile, &member.vault) {
                    return Err(EnrollmentError::DestinationConflict);
                }
                if member.auth_profile == *name {
                    let mut effective = member.clone();
                    effective.owner_plugin_id =
                        crate::owned_pool_member_config(pool, member).owner_plugin_id;
                    if pool
                        .provider_id
                        .as_ref()
                        .is_some_and(|id| id != &target.provider_id)
                        || [
                            pool.owner_plugin_id.as_ref(),
                            pool.provider_plugin_id.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|id| id != &target.owner_plugin_id)
                        || !super::super::effective_mapping::members_match(
                            &effective, &primary, provider,
                        )
                    {
                        return Err(EnrollmentError::DestinationConflict);
                    }
                }
            }
        }
        Ok(())
    }

    /// Reject a stale named-account plan before initiating or saving credentials.
    /// Pass freshly loaded effective configuration and a strict registry snapshot.
    /// This is not a lock on the vault; callers must also enforce create-only
    /// custody for additions. Completion checks metadata again after custody.
    ///
    /// # Errors
    /// Rejects legacy plans, changed registry/configuration or modified destinations.
    pub fn validate_account(
        &self,
        config: &BcodeConfig,
        runtime: &bcode_config::RuntimeAuthSubscriptions,
    ) -> Result<(), ConfigError> {
        if !matches!(
            self.publication,
            super::Publication::ProfileOnly | super::Publication::Reconnect
        ) || runtime != &self.expected
        {
            return Err(ConfigError::Composition { message: "Account selection or metadata changed; review the account again before authentication".into() });
        }
        super::validate_completion(self, config).map_err(|_| ConfigError::Composition {
            message:
                "Account configuration changed; review the account again before authentication"
                    .into(),
        })
    }

    /// Save named credentials and publish only the reviewed account under registry ownership.
    ///
    /// # Errors
    /// Rejects stale plans, empty credentials, existing add destinations and failed custody or publication.
    pub fn save_account(
        &self,
        credentials: std::collections::BTreeMap<String, String>,
    ) -> Result<super::EnrollmentResult, ConfigError> {
        let config = bcode_config::load_config()?;
        let mut transaction = RuntimeAuthTransaction::acquire()?;
        self.save_account_with(&config, &mut transaction, credentials)?;
        Ok(self.result.clone())
    }

    fn save_account_with(
        &self,
        config: &BcodeConfig,
        transaction: &mut RuntimeAuthTransaction,
        credentials: std::collections::BTreeMap<String, String>,
    ) -> Result<(), ConfigError> {
        self.validate_account(config, &transaction.snapshot()?)?;
        if credentials.is_empty() || credentials.values().any(String::is_empty) {
            return Err(ConfigError::Composition {
                message: "No usable credentials returned for the account".into(),
            });
        }
        let method = self
            .named_method
            .as_ref()
            .ok_or_else(|| ConfigError::Composition {
                message: "Missing reviewed account method".into(),
            })?;
        let lifecycle = crate::lifecycle::AuthVaultLifecycle::new(
            &self.original,
            &self.original.provider_id,
            &self.original.owner_plugin_id,
            method,
        )
        .map_err(|_| ConfigError::Composition {
            message: "Invalid account destination".into(),
        })?;
        if self.publication == super::Publication::ProfileOnly {
            lifecycle.create_account(credentials)
        } else {
            self.validate_renewal(config, &self.expected)?;
            lifecycle.replace_owned(credentials).map(|_| ())
        }.map_err(|_| ConfigError::Composition { message: "Account credential write failed or destination occupied; inspect account state before retrying".into() })?;
        self.complete_named(config, transaction)
    }

    pub(super) fn validate_renewal(
        &self,
        config: &BcodeConfig,
        runtime: &bcode_config::RuntimeAuthSubscriptions,
    ) -> Result<(), ConfigError> {
        let current = crate::resolve_auth_provider_profile(
            config, &self.original.provider_id, &self.original.owner_plugin_id,
            Some(&self.original.profile_name), runtime,
        ).map_err(|_| bcode_config::ConfigError::Composition { message: "Account ownership changed during reauthentication; credentials saved but routing metadata was not changed.".to_owned() })?;
        if current != self.original || self.prepared.resolved != self.original {
            return Err(bcode_config::ConfigError::Composition { message: "Account destination or policy changed during reauthentication; routing metadata preserved. Inspect account state before retrying.".to_owned() });
        }
        Ok(())
    }

    pub(super) fn complete_named(
        &self,
        config: &BcodeConfig,
        transaction: &mut RuntimeAuthTransaction,
    ) -> Result<(), ConfigError> {
        let mut next = transaction.snapshot()?;
        self.validate_account(config, &next).map_err(|_| ConfigError::Composition {
            message: "Account changed during enrollment; credentials saved but metadata not published. Inspect account state before retrying.".into(),
        })?;
        if self.publication == super::Publication::Reconnect {
            return self.validate_renewal(config, &next);
        }
        if next
            .profiles
            .insert(self.result.profile.clone(), self.metadata.clone())
            .is_some()
        {
            return Err(ConfigError::Composition {
                message: "Named account already exists; metadata preserved".into(),
            });
        }
        transaction.commit(&self.expected, &next)
    }
}
