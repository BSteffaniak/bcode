//! Native registration application operations; storage and merge policy remain plugin-owned.

use super::ManagedHarnessError;
use bcode_harness_models::registrations_contract::client::{
    CommitEndpoint, CommitRequest, ResolveEndpoint, ResolveRequest, SnapshotEndpoint,
};
use bcode_harness_models::{RegistrationFailure, RegistrationResolution, RegistrationSnapshot};
use bcode_plugin::{PluginInvocationScope, PluginServiceConfigView};
use std::{collections::BTreeMap, sync::Arc};

const PLUGIN: &str = "bcode.harness";

/// Call one `harness-registrations/v1` operation on the generic harness plugin. A refusal by
/// the plugin's registration store is a conflict with the reviewed state.
async fn call<E, T>(
    view: &PluginServiceConfigView,
    request: &E::Request,
) -> Result<T, ManagedHarnessError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint<Response = Result<T, RegistrationFailure>>,
{
    let request = bcode_plugin_sdk::endpoint_request::<E>(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let response = view
        .invoke_service_with_authority_scoped(
            PLUGIN,
            request.interface_id,
            request.operation,
            request.payload,
            PluginInvocationScope::Global,
            None,
        )
        .await
        .map_err(|_| ManagedHarnessError::Unavailable)?;
    if response.error.is_some() {
        return Err(ManagedHarnessError::Conflict);
    }
    bcode_plugin_sdk::decode_endpoint_response::<E>(&response)
        .map_err(|_| ManagedHarnessError::Invalid)?
        .map_err(|RegistrationFailure::Unavailable| ManagedHarnessError::Conflict)
}

pub async fn resolution(
    view: &PluginServiceConfigView,
) -> Result<RegistrationResolution, ManagedHarnessError> {
    let configurations = view.configuration_values();
    call::<ResolveEndpoint, _>(
        view,
        &ResolveRequest {
            request: bcode_harness_models::RegistrationResolveRequest {
                adapter_configurations: configurations
                    .into_iter()
                    .filter(|(id, _)| id != PLUGIN)
                    .collect(),
            },
        },
    )
    .await
}

pub(super) async fn effective(
    view: PluginServiceConfigView,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    // Only a loaded harness plugin resolves native registrations. A disabled one may still
    // have configuration (an installed plugin's defaults), and its absence must not make
    // ordinary session creation fail.
    if !view.serves_plugin(PLUGIN) || !view.configuration_values().contains_key(PLUGIN) {
        return Ok(view);
    }
    let resolved = resolution(&view).await?;
    let admitted = view.configuration_values();
    // Resolution cannot enable plugins absent from the host-admitted runtime.
    let values: BTreeMap<_, _> = resolved
        .configurations
        .into_iter()
        .filter(|(id, _)| admitted.contains_key(id))
        .collect();
    view.with_configuration_values(values)
        .map_err(|_| ManagedHarnessError::Invalid)
}

pub async fn snapshot(
    view: &PluginServiceConfigView,
) -> Result<RegistrationSnapshot, ManagedHarnessError> {
    call::<SnapshotEndpoint, _>(view, &()).await
}

pub async fn commit(
    state: &Arc<crate::ServerState>,
    client: bcode_session_models::ClientId,
    query: bcode_plugin_sdk::managed_session::ManagedRegistrationCommitRequest,
) -> Result<RegistrationSnapshot, ManagedHarnessError> {
    let context = state
        .client_runtime_context(client)
        .await
        .ok_or(ManagedHarnessError::StaleOwner)?;
    let sources = context
        .config_launch
        .as_ref()
        .and_then(|launch| launch.recovery_sources.as_ref())
        .ok_or(ManagedHarnessError::Invalid)?;
    let supplied = context
        .effective_config_toml
        .as_deref()
        .ok_or(ManagedHarnessError::Invalid)?;
    let config = bcode_config::decode_effective_config(supplied)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let authority = state
        .startup_config_authority
        .as_ref()
        .ok_or(ManagedHarnessError::Invalid)?;
    authority
        .verify_workspace(&config, sources)
        .map_err(super::configuration_views::source_mismatch)?;
    let view = super::configuration_views::declarative_for_client(state, client).await?;
    let native =
        super::transport::HarnessPluginTransport::with_view(Arc::clone(state), view.clone())
            .prepare_candidate(&query.prepare)
            .await?;
    native
        .validate_for(&query.prepare, &query.prepare.candidate.plugin_id)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let bcode_harness_models::HarnessPrepareCandidateResponseKind::Prepared { response: prepared } =
        native.kind
    else {
        return Err(ManagedHarnessError::Unavailable);
    };
    if prepared.instance != query.expected_registration.instance
        || prepared.adapter_settings != query.expected_registration.adapter_settings
    {
        return Err(ManagedHarnessError::Conflict);
    }
    let previous = view.configuration_values();
    drop(view);
    // Re-check the authenticated source immediately before commit. Neither UI payload nor
    // preparation grants authority to substitute a different configuration or installation.
    authority
        .verify_workspace(&config, sources)
        .map_err(super::configuration_views::source_mismatch)?;
    let current = super::configuration_views::declarative_for_client(state, client).await?;
    if current.configuration_values() != previous {
        return Err(ManagedHarnessError::Conflict);
    }
    let result = call::<CommitEndpoint, _>(
        &current,
        &CommitRequest {
            request: bcode_harness_models::RegistrationCommit {
                expected_revision: query.expected_revision,
                registration: query.expected_registration,
            },
        },
    )
    .await;
    drop(current);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn configuration_of_a_harness_plugin_that_is_not_loaded_needs_no_resolution() {
        let state = crate::tests::test_server_state(crate::SessionManager::default());
        let mut configs = state.plugins.configs().clone();
        configs.insert(
            PLUGIN.to_owned(),
            bcode_plugin::ResolvedPluginConfig::default(),
        );
        let view = state.plugins.service_config_view(configs);
        assert!(!view.serves_plugin(PLUGIN));
        let effective = effective(view.clone())
            .await
            .expect("no resolution is needed");
        assert!(effective.same_config_view(&view));
        drop((effective, view, state));
    }
}
