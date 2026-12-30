#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! The user's auth broker, wherever they want it to run.
//!
//! `bcode broker` sets it up on this computer, on a machine of `bcode machine` or at a service that
//! a plugin knows, keeps it running, and takes machines to it that cannot reach it by themselves.
//! The broker itself is the `auth-broker` plugin.

mod access;
mod at;
mod cli;
#[cfg(unix)]
mod end;
mod keeper;
mod keys;
mod link;
mod own;
mod place;
mod plugins;
mod record;
mod serve;
mod service;
mod settings;

use bcode_broker_models::{
    BrokerEndRequest, BrokerEnded, BrokerGrantRequest, BrokerGranted, BrokerLook, BrokerRenamed,
    BrokerRenamedRequest, access as contract, bpdl::SERVICE_PACKAGES,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
use record::Store;
use std::time::Duration;

/// Tells who sets machines up about the broker, and lets machines use it.
#[derive(Default)]
pub struct BrokerPlugin {
    /// Connections need a runtime, which the host does not lend.
    runtime: RetainedRuntime,
}

fn told(refused: access::Refused) -> author::Error {
    author::Error::service(refused.code, refused.message)
}

impl BrokerPlugin {
    async fn work<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, access::Refused>> + Send + 'static,
    ) -> author::Result<T> {
        let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
            author::Error::failed(error.to_string())
        };
        let runtime = self.runtime.get().map_err(failed)?;
        runtime.execute(work).await.map_err(failed)?.map_err(told)
    }
}

impl Plugin for BrokerPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::BrokerAccess>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let released = self.runtime.release(Duration::from_secs(5)).await;
        released.map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl contract::v1::BrokerAccess for BrokerPlugin {
    async fn look(&self, _cx: &Call) -> author::Result<BrokerLook> {
        self.work(async { access::look(&Store::usual()) }).await
    }

    async fn grant(
        &self,
        _cx: &Call,
        request: BrokerGrantRequest,
    ) -> author::Result<BrokerGranted> {
        self.work(async { access::grant(&Store::usual(), request).await })
            .await
    }

    async fn end(&self, _cx: &Call, request: BrokerEndRequest) -> author::Result<BrokerEnded> {
        self.work(async {
            access::end(&Store::usual(), request, || {
                service::Manager::here().is_ok()
            })
            .await
        })
        .await
    }

    async fn renamed(
        &self,
        _cx: &Call,
        request: BrokerRenamedRequest,
    ) -> author::Result<BrokerRenamed> {
        self.work(async { access::renamed(&Store::usual(), request).await })
            .await
    }
}

bcode_plugin_sdk::declared_plugin!(
    BrokerPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(contract::SERVICE_DESCRIPTOR, SERVICE_PACKAGES)],
    frontend =
        bcode_plugin_sdk::definition::ProductRegistrations::default().with_cli(cli::registration()),
);
