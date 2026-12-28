//! What a model provider's turn may ask of the host: custody of its own credentials.
//!
//! A provider stores the credentials it renewed during a turn, through `provider-auth/v1`. Its
//! host knows which plugin the turn runs in, so a provider reaches only the sign-ins it owns.

use std::sync::Arc;

use bcode_plugin::{PluginInvocationAuthority, PluginRuntimeHost};
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceOutcome};
use bcode_provider_auth::operations::AuthCredentialCustody;
use bcode_provider_auth_models::host_contract::client::{
    InspectSecurityEndpoint, InspectSecurityRequest,
};
use tokio::runtime::Handle;

use super::judgement::JudgementInvalidationHandle;
use super::nested_services::{self, Caller, Service};

/// The host of one provider turn.
struct ProviderTurnHost {
    turn: Arc<Turn>,
    runtime: Handle,
}

struct Turn {
    plugins: PluginRuntimeHost,
    config: bcode_config::BcodeConfig,
    invalidation: JudgementInvalidationHandle,
    caller_plugin_id: String,
    custody: Option<Arc<dyn AuthCredentialCustody>>,
}

/// The authority of a turn that `caller_plugin_id` serves. Call it on the host's runtime.
pub fn authority(
    plugins: PluginRuntimeHost,
    config: bcode_config::BcodeConfig,
    invalidation: JudgementInvalidationHandle,
    caller_plugin_id: &str,
    custody: Option<Arc<dyn AuthCredentialCustody>>,
) -> PluginInvocationAuthority {
    let turn = Turn {
        plugins,
        config,
        invalidation,
        caller_plugin_id: caller_plugin_id.to_owned(),
        custody,
    };
    nested_services::typed_only(Arc::new(ProviderTurnHost {
        turn: Arc::new(turn),
        runtime: Handle::current(),
    }))
    .with_refresh_settlement()
}

impl InvocationHost for ProviderTurnHost {
    /// Custody reads and writes files and system key stores, so it works on the blocking pool.
    /// It is completed also when the turn no longer waits: a rotated credential that is not
    /// stored loses the sign-in.
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        if Caller::ProviderTurn.admit(&call) != Some(Service::ProviderAuth) {
            return Box::pin(std::future::ready(ServiceOutcome::Unsupported));
        }
        let turn = Arc::clone(&self.turn);
        let work = self.runtime.spawn_blocking(move || {
            turn.invalidation.invalidate();
            resolve(
                &turn.plugins,
                &turn.config,
                &turn.caller_plugin_id,
                &call,
                turn.custody.as_deref(),
            )
        });
        Box::pin(async move {
            work.await.unwrap_or_else(|_| {
                ServiceOutcome::failed(
                    "host_task_failed",
                    "the host task ended without an answer; effects may be unresolved",
                )
            })
        })
    }
}

/// Answer `call` of the plugin `caller_plugin_id`, whose registered providers alone it may name.
fn resolve(
    plugins: &PluginRuntimeHost,
    config: &bcode_config::BcodeConfig,
    caller_plugin_id: &str,
    call: &NestedCall,
    custody: Option<&dyn AuthCredentialCustody>,
) -> ServiceOutcome {
    let runtime = if custody.is_some() {
        match bcode_config::try_load_runtime_auth_subscriptions() {
            Ok(runtime) => runtime,
            Err(_) => {
                return ServiceOutcome::failed(
                    "auth_profile_unavailable",
                    "authentication metadata is unavailable",
                );
            }
        }
    } else {
        bcode_config::load_runtime_auth_subscriptions()
    };
    let registered_provider = |provider_id: &str| {
        plugins.auth_provider(provider_id).map(|registered| {
            bcode_provider_auth::operations::RegisteredAuthProviderOwner {
                plugin_id: &registered.plugin_id,
                methods: &registered.contribution.methods,
            }
        })
    };
    if !call.names::<InspectSecurityEndpoint>() {
        return bcode_provider_auth::operations::resolve_credential_update_service_request_with_custody(
            config,
            &runtime,
            caller_plugin_id,
            registered_provider,
            call,
            custody,
        );
    }
    let Some(InspectSecurityRequest {
        request: inspection,
    }) = call.read::<InspectSecurityEndpoint>()
    else {
        return ServiceOutcome::failed(
            "invalid_request",
            "invalid provider-auth security inspection request",
        );
    };
    let Some(provider) = registered_provider(&inspection.provider_id) else {
        return ServiceOutcome::failed(
            "unknown_provider",
            "authentication provider is not registered",
        );
    };
    if provider.plugin_id != caller_plugin_id {
        return ServiceOutcome::failed(
            "auth_owner_mismatch",
            "authentication provider is owned by another plugin",
        );
    }
    let resolved = match bcode_provider_auth::resolve_auth_provider_profile(
        config,
        &inspection.provider_id,
        caller_plugin_id,
        Some(&inspection.profile),
        &runtime,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            return ServiceOutcome::failed("auth_profile_unavailable", error.to_string());
        }
    };
    match bcode_provider_auth::operations::inspect_security(
        caller_plugin_id,
        &resolved,
        &inspection,
    ) {
        Ok(response) => ServiceOutcome::answer::<InspectSecurityEndpoint>(&response),
        Err(error) => ServiceOutcome::failed("auth_security_inspection_failed", error.to_string()),
    }
}

#[cfg(test)]
#[path = "provider_turn_host_tests.rs"]
mod tests;
