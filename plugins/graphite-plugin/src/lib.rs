#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Graphite stack discovery as a Bcode plugin: serves `bcode_code_review_graphite`'s contributor
//! as `review-discovery/v1` for agents and other plugins. The review itself links that crate
//! and calls it in-process.

use bcode_code_review_graphite::GraphiteDiscovery;
use bcode_code_review_models::review_discovery_contract as contract;
use bcode_code_review_provider::serve_discovery;
use bcode_plugin_sdk::prelude::*;

/// Graphite discovery plugin.
#[derive(Default)]
pub struct GraphitePlugin;

impl RustPlugin for GraphitePlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        invoke(&context.request)
    }
}

/// Handle one `review-discovery/v1` operation.
#[must_use]
pub fn invoke(request: &ServiceRequest) -> ServiceResponse {
    if request.interface_id != contract::INTERFACE_ID.as_str() {
        return ServiceResponse::error(
            "unsupported_interface",
            "unsupported Graphite service interface",
        );
    }
    match serve_discovery(&GraphiteDiscovery, &request.operation, &request.payload) {
        Ok(payload) => ServiceResponse::ok(payload),
        Err(error) => ServiceResponse::error(error.code, error.message),
    }
}

/// Component capabilities retained by the same shared plugin instance. Discovery is a
/// backend service only; the plugin contributes no frontend or CLI registrations.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations::default().with_service_contract(
        bcode_plugin_sdk::definition::ProductServiceContract::new(
            contract::INTERFACE_ID,
            contract::SERVICE_CONTRACT,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES,
        ),
    )
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
bcode_plugin_sdk::define_plugin!(
    serial GraphitePlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

#[cfg(test)]
mod tests {
    use super::*;
    use contract::client::ManifestEndpoint;

    #[test]
    fn the_plugin_serves_the_contributor_on_its_interface_only() {
        let request = |interface: &str| {
            let mut request = bcode_plugin_sdk::endpoint_request::<ManifestEndpoint>(&()).unwrap();
            interface.clone_into(&mut request.interface_id);
            request
        };
        let response = invoke(&request(contract::INTERFACE_ID.as_str()));
        assert!(response.error.is_none(), "{:?}", response.error);
        let manifest =
            bcode_plugin_sdk::decode_endpoint_response::<ManifestEndpoint>(&response).unwrap();
        assert_eq!(
            manifest.id,
            bcode_code_review_graphite::GRAPHITE_DISCOVERY_ID
        );
        let other = invoke(&request("bcode.other/v1"));
        assert_eq!(other.error.unwrap().code, "unsupported_interface");
    }
}
