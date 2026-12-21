#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Graphite stack discovery as a Bcode plugin: serves `bcode_code_review_graphite`'s contributor
//! as `review-discovery/v1` for agents and other plugins. The review itself links that crate
//! and calls it in-process.

use bcode_code_review_graphite::GraphiteDiscovery;
use bcode_code_review_models::review_discovery_contract as contract;
use bcode_code_review_models::{
    ReviewDiscoveryManifest, ReviewDiscoveryRequest, ReviewDiscoveryResponse,
};
use bcode_code_review_provider::DiscoveryContributor;
use bmux_plugin_sdk::author::{Call, Declarations, Error, Plugin, Result};

/// Graphite discovery plugin. Discovery is a backend service only; the plugin contributes
/// no frontend or CLI registrations.
#[derive(Default)]
pub struct GraphitePlugin;

impl Plugin for GraphitePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::ReviewDiscovery>();
    }
}

impl contract::v1::ReviewDiscovery for GraphitePlugin {
    fn manifest(&self, _cx: &Call) -> impl Future<Output = Result<ReviewDiscoveryManifest>> + Send {
        std::future::ready(Ok(GraphiteDiscovery.manifest()))
    }

    fn discover(
        &self,
        _cx: &Call,
        request: ReviewDiscoveryRequest,
    ) -> impl Future<Output = Result<ReviewDiscoveryResponse>> + Send {
        // Callers treat a contributor's failure as a warning; its message is what they show.
        std::future::ready(
            GraphiteDiscovery
                .discover(&request)
                .map_err(|error| Error::failed(error.message)),
        )
    }
}

bcode_plugin_sdk::declared_plugin!(
    GraphitePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        contract::SERVICE_DESCRIPTOR,
        bcode_code_review_models::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests {
    use super::*;
    use contract::v1::ReviewDiscovery as _;

    #[test]
    fn the_declaration_is_valid() {
        let definition = plugin_definition();
        assert_eq!(definition.metadata.plugin_id, "bcode.graphite");
        assert!(!bcode_plugin_sdk::definition::declares_product_adapter(
            &definition.metadata
        ));
    }

    #[test]
    fn the_plugin_serves_the_contributor() {
        let manifest =
            futures::executor::block_on(GraphitePlugin.manifest(&Call::detached())).unwrap();
        assert_eq!(
            manifest.id,
            bcode_code_review_graphite::GRAPHITE_DISCOVERY_ID
        );
    }
}
