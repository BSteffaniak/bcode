//! Account identity, user metadata, and frozen dispatch constraints.

use bcode_config::account_settings::AccountSettings;
use bcode_provider_auth_models::{
    AccountId, AccountPauseState, AccountReadiness, AccountRoute, AccountSummary,
};
use std::collections::BTreeMap;

/// Deduplicate configured and enrolled accounts without materializing credentials.
///
/// Each account's `provider_id` is its owning plugin ID; profiles without an owner are omitted.
#[must_use]
pub fn accounts(
    config: &bcode_config::BcodeConfig,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    settings: &AccountSettings,
    now: u64,
) -> Vec<AccountSummary> {
    let mut accounts = BTreeMap::<AccountId, AccountSummary>::new();
    let mut insert = |provider: &str, profile: &str| {
        let account = AccountId {
            provider_id: provider.into(),
            profile: profile.into(),
        };
        let metadata = settings
            .accounts
            .iter()
            .find(|entry| entry.account == account);
        let pause = metadata.map_or(AccountPauseState::Eligible, |entry| {
            effective_pause(&entry.pause, now)
        });
        accounts
            .entry(account.clone())
            .or_insert_with(|| AccountSummary {
                account,
                label: metadata
                    .and_then(|entry| entry.label.clone())
                    .unwrap_or_else(|| profile.into()),
                pools: Vec::new(),
                pause,
                readiness: AccountReadiness::Unknown,
                last_used_unix: settings
                    .last_used
                    .values()
                    .filter(|usage| {
                        usage.account.provider_id == provider && usage.account.profile == profile
                    })
                    .map(|usage| usage.observed_at_ms / 1000)
                    .max(),
            });
    };
    for (name, profile) in &config.auth.profiles {
        if let Some(owner) = &profile.owner_plugin_id {
            insert(owner, name);
        }
    }
    for (name, profile) in &registry.profiles {
        insert(&profile.owner_plugin_id, name);
    }
    for pool in registry.pools.values() {
        for profile in &pool.profiles {
            if let Some(owner) = &profile.owner_plugin_id {
                insert(owner, &profile.auth_profile);
            }
        }
    }
    let observed = crate::auth_pool_state::load_state();
    for summary in accounts.values_mut() {
        for (name, pool) in &config.auth.pools {
            if pool.profiles.contains(&summary.account.profile)
                && pool
                    .provider_plugin_id
                    .as_ref()
                    .is_none_or(|owner| owner == &summary.account.provider_id)
            {
                summary.pools.push(name.clone());
            }
        }
        for (name, pool) in &registry.pools {
            if pool.profiles.iter().any(|profile| {
                profile.auth_profile == summary.account.profile
                    && profile.owner_plugin_id.as_deref() == Some(&summary.account.provider_id)
            }) && !summary.pools.contains(name)
            {
                summary.pools.push(name.clone());
            }
        }
        summary.pools.sort();
        if let Some(until_unix) = summary
            .pools
            .iter()
            .filter_map(|pool| {
                observed
                    .entries
                    .get(&format!("{pool}/{}", summary.account.profile))
            })
            .map(|entry| entry.cooldown_until_unix)
            .filter(|until| *until > now)
            .max()
        {
            summary.readiness = AccountReadiness::Cooldown { until_unix };
        }
    }
    accounts.into_values().collect()
}

/// Evaluate a timed pause against one snapshot timestamp.
#[must_use]
pub const fn effective_pause(pause: &AccountPauseState, now: u64) -> AccountPauseState {
    match pause {
        AccountPauseState::Until { unix_seconds } if *unix_seconds > now => {
            AccountPauseState::Until {
                unix_seconds: *unix_seconds,
            }
        }
        AccountPauseState::Manual => AccountPauseState::Manual,
        _ => AccountPauseState::Eligible,
    }
}

/// Validate a route against visible accounts and the session's effective provider.
///
/// # Errors
/// Rejects foreign, unknown, duplicate, or more than 32 alternatives before materialization.
pub fn validate_route(
    route: &AccountRoute,
    provider: Option<&str>,
    visible: &[AccountSummary],
) -> Result<(), &'static str> {
    let requested = match route {
        AccountRoute::FollowConfiguration => return Ok(()),
        AccountRoute::Only { account } => vec![account],
        AccountRoute::Prefer {
            account,
            alternatives,
        } => {
            if alternatives.len() > 32 {
                return Err("too many fallback accounts");
            }
            std::iter::once(account).chain(alternatives).collect()
        }
    };
    let mut seen = std::collections::BTreeSet::new();
    for account in requested {
        if provider != Some(account.provider_id.as_str())
            || !seen.insert(account)
            || !visible.iter().any(|entry| &entry.account == account)
        {
            return Err("account is unavailable for this provider and configuration");
        }
    }
    Ok(())
}

/// Require an exact account to agree with the session's primary route. Fallback
/// membership alone does not authorize a different primary account.
///
/// # Errors
/// Rejects conflicting provider or profile identities.
pub fn validate_exact_session_route(
    route: &AccountRoute,
    owner: &str,
    required: &str,
) -> Result<(), &'static str> {
    if let AccountRoute::Only { account } | AccountRoute::Prefer { account, .. } = route
        && (account.provider_id != owner || account.profile != required)
    {
        return Err("required account conflicts with session routing");
    }
    Ok(())
}

/// Check a host-materialized request against the account required before dispatch.
/// The host must obtain the credentials from the selected account's vault.
///
/// # Errors
/// Rejects missing or changed identity, competing auth sources, and absent credentials.
pub fn validate_required_account(
    context: &bcode_model::ProviderRequestContext,
    required: &str,
) -> Result<(), &'static str> {
    validate_required_route(context, required)?;
    if context.auth.is_none() {
        return Err("required account credentials are unavailable");
    }
    Ok(())
}

// Session selections may carry only metadata until the host materializes the vault at dispatch.
fn validate_required_route(
    context: &bcode_model::ProviderRequestContext,
    required: &str,
) -> Result<(), &'static str> {
    if required.trim().is_empty()
        || context.account_reference.as_deref() != Some(required)
        || context.auth_profile.as_deref() != Some(required)
        || context.auth_pool.is_some()
        || !context.auth_candidates.is_empty()
        || context.external_auth_binding.is_some()
        || !context.env.is_empty()
    {
        return Err("required account conflicts with request authentication");
    }
    if let Some(auth) = &context.auth
        && (auth.profile.as_deref() != Some(required)
            || auth.credentials.is_empty()
            || auth
                .credentials
                .values()
                .any(|credential| credential.value.trim().is_empty()))
    {
        return Err("required account credentials are unavailable");
    }
    Ok(())
}

/// Freeze account eligibility into the credential candidates sent to provider plugins.
///
/// A required account stays standalone; metadata-only selections require host materialization
/// and [`validate_required_account`] before dispatch.
///
/// No settings reads happen inside provider retries. Only/prefer never inherit implicit
/// environment fallback, pool priming, or candidates outside the explicit list.
///
/// # Errors
/// Rejects invalid ownership, invalid credentials of a required account, and routes with no
/// eligible account. Other accounts are accepted without usable credentials.
pub fn freeze(
    config: &bcode_config::BcodeConfig,
    registry: &bcode_config::RuntimeAuthSubscriptions,
    settings: &AccountSettings,
    route: &AccountRoute,
    provider: Option<&str>,
    context: &mut bcode_model::ProviderRequestContext,
    now: u64,
) -> Result<(), &'static str> {
    let visible = accounts(config, registry, settings, now);
    validate_route(route, provider, &visible)?;
    let eligible = |profile: Option<&str>| {
        !visible.iter().any(|entry| {
            Some(entry.account.provider_id.as_str()) == provider
                && Some(entry.account.profile.as_str()) == profile
                && entry.pause != AccountPauseState::Eligible
        })
    };
    if let Some(required) = context.account_reference.as_deref() {
        validate_required_route(context, required)?;
        let owner = provider.ok_or("required account provider is unavailable")?;
        crate::resolve_owned_profile_metadata_with(config, registry, owner, required)?;
        validate_exact_session_route(route, owner, required)?;
        if !eligible(Some(required)) {
            return Err("required account is paused");
        }
        context.auth_pool_routing = bcode_model::ProviderAuthPoolRouting::default();
        context.auth_pool_selection_reason = Some("explicit_account_route".into());
        context.account_routing_frozen = true;
        return Ok(());
    }
    match route {
        AccountRoute::FollowConfiguration => {
            retain_configured_accounts(context, eligible)?;
            crate::auth_pool_routing::apply_auth_pool_selection(context);
        }
        AccountRoute::Only { account } | AccountRoute::Prefer { account, .. } => {
            let alternatives = match route {
                AccountRoute::Prefer { alternatives, .. } => alternatives.as_slice(),
                _ => &[],
            };
            let mut candidates = Vec::new();
            for account in std::iter::once(account).chain(alternatives) {
                if !eligible(Some(&account.profile)) {
                    continue;
                }
                // Resolve against this configuration's already-selected registry, never a second ambient registry read.
                if let Some(existing) = retained_candidate(context, account) {
                    candidates.push(existing);
                    continue;
                }
                let mut selected = config.clone();
                if !selected.auth.profiles.contains_key(&account.profile) {
                    let profile = crate::selected_runtime_auth_profile(
                        config,
                        registry,
                        &account.profile,
                        Some(&account.provider_id),
                    )
                    .map(|resolved| resolved.profile)
                    .or_else(|| {
                        registry.pools.keys().find_map(|pool| {
                            crate::runtime_pool_candidate_profile(
                                config,
                                registry,
                                pool,
                                &account.profile,
                                Some(&account.provider_id),
                            )
                        })
                    })
                    .ok_or("account ownership is unavailable")?;
                    selected
                        .auth
                        .profiles
                        .insert(account.profile.clone(), profile);
                }
                let resolved = crate::resolve_explicit_profile_context(
                    &selected,
                    &account.provider_id,
                    &account.profile,
                )?;
                candidates.push(bcode_model::ProviderAuthCandidate {
                    profile: Some(account.profile.clone()),
                    auth: resolved.auth.ok_or("account credentials are unavailable")?,
                    env: resolved.env,
                });
            }
            let selected = candidates
                .first()
                .ok_or("all selected accounts are paused")?;
            context.auth_profile.clone_from(&selected.profile);
            context.auth = Some(selected.auth.clone());
            context.env.clone_from(&selected.env);
            context.auth_candidates = candidates;
            context.auth_pool = None;
            context.auth_pool_routing = bcode_model::ProviderAuthPoolRouting::default();
            context.auth_pool_selection_reason = Some("explicit_account_route".into());
        }
    }
    context.account_routing_frozen = true;
    Ok(())
}

fn retain_configured_accounts(
    context: &mut bcode_model::ProviderRequestContext,
    eligible: impl Fn(Option<&str>) -> bool,
) -> Result<(), &'static str> {
    let had_candidates = !context.auth_candidates.is_empty();
    context
        .auth_candidates
        .retain(|candidate| eligible(candidate.profile.as_deref()));
    if had_candidates && context.auth_candidates.is_empty() {
        return Err("all configured accounts are paused");
    }
    if !eligible(context.auth_profile.as_deref()) {
        let candidate = context
            .auth_candidates
            .first()
            .ok_or("selected account is paused and no configured alternative is eligible")?;
        context.auth_profile.clone_from(&candidate.profile);
        context.auth = Some(candidate.auth.clone());
        context.env.clone_from(&candidate.env);
    }
    Ok(())
}

fn retained_candidate(
    context: &bcode_model::ProviderRequestContext,
    account: &AccountId,
) -> Option<bcode_model::ProviderAuthCandidate> {
    if let Some(candidate) = context
        .auth_candidates
        .iter()
        .find(|candidate| candidate.profile.as_deref() == Some(account.profile.as_str()))
    {
        return Some(candidate.clone());
    }
    if context.auth_profile.as_deref() != Some(account.profile.as_str()) {
        return None;
    }
    context
        .auth
        .as_ref()
        .map(|auth| bcode_model::ProviderAuthCandidate {
            profile: Some(account.profile.clone()),
            auth: auth.clone(),
            env: context.env.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn required_context() -> bcode_model::ProviderRequestContext {
        bcode_model::ProviderRequestContext {
            account_reference: Some("one".into()),
            auth_profile: Some("one".into()),
            ..Default::default()
        }
    }

    #[test]
    fn required_account_never_inherits_preferred_alternatives() {
        let (config, mut settings, _) = fixture();
        let registry = bcode_config::RuntimeAuthSubscriptions::default();
        let account = |profile: &str| AccountId {
            provider_id: "test.plugin".into(),
            profile: profile.into(),
        };
        let preferred = AccountRoute::Prefer {
            account: account("one"),
            alternatives: vec![account("two")],
        };
        let select = |settings: &AccountSettings,
                      route: &AccountRoute,
                      context: &mut bcode_model::ProviderRequestContext| {
            freeze(
                &config,
                &registry,
                settings,
                route,
                Some("test.plugin"),
                context,
                1,
            )
        };
        let mut context = required_context();
        select(&settings, &preferred, &mut context).unwrap();
        assert!(context.account_routing_frozen);
        assert_eq!(context.auth_candidates.len(), 0);
        assert!(context.auth.is_none());
        assert!(validate_required_account(&context, "one").is_err());
        let mut original = required_context();
        assert!(
            select(
                &settings,
                &AccountRoute::Only {
                    account: account("two")
                },
                &mut original
            )
            .is_err()
        );
        settings
            .accounts
            .push(bcode_config::account_settings::AccountMetadata {
                account: account("one"),
                label: None,
                pause: AccountPauseState::Manual,
            });
        for route in [preferred, AccountRoute::FollowConfiguration] {
            assert!(select(&settings, &route, &mut original).is_err());
            assert_eq!(original, required_context());
        }
    }

    #[test]
    fn required_account_rejects_pool_before_priming_or_session_failover() {
        let (config, settings, mut context) = fixture();
        context.account_reference = Some("one".into());
        context.auth_pool = Some("pool".into());
        context.auth_pool_routing.priming_enabled = true;
        context.auth_pool_routing.priming_provider_windows = true;
        let original = context.clone();
        assert_eq!(
            crate::auth_pool_routing::prepare_auth_pool_usage(&mut context).len(),
            0
        );
        crate::auth_pool_routing::apply_auth_pool_selection(&mut context);
        assert!(
            crate::session_routing::prepare_session_auth_pool("session", &mut context).is_err()
        );
        assert!(
            freeze(
                &config,
                &bcode_config::RuntimeAuthSubscriptions::default(),
                &settings,
                &AccountRoute::FollowConfiguration,
                Some("test.plugin"),
                &mut context,
                1
            )
            .is_err()
        );
        assert_eq!(context, original);
    }

    #[test]
    fn dispatch_requires_exact_standalone_material() {
        let mut context = required_context();
        context.auth = Some(bcode_model::ProviderAuthContext {
            profile: Some("one".into()),
            credentials: BTreeMap::from([(
                "token".into(),
                bcode_model::ProviderAuthCredential {
                    value: "synthetic".into(),
                    source: None,
                },
            )]),
            ..Default::default()
        });
        validate_required_account(&context, "one").unwrap();
        assert!(validate_required_account(&context, "two").is_err());
        context.external_auth_binding = Some("other".into());
        assert!(validate_required_account(&context, "one").is_err());
        context.external_auth_binding = None;
        context.env.insert("TOKEN".into(), "synthetic".into());
        assert!(validate_required_account(&context, "one").is_err());
        context.env.clear();
        context.auth.as_mut().unwrap().profile = Some("two".into());
        assert!(validate_required_account(&context, "one").is_err());
        context.auth.as_mut().unwrap().profile = Some("one".into());
        context.auth.as_mut().unwrap().credentials.clear();
        assert!(validate_required_account(&context, "one").is_err());
    }

    #[test]
    fn explicit_only_uses_retained_credentials_and_removes_implicit_fallback() {
        let (config, settings, mut context) = fixture();
        let route = AccountRoute::Only {
            account: AccountId {
                provider_id: "test.plugin".into(),
                profile: "two".into(),
            },
        };
        freeze(
            &config,
            &bcode_config::RuntimeAuthSubscriptions::default(),
            &settings,
            &route,
            Some("test.plugin"),
            &mut context,
            1,
        )
        .unwrap();
        assert_eq!(context.auth_profile.as_deref(), Some("two"));
        assert_eq!(context.auth_candidates.len(), 1);
        assert!(context.auth_pool.is_none());
        assert!(context.account_routing_frozen);
    }

    #[test]
    fn expiry_and_manual_pause_are_distinct() {
        assert_eq!(
            effective_pause(&AccountPauseState::Until { unix_seconds: 10 }, 10),
            AccountPauseState::Eligible
        );
        assert_eq!(
            effective_pause(&AccountPauseState::Manual, u64::MAX),
            AccountPauseState::Manual
        );
    }
    #[test]
    fn explicit_fallback_never_authorizes_foreign_provider() {
        let id = AccountId {
            provider_id: "other".into(),
            profile: "one".into(),
        };
        let route = AccountRoute::Only { account: id };
        assert!(validate_route(&route, Some("selected"), &[]).is_err());
        assert!(validate_route(&AccountRoute::FollowConfiguration, None, &[]).is_ok());
    }
    fn fixture() -> (
        bcode_config::BcodeConfig,
        AccountSettings,
        bcode_model::ProviderRequestContext,
    ) {
        let mut config = bcode_config::BcodeConfig::default();
        for profile in ["one", "two"] {
            config.auth.profiles.insert(
                profile.into(),
                bcode_config::AuthProfileConfig {
                    backend: "test_no_credentials".into(),
                    provider_id: Some("test".into()),
                    owner_plugin_id: Some("test.plugin".into()),
                    ..Default::default()
                },
            );
        }
        let candidates = ["one", "two"]
            .into_iter()
            .map(|profile| bcode_model::ProviderAuthCandidate {
                profile: Some(profile.into()),
                auth: bcode_model::ProviderAuthContext {
                    profile: Some(profile.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        let context = bcode_model::ProviderRequestContext {
            auth_profile: Some("one".into()),
            auth: Some(bcode_model::ProviderAuthContext {
                profile: Some("one".into()),
                ..Default::default()
            }),
            auth_candidates: candidates,
            ..Default::default()
        };
        (config, AccountSettings::default(), context)
    }

    #[test]
    fn pause_filters_all_pools_and_single_account_and_is_frozen() {
        let (config, mut settings, mut context) = fixture();
        settings
            .accounts
            .push(bcode_config::account_settings::AccountMetadata {
                account: AccountId {
                    provider_id: "test.plugin".into(),
                    profile: "one".into(),
                },
                label: None,
                pause: AccountPauseState::Manual,
            });
        freeze(
            &config,
            &bcode_config::RuntimeAuthSubscriptions::default(),
            &settings,
            &AccountRoute::FollowConfiguration,
            Some("test.plugin"),
            &mut context,
            5,
        )
        .unwrap();
        assert_eq!(context.auth_profile.as_deref(), Some("two"));
        assert_eq!(context.auth_candidates.len(), 1);
        assert!(context.account_routing_frozen);
        settings.accounts[0].pause = AccountPauseState::Eligible;
        // A change to user settings cannot expand the already-frozen request/retry snapshot.
        assert_eq!(context.auth_candidates[0].profile.as_deref(), Some("two"));
        let (_, _, mut direct) = fixture();
        direct.auth_candidates.clear();
        settings.accounts[0].pause = AccountPauseState::Manual;
        assert!(
            freeze(
                &config,
                &bcode_config::RuntimeAuthSubscriptions::default(),
                &settings,
                &AccountRoute::FollowConfiguration,
                Some("test.plugin"),
                &mut direct,
                5
            )
            .is_err()
        );
    }

    #[test]
    fn account_rows_are_unique_and_foreign_identity_cannot_alias_a_pause() {
        let (config, mut settings, _) = fixture();
        settings
            .accounts
            .push(bcode_config::account_settings::AccountMetadata {
                account: AccountId {
                    provider_id: "foreign.plugin".into(),
                    profile: "one".into(),
                },
                label: Some("foreign".into()),
                pause: AccountPauseState::Manual,
            });
        let rows = accounts(
            &config,
            &bcode_config::RuntimeAuthSubscriptions::default(),
            &settings,
            5,
        );
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|row| row.pause == AccountPauseState::Eligible)
        );
        assert!(
            rows.iter()
                .all(|row| row.readiness == AccountReadiness::Unknown)
        );
        let duplicate = AccountRoute::Prefer {
            account: rows[0].account.clone(),
            alternatives: vec![rows[0].account.clone()],
        };
        assert!(validate_route(&duplicate, Some("test.plugin"), &rows).is_err());
    }
}
