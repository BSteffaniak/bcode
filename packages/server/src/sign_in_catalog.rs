//! Asks a harness plugin which sign-ins an instance has, for [`crate::sign_ins`].

use crate::harness::{HarnessOwner, ManagedHarnessError};
use crate::sign_ins::{Catalog, Wants};
use bcode_harness_models::{
    HarnessInstance, HarnessKeptCredential, HarnessKeptSignIn, HarnessSignInsRequest, OWN_SIGN_IN,
    sign_ins_contract as contract,
};
use bcode_session_models::SessionId;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// How long the plugin may take to list its sign-ins, which needs no network.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the plugin of `instance` can change the sign-in between two turns.
pub fn changes_sign_ins(state: &crate::ServerState, instance: &HarnessInstance) -> bool {
    state
        .plugins
        .service_summaries()
        .iter()
        .any(|(plugin, service)| {
            *plugin == instance.plugin_id && service.interface_id == contract::INTERFACE_ID_STR
        })
}

/// What Bcode keeps for the plugin of `instance`, apart from what the instance itself is bound to:
/// where, and by which method it was added.
fn kept(
    state: &crate::ServerState,
    config: &bcode_config::BcodeConfig,
    runtime: &bcode_config::RuntimeAuthSubscriptions,
    instance: &HarnessInstance,
) -> BTreeMap<String, HarnessKeptCredential> {
    let provider = &instance.auth.provider_id;
    let Some(registered) = (state.plugins.auth_provider(provider))
        .filter(|registered| registered.plugin_id == instance.plugin_id)
    else {
        return BTreeMap::new();
    };
    let added = (runtime.profiles.keys()).filter(|_| config.active_context.is_none());
    (config.auth.profiles.keys().chain(added))
        .filter(|name| **name != OWN_SIGN_IN)
        .filter_map(|name| {
            let resolved = bcode_provider_auth::resolve_auth_provider_profile(
                config,
                provider,
                &instance.plugin_id,
                Some(name),
                runtime,
            )
            .ok()?;
            let profile = &resolved.profile;
            if profile.provider_id.as_deref() != Some(provider) {
                return None;
            }
            let method = (profile.scheme.clone()).filter(|scheme| {
                (registered.contribution.methods.iter()).any(|method| method.method_id() == scheme)
            })?;
            let credential_namespace = bcode_provider_auth::exact_vault_namespace(name, profile)?;
            let is_its_own = instance.auth.custody
                == bcode_harness_models::HarnessAuthCustody::VaultManaged
                && instance.auth.credential_namespace == credential_namespace;
            (!is_its_own).then(|| {
                let kept = HarnessKeptCredential {
                    method,
                    credential_namespace,
                };
                (name.clone(), kept)
            })
        })
        .collect()
}

/// The sign-ins of `instance`, for `session` where its settings count. `None` when its plugin cannot
/// change them, or decides itself.
///
/// # Errors
/// Fails when the plugin does not answer as agreed.
pub async fn catalog(
    state: &Arc<crate::ServerState>,
    view: &bcode_plugin::PluginServiceConfigView,
    session: Option<SessionId>,
    instance: &HarnessInstance,
) -> Result<Option<Catalog>, ManagedHarnessError> {
    if !changes_sign_ins(state, instance) {
        return Ok(None);
    }
    let config = match session {
        Some(session) => state.session_config(session).await,
        None => state.startup_config.clone(),
    };
    let runtime = bcode_config::load_runtime_auth_subscriptions();
    let mut kept = kept(state, &config, &runtime, instance);
    let request = HarnessSignInsRequest {
        instance: instance.clone(),
        kept: (kept.iter())
            .map(|(name, kept)| HarnessKeptSignIn {
                name: name.clone(),
                method: kept.method.clone(),
            })
            .collect(),
    };
    let payload = bcode_harness_models::encode_list_sign_ins_request(&request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let response = tokio::time::timeout(
        LIST_TIMEOUT,
        view.invoke_service_with_authority_scoped(
            &instance.plugin_id,
            contract::INTERFACE_ID_STR,
            contract::OP_LIST.as_str(),
            payload,
            bcode_plugin::PluginInvocationScope::Global,
            None,
        ),
    )
    .await
    .map_err(|_| ManagedHarnessError::Deadline)?
    .map_err(|_| ManagedHarnessError::Unavailable)?;
    if response.error.is_some() {
        return Err(ManagedHarnessError::Unavailable);
    }
    let sign_ins: Vec<bcode_harness_models::HarnessSignIn> =
        bcode_harness_models::decode_response_frame(&response.payload)
            .map_err(|_| ManagedHarnessError::Invalid)?;
    bcode_harness_models::validate_sign_ins(&sign_ins).map_err(|_| ManagedHarnessError::Invalid)?;
    // The plugin decides for this instance itself.
    if sign_ins.is_empty() {
        return Ok(None);
    }
    kept.retain(|name, _| sign_ins.iter().any(|item| item.name == *name));
    let catalog = Catalog {
        instance: instance.clone(),
        sign_ins,
        kept,
        added: runtime.added,
        config: config.harness.sign_ins,
    };
    Ok(Some(catalog))
}

/// [`catalog`] under the configuration with which the daemon started.
///
/// # Errors
/// As [`catalog`].
pub async fn of_instance(
    state: &Arc<crate::ServerState>,
    session: Option<SessionId>,
    instance: &HarnessInstance,
) -> Result<Option<Catalog>, ManagedHarnessError> {
    let view = crate::harness::configuration_views::baseline(state)?;
    catalog(state, &view, session, instance).await
}

/// Whether the next native process of `session` signs in with what the harness has itself.
///
/// # Errors
/// As [`catalog`].
pub async fn uses_own(
    state: &Arc<crate::ServerState>,
    view: &bcode_plugin::PluginServiceConfigView,
    session: SessionId,
    instance: &HarnessInstance,
) -> Result<bool, ManagedHarnessError> {
    let Some(catalog) = catalog(state, view, Some(session), instance).await? else {
        return Ok(true);
    };
    let now = crate::current_unix_millis();
    let (_, _, next) = (state.usage_limits.sign_ins).shown(Some(session), &catalog, now);
    Ok(next.is_none_or(|next| next.name == OWN_SIGN_IN))
}

/// The sign-ins of the agent of `session`.
async fn of_session(state: &Arc<crate::ServerState>, session: SessionId) -> Option<Catalog> {
    let canonical = state
        .sessions
        .session_external_harness_state(session)
        .await
        .ok()??;
    of_instance(state, Some(session), &canonical.instance)
        .await
        .inspect_err(|error| {
            tracing::warn!(%session, %error, "the sign-ins of a session are not known");
        })
        .ok()?
}

/// Whether `session`, which waits for a limit, can go on now with another sign-in: whose limits that
/// one shares.
pub async fn free_for(
    state: &Arc<crate::ServerState>,
    session: SessionId,
    now: u64,
) -> Option<String> {
    let catalog = of_session(state, session).await?;
    state.usage_limits.sign_ins.free_for(session, &catalog, now)
}

/// Whether the agent of `owner` has to change its sign-in before the next message.
pub async fn wants(state: &Arc<crate::ServerState>, owner: &HarnessOwner, now: u64) -> Wants {
    let catalog = of_session(state, owner.session_id).await;
    (state.usage_limits.sign_ins).wants(owner.session_id, owner.generation, catalog.as_ref(), now)
}
