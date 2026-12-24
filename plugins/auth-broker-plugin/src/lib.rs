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

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::ServiceEventEmitter;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::time::Duration;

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

const PLUGIN_ID: &str = "bcode.auth-broker";

/// Long-lived broker service plugin.
#[derive(Default)]
pub struct AuthBrokerPlugin {
    /// The broker serves here: its listener, connections and host calls end with the plugin.
    runtime: RetainedRuntime,
}

impl Plugin for AuthBrokerPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::AuthBroker>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl contract::v1::AuthBroker for AuthBrokerPlugin {
    async fn serve(&self, cx: &Call, config: ServeRequest) -> author::Result<()> {
        config
            .validate()
            .map_err(|message| author::Error::service("invalid_request", message))?;
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            contract::INTERFACE_ID_STR,
            contract::OP_SERVE.as_str(),
            ServiceEventEmitter::default(),
        )?;
        let unavailable =
            |_| author::Error::service("runtime_unavailable", "broker runtime unavailable");
        self.runtime
            .get()
            .map_err(unavailable)?
            .execute(http::serve(config, context.bridge, context.cancellation))
            .await
            .map_err(unavailable)?
            .map_err(|message| author::Error::service("broker_failed", message))
    }
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
bcode_plugin_sdk::declared_plugin!(
    AuthBrokerPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)],
);

#[cfg(test)]
mod tests {
    use super::*;
    use contract::v1::AuthBroker as _;

    #[tokio::test]
    async fn an_invalid_configuration_is_refused_before_anything_is_served() {
        let request = ServeRequest {
            invocation_id: "serve".into(),
            bind: "0.0.0.0:0".into(),
            trusted_tls_ingress: false,
            audience: "audience".into(),
            allow: Vec::new(),
            max_leases: 1,
            lease_seconds: 60,
            relay: None,
        };
        let broker = AuthBrokerPlugin::default();
        let refused = broker.serve(&Call::detached(), request).await.unwrap_err();
        assert_eq!(refused.service_code(), Some("invalid_request"));
    }
}
