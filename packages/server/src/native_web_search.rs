//! Web searches by the provider of a session's selected model, for the session's tools
//! (`model-host/v1` `native-web-search`).
//!
//! The host picks the provider and its account from the session's selection. The provider must
//! offer the operation to tools in its manifest (`invocation_operations`).

use super::{
    ServerState, SessionId, SessionModelSelection, TurnCancelState,
    active_plugin_scope_for_tool_call, invoke_model_provider_scoped, session_model_selection,
};
use bcode_model::contract::{self, client::NativeWebSearchEndpoint as ProviderSearch};
use bcode_model::host_operation::contract::client;
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use std::collections::{BTreeMap, BTreeSet};

/// Longest list of operations a provider may offer to tools.
const MAX_OFFERED_OPERATIONS: usize = 32;
const MAX_OPERATION_BYTES: usize = 128;

/// Answer `call` of the tool call `tool_call_id`, until `cancel_state` is cancelled.
pub async fn answer(
    state: &ServerState,
    session_id: SessionId,
    tool_call_id: &str,
    cancel_state: &TurnCancelState,
    call: &NestedCall,
) -> ServiceOutcome {
    if cancel_state.is_cancelled() {
        return ServiceOutcome::Cancelled;
    }
    let Some(client::NativeWebSearchRequest { request }) =
        call.read::<client::NativeWebSearchEndpoint>()
    else {
        return ServiceOutcome::failed("invalid_request", "invalid web search request");
    };
    let selection = session_model_selection(state, session_id).await;
    let Some(provider) = offering_provider(state, &selection) else {
        return ServiceOutcome::Unsupported;
    };
    let search = bcode_model::NativeWebSearchRequest {
        query: request.query,
        max_results: request.max_results,
        site: request.site,
        freshness: request.freshness,
        region: request.region,
        safe_search: request.safe_search,
        provider_context: selection.provider_context,
        metadata: BTreeMap::new(),
    };
    let scope = active_plugin_scope_for_tool_call(state, session_id, tool_call_id).await;
    let searched = invoke_model_provider_scoped::<ProviderSearch>(
        state,
        Some(provider),
        contract::client::NativeWebSearchRequest { request: search },
        scope,
    );
    let searched = tokio::select! {
        biased;
        () = cancel_state.cancelled() => return ServiceOutcome::Cancelled,
        searched = searched => searched,
    };
    if cancel_state.is_cancelled() {
        return ServiceOutcome::Cancelled;
    }
    match searched {
        Ok(found) => ServiceOutcome::answer::<client::NativeWebSearchEndpoint>(&found),
        Err(message) => ServiceOutcome::failed("service_failed", message),
    }
}

/// The provider `selection` names, or else the only one there is, when it offers its web
/// search to tools.
fn offering_provider(state: &ServerState, selection: &SessionModelSelection) -> Option<String> {
    let registry = state.plugins.registry();
    let provider = match &selection.provider_plugin_id {
        Some(provider) => provider.as_str(),
        None => registry
            .service_registry()
            .unique_provider(contract::INTERFACE_ID_STR)
            .ok()?,
    };
    let offered = &registry
        .manifests()
        .get(provider)?
        .services
        .iter()
        .find(|service| service.interface_id == contract::INTERFACE_ID_STR)?
        .invocation_operations;
    // A list that is not well formed offers nothing.
    let well_formed = offered.len() <= MAX_OFFERED_OPERATIONS
        && offered
            .iter()
            .all(|operation| !operation.is_empty() && operation.len() <= MAX_OPERATION_BYTES)
        && offered.iter().collect::<BTreeSet<_>>().len() == offered.len();
    let search = contract::OP_NATIVE_WEB_SEARCH;
    (well_formed && offered.iter().any(|operation| operation == search.as_str()))
        .then(|| provider.to_owned())
}
