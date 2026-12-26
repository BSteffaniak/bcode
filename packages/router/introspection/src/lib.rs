#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Generic cache and dynamic policy helpers for live provider introspection.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_introspection_models::{
    AccountStatus, DynamicPolicyEffect, IntrospectionSnapshot, ResourcePool, ResourceSelector,
};
use brouter_provider_models::ProviderId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Introspection cache error.
#[derive(Debug, Error)]
pub enum IntrospectionError {
    #[error("failed to read introspection cache {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to write introspection cache {path}: {source}")]
    Write {
        /// The cache file, or its parent directory when creating that directory failed.
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse introspection cache {path}: {source}")]
    Parse {
        path: String,
        source: serde_json::Error,
    },
    #[error("failed to encode introspection cache: {0}")]
    Encode(#[from] serde_json::Error),
}

/// File cache of provider introspection snapshots.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IntrospectionCache {
    #[serde(default)]
    pub providers: BTreeMap<ProviderId, IntrospectionSnapshot>,
}

impl IntrospectionCache {
    /// Loads a cache file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, IntrospectionError> {
        let contents =
            std::fs::read_to_string(path).map_err(|source| IntrospectionError::Read {
                path: path.display().to_string(),
                source,
            })?;
        serde_json::from_str(&contents).map_err(|source| IntrospectionError::Parse {
            path: path.display().to_string(),
            source,
        })
    }

    /// Saves a cache file, creating missing parent directories and replacing any
    /// existing file.
    ///
    /// # Errors
    ///
    /// Returns an error when the cache cannot be serialized or written.
    pub fn save(&self, path: &Path) -> Result<(), IntrospectionError> {
        let contents = serde_json::to_string_pretty(self)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| IntrospectionError::Write {
                path: parent.display().to_string(),
                source,
            })?;
        }
        std::fs::write(path, contents).map_err(|source| IntrospectionError::Write {
            path: path.display().to_string(),
            source,
        })
    }

    /// Returns the cached snapshot for a provider if it was fetched at most
    /// `max_age_ms` milliseconds ago.
    ///
    /// A snapshot with a fetch time in the future counts as just fetched.
    #[must_use]
    pub fn fresh_snapshot(
        &self,
        provider: &ProviderId,
        max_age_ms: u64,
    ) -> Option<&IntrospectionSnapshot> {
        let snapshot = self.providers.get(provider)?;
        let age = now_millis().saturating_sub(snapshot.fetched_at_ms);
        (age <= max_age_ms).then_some(snapshot)
    }
}

/// Generic dynamic policy thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DynamicPolicyConfig {
    /// A resource pool whose remaining ratio is at or below this, but above
    /// `critical_remaining_ratio`, is low.
    pub low_remaining_ratio: f64,
    /// A resource pool whose remaining ratio is at or below this is critical, and
    /// what it applies to is excluded.
    pub critical_remaining_ratio: f64,
    /// Score penalty for what a low resource pool applies to.
    pub low_remaining_penalty: f64,
    /// Whether to exclude a provider whose account status is exhausted. Critical
    /// resource pools cause exclusions regardless of this setting.
    pub exclude_when_exhausted: bool,
}

impl Default for DynamicPolicyConfig {
    fn default() -> Self {
        Self {
            low_remaining_ratio: 0.25,
            critical_remaining_ratio: 0.05,
            low_remaining_penalty: 30.0,
            exclude_when_exhausted: true,
        }
    }
}

/// Builds generic dynamic policy effects from account snapshots.
///
/// Snapshots without account state produce no effects, and neither do resource
/// pools that have expired at `now_ms`, in Unix milliseconds, or whose remaining
/// ratio is unknown. A disabled account produces only an exclusion of its
/// provider, whatever the configuration, as it cannot serve requests. A critical pool produces only an
/// exclusion. A low pool produces a penalty, plus one effect disabling each
/// attribute key and value in `disable_attributes_when_low`.
///
/// A pool's effects use its `applies_to` selector unchanged, so they are not
/// limited to the snapshot's provider unless the selector says so.
#[must_use]
pub fn dynamic_policy_effects<'a>(
    snapshots: impl IntoIterator<Item = &'a IntrospectionSnapshot>,
    config: DynamicPolicyConfig,
    disable_attributes_when_low: &BTreeMap<String, String>,
    now_ms: u64,
) -> Vec<DynamicPolicyEffect> {
    let mut effects = Vec::new();
    for snapshot in snapshots {
        let Some(account) = &snapshot.account else {
            continue;
        };
        let unusable = match account.status {
            AccountStatus::Disabled => Some("disabled"),
            AccountStatus::Exhausted if config.exclude_when_exhausted => Some("exhausted"),
            _ => None,
        };
        if let Some(state) = unusable {
            effects.push(DynamicPolicyEffect::Exclude {
                selector: ResourceSelector {
                    providers: vec![snapshot.provider.clone()],
                    ..ResourceSelector::default()
                },
                reason: format!("provider {} account is {state}", snapshot.provider),
            });
        }
        if account.status == AccountStatus::Disabled {
            continue;
        }
        for pool in account.pools.iter().filter(|pool| !pool.is_expired(now_ms)) {
            append_pool_effects(&mut effects, pool, config, disable_attributes_when_low);
        }
    }
    effects
}

fn append_pool_effects(
    effects: &mut Vec<DynamicPolicyEffect>,
    pool: &ResourcePool,
    config: DynamicPolicyConfig,
    disable_attributes_when_low: &BTreeMap<String, String>,
) {
    let Some(ratio) = pool.remaining_ratio() else {
        return;
    };
    if ratio <= config.critical_remaining_ratio {
        effects.push(DynamicPolicyEffect::Exclude {
            selector: pool.applies_to.clone(),
            reason: format!(
                "resource pool {} remaining ratio {ratio:.3} is critical",
                pool.id
            ),
        });
    } else if ratio <= config.low_remaining_ratio {
        effects.push(DynamicPolicyEffect::Penalize {
            selector: pool.applies_to.clone(),
            penalty: config.low_remaining_penalty,
            reason: format!(
                "resource pool {} remaining ratio {ratio:.3} is low",
                pool.id
            ),
        });
        for (key, value) in disable_attributes_when_low {
            effects.push(DynamicPolicyEffect::DisableAttribute {
                selector: pool.applies_to.clone(),
                key: key.clone(),
                value: value.clone(),
                reason: format!(
                    "resource pool {} remaining ratio {ratio:.3} is low",
                    pool.id
                ),
            });
        }
    }
}

/// Returns the current Unix timestamp in milliseconds.
///
/// Returns 0 if the system clock is set before the Unix epoch.
#[must_use]
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use brouter_catalog_models::MetadataProvenance;
    use brouter_introspection_models::{
        AccountSnapshot, AccountStatus, ResourceKind, ResourcePool, ResourceScope, ResourceUnit,
        SnapshotSource, SnapshotSourceKind,
    };

    use super::*;

    /// Snapshot of an account with a single pool that has a fifth remaining.
    fn snapshot(status: AccountStatus, expires_at_ms: Option<u64>) -> IntrospectionSnapshot {
        let provider = ProviderId::new("openrouter");
        IntrospectionSnapshot {
            provider: provider.clone(),
            fetched_at_ms: now_millis(),
            source: SnapshotSource {
                kind: SnapshotSourceKind::ProviderApi,
                endpoint: None,
                label: None,
            },
            catalog: None,
            account: Some(AccountSnapshot {
                account_id: None,
                status,
                pools: vec![ResourcePool {
                    id: "credits".to_string(),
                    scope: ResourceScope::Provider,
                    kind: ResourceKind::MonetaryCredit,
                    unit: ResourceUnit::Usd,
                    remaining: Some(2.0),
                    total: Some(10.0),
                    used: Some(8.0),
                    refill_at_ms: None,
                    reset_at_ms: None,
                    expires_at_ms,
                    applies_to: ResourceSelector {
                        providers: vec![provider],
                        ..ResourceSelector::default()
                    },
                    provenance: MetadataProvenance::default(),
                }],
            }),
            warnings: Vec::new(),
        }
    }

    fn effects(
        snapshot: &IntrospectionSnapshot,
        exclude_when_exhausted: bool,
    ) -> Vec<DynamicPolicyEffect> {
        dynamic_policy_effects(
            [snapshot],
            DynamicPolicyConfig {
                exclude_when_exhausted,
                ..DynamicPolicyConfig::default()
            },
            &BTreeMap::from([("latency_class".to_string(), "priority".to_string())]),
            NOW_MS,
        )
    }

    const NOW_MS: u64 = 1_000;

    #[test]
    fn unusable_accounts_exclude_their_provider() {
        for (status, exclude_when_exhausted, excluded) in [
            (AccountStatus::Disabled, true, true),
            (AccountStatus::Disabled, false, true),
            (AccountStatus::Exhausted, true, true),
            (AccountStatus::Exhausted, false, false),
            (AccountStatus::Available, true, false),
            (AccountStatus::Unknown, true, false),
        ] {
            let effects = effects(&snapshot(status, None), exclude_when_exhausted);
            let excludes_provider = effects.iter().any(|effect| {
                matches!(effect, DynamicPolicyEffect::Exclude { selector, .. }
                    if selector.providers == [ProviderId::new("openrouter")])
            });
            assert_eq!(excludes_provider, excluded, "{status:?}");
            // The pools of a disabled account say nothing any more.
            assert_eq!(
                effects.len() == 1,
                status == AccountStatus::Disabled,
                "{status:?}"
            );
        }
    }

    #[test]
    fn expired_pools_have_no_effect() {
        for (expires_at_ms, counts) in [
            (None, true),
            (Some(NOW_MS + 1), true),
            (Some(NOW_MS), false),
            (Some(NOW_MS - 1), false),
        ] {
            let effects = effects(&snapshot(AccountStatus::Available, expires_at_ms), true);
            assert_eq!(!effects.is_empty(), counts, "{expires_at_ms:?}");
        }
    }

    #[test]
    fn low_resource_pool_penalizes_and_disables_attributes() {
        let effects = effects(&snapshot(AccountStatus::Available, None), true);

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, DynamicPolicyEffect::Penalize { .. }))
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, DynamicPolicyEffect::DisableAttribute { .. }))
        );
    }
}
