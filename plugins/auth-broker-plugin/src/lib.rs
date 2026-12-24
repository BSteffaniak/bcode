#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Single-owner broker: a credential relay for the owner's machines, and a model gateway for
//! admitted GitHub workflows. The host keeps custody of every credential; the relay holds the
//! ones the owner granted it only in memory, and never gives them to a machine.
mod config;
mod github;
mod grants;
mod http;
mod leases;
pub mod machines;
mod oidc;
pub mod relay;
pub mod shared_access;
pub mod usage;

use bcode_plugin_sdk::prelude::*;

/// The auth-broker contract generated from `bpdl/auth-broker.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/auth_broker.rs"));
}

/// Interface identity, operations and endpoints of `auth-broker/v1`.
pub use bpdl::auth_broker as contract;
pub use bpdl::auth_broker::{ServeRequest, TrustedWorkflow};

type ServeEndpoint = contract::client::ServeEndpoint;

/// Long-lived broker service plugin.
#[derive(Default)]
pub struct AuthBrokerPlugin;

impl RustPlugin for AuthBrokerPlugin {
    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        let config =
            match bcode_plugin_sdk::decode_endpoint_request::<ServeEndpoint>(&context.request) {
                Ok(call) => call.request,
                Err(response) => return response,
            };
        if let Err(message) = config.validate() {
            return ServiceResponse::error("invalid_request", message);
        }
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return ServiceResponse::error("runtime_unavailable", "broker runtime unavailable");
        };
        match runtime.block_on(http::serve(config, context.bridge, context.cancellation)) {
            Ok(()) => bcode_plugin_sdk::endpoint_response::<ServeEndpoint>(&()),
            Err(message) => ServiceResponse::error("broker_failed", message),
        }
    }
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
bcode_plugin_sdk::define_plugin!(
    serial AuthBrokerPlugin, include_str!("../bcode-plugin.toml"),
    registrations = bcode_plugin_sdk::definition::ProductRegistrations::default()
        .with_service_contract(bcode_plugin_sdk::definition::ProductServiceContract::new(
            contract::INTERFACE_ID,
            contract::SERVICE_CONTRACT,
            bpdl::SERVICE_PACKAGES,
        )),
);
