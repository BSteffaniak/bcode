//! Composer search; errors remain path-free and ordinary input survives.

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::composer::contract::v1::Composer;
use bcode_plugin_sdk::composer::{
    ComposerSearchRequest, ComposerSnapshot, ComposerSnapshotState, contract,
};
use bcode_plugin_sdk::prelude::*;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::time::Duration;

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

/// Disableable path-reference service plugin.
#[derive(Debug, Default)]
pub struct FileReferencesPlugin {
    /// Searches wait here for the host's filesystem service, not on the host's executor.
    runtime: RetainedRuntime,
}

impl Plugin for FileReferencesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Composer>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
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
        self.runtime
            .run_blocking(move || search(&context, &request.into()))
            .await
            .map_err(|_| {
                author::Error::service("unavailable", "file-reference search unavailable")
            })?
            .map(Into::into)
    }
}

/// Answer one search; a failed search is an error snapshot the composer shows.
fn search(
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
    Ok(
        crate::search::search(context, request).unwrap_or_else(|code| ComposerSnapshot {
            request_id: request.request_id.clone(),
            document_id: request.document.document_id.clone(),
            revision: request.document.revision,
            state: ComposerSnapshotState::Error { code: code.into() },
            candidates: Vec::new(),
            interaction_state: request.interaction_state.clone(),
            presentation: None,
            incomplete: false,
        }),
    )
}
