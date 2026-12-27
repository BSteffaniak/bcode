//! Composer search; errors remain path-free and ordinary input survives.

use bcode_plugin_sdk::composer::contract::v1::Composer;
use bcode_plugin_sdk::composer::{
    ComposerSearchRequest, ComposerSnapshot, ComposerSnapshotState, contract,
};
use bcode_plugin_sdk::prelude::*;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

/// Disableable path-reference service plugin.
#[derive(Debug, Default)]
pub struct FileReferencesPlugin;

impl Plugin for FileReferencesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Composer>();
    }
}

impl Composer for FileReferencesPlugin {
    async fn search(
        &self,
        cx: &Call,
        request: contract::ComposerSearchRequest,
    ) -> author::Result<contract::ComposerSnapshot> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            crate::PLUGIN_ID,
            contract::INTERFACE_ID_STR,
            contract::OP_SEARCH.as_str(),
            ServiceEventEmitter::default(),
        )?;
        search(&context, &request.into()).await.map(Into::into)
    }
}

/// Answer one search; a failed search is an error snapshot the composer shows.
async fn search(
    context: &NativeServiceContext,
    request: &ComposerSearchRequest,
) -> author::Result<ComposerSnapshot> {
    if !request.contribution_id.is_empty() && request.contribution_id != crate::CONTRIBUTION_ID {
        return Err(author::Error::service(
            "unsupported_contribution",
            "unsupported composer contribution",
        ));
    }
    if request.validate().is_err() {
        return Err(author::Error::service(
            "invalid_request",
            "invalid composer request",
        ));
    }
    Ok(crate::search::search(context, request)
        .await
        .unwrap_or_else(|code| ComposerSnapshot {
            request_id: request.request_id.clone(),
            document_id: request.document.document_id.clone(),
            revision: request.document.revision,
            state: ComposerSnapshotState::Error { code: code.into() },
            candidates: Vec::new(),
            interaction_state: request.interaction_state.clone(),
            presentation: None,
            incomplete: false,
        }))
}
