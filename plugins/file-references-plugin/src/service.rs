//! Composer service routing; errors remain path-free and ordinary input survives.

use bcode_plugin_sdk::composer::{
    ComposerSnapshot, ComposerSnapshotState, composer_search_response, contract,
    decode_composer_search,
};
use bcode_plugin_sdk::prelude::*;

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

/// Disableable path-reference service plugin.
#[derive(Debug, Default)]
pub struct FileReferencesPlugin;

impl RustPlugin for FileReferencesPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        crate::product_registrations()
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id != contract::INTERFACE_ID_STR
            || context.request.operation != contract::OP_SEARCH.as_str()
        {
            return ServiceResponse::error(
                "unsupported_service",
                "unsupported file-reference service",
            );
        }
        let Some(request) = decode_composer_search(&context.request.payload) else {
            return ServiceResponse::error("invalid_request", "invalid composer request");
        };
        if !request.contribution_id.is_empty() && request.contribution_id != crate::CONTRIBUTION_ID
        {
            return ServiceResponse::error(
                "unsupported_contribution",
                "unsupported composer contribution",
            );
        }
        if request.validate().is_err() {
            return ServiceResponse::error("invalid_request", "invalid composer request");
        }
        let snapshot =
            crate::search::search(&context, &request).unwrap_or_else(|code| ComposerSnapshot {
                request_id: request.request_id.clone(),
                document_id: request.document.document_id.clone(),
                revision: request.document.revision,
                state: ComposerSnapshotState::Error { code: code.into() },
                candidates: Vec::new(),
                interaction_state: request.interaction_state.clone(),
                presentation: None,
                incomplete: false,
            });
        composer_search_response(snapshot)
    }
}
