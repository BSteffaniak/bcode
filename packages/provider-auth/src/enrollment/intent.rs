//! Shared enrollment intent; presentation never decides whether metadata may change.

use super::{
    EnrollmentDestination, EnrollmentError, EnrollmentPlan, PoolEnrollment, pooling::Publication,
};
use bcode_config::{BcodeConfig, RuntimeAuthSubscriptions};
use bcode_provider_auth_models::{AuthPoolCompatibility, AuthProviderContribution};

/// Explicit enrollment intent selected before provider side effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollmentIntent {
    /// Create only the named runtime profile. Never establish a default or join a pool.
    AddNamed,
    /// Renew only the explicitly named account, without changing metadata or policy.
    Reconnect,
    /// Legacy login: allow the shared resolver to select an existing account.
    Reauthenticate,
    /// Legacy enrollment with binding and membership policy.
    Enroll(PoolEnrollment),
}

/// Plan an enrollment intent using the same validation as ordinary enrollment.
///
/// `registration` is the owning plugin ID followed by the method ID.
///
/// Use `AddNamed` or `Reconnect` with an explicit destination profile for account management.
/// After custody, use `super::complete` (not the legacy single-profile publisher).
///
/// # Errors
/// Rejects missing or conflicting identities, unsafe names and incompatible destinations.
/// Legacy enrollment additionally validates requested pool changes before provider effects.
pub fn plan_intent(
    config: &BcodeConfig,
    runtime: &RuntimeAuthSubscriptions,
    provider: &AuthProviderContribution,
    registration: (&str, &str),
    destination: EnrollmentDestination,
    intent: EnrollmentIntent,
    compatibility: Option<&AuthPoolCompatibility>,
) -> Result<EnrollmentPlan, EnrollmentError> {
    let (owner, method) = registration;
    let profile = destination.profile.as_deref();
    if matches!(
        intent,
        EnrollmentIntent::AddNamed | EnrollmentIntent::Reconnect
    ) && profile.is_none_or(|name| {
        name.is_empty()
            || name.len() > 256
            || name.trim() != name
            || name.contains(char::is_control)
    }) {
        return Err(EnrollmentError::ExplicitAccountRequired);
    }
    if matches!(
        intent,
        EnrollmentIntent::AddNamed | EnrollmentIntent::Reconnect
    ) && destination
        .vault
        .as_ref()
        .is_some_and(|path| path.to_str().is_none())
    {
        return Err(EnrollmentError::DestinationConflict);
    }
    let (publication, existing) = match intent {
        EnrollmentIntent::Enroll(pooling) => {
            return super::plan(
                config,
                runtime,
                provider,
                owner,
                method,
                destination,
                pooling,
                compatibility,
            );
        }
        EnrollmentIntent::AddNamed => {
            let name = profile.ok_or(EnrollmentError::ExplicitAccountRequired)?;
            validate_new_name(config, runtime, &provider.provider_id, name)?;
            (Publication::ProfileOnly, None)
        }
        EnrollmentIntent::Reconnect | EnrollmentIntent::Reauthenticate => {
            let existing = crate::resolve_auth_provider_profile(
                config,
                &provider.provider_id,
                owner,
                profile,
                runtime,
            )?;
            (
                if intent == EnrollmentIntent::Reconnect {
                    Publication::Reconnect
                } else {
                    Publication::None
                },
                Some(existing),
            )
        }
    };
    let mut plan = super::plan(
        config,
        runtime,
        provider,
        owner,
        method,
        destination,
        PoolEnrollment::Standalone,
        if publication == Publication::None {
            compatibility
        } else {
            None
        },
    )?;
    if matches!(
        intent,
        EnrollmentIntent::AddNamed | EnrollmentIntent::Reconnect
    ) {
        plan.validate_named(config, provider, existing.as_ref())?;
        plan.named_method = provider
            .methods
            .iter()
            .find(|entry| entry.method_id() == method)
            .cloned();
    }
    plan.publication = publication;
    Ok(plan)
}

// A dangling reference would silently start routing to the new account even if
// the registry writer left every binding and membership byte untouched.
pub(super) fn validate_new_name(
    config: &BcodeConfig,
    runtime: &RuntimeAuthSubscriptions,
    provider: &str,
    name: &str,
) -> Result<(), EnrollmentError> {
    if config.active_context.is_some() {
        return Err(EnrollmentError::ContextProfileRequired);
    }
    if name == provider
        || name.starts_with("ctx-")
        || name.is_empty()
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || config.auth.profiles.contains_key(name)
        || runtime.profiles.contains_key(name)
        || config
            .auth
            .bindings
            .values()
            .any(|b| b.profile.as_deref() == Some(name))
        || runtime.bindings.values().any(|b| b.profile == name)
        || config.model.auth_profile.as_deref() == Some(name)
        || config
            .model
            .profiles
            .values()
            .any(|p| p.auth_profile.as_deref() == Some(name))
        || config.auth.pools.values().any(|p| {
            p.preferred_profile.as_deref() == Some(name)
                || p.profiles.iter().any(|member| member == name)
        })
        || runtime.pools.values().any(|p| {
            p.preferred_profile.as_deref() == Some(name)
                || p.profiles.iter().any(|member| member.auth_profile == name)
        })
    {
        return Err(EnrollmentError::InvalidAccountName);
    }
    Ok(())
}
