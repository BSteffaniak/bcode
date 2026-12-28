#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! [Fly.io](https://fly.io) as a place for the user's auth broker.
//!
//! It is an app of its own with one small machine and one volume, made with `flyctl` and with what
//! the user is signed in to there.

mod fly;

use bcode_broker_models::{
    PlaceApplyRequest, PlaceCommand, PlaceInfo, PlaceLog, PlacePlan, PlacePlanRequest,
    PlaceReachRequest, PlaceRemoved, PlaceRequest, PlaceStatus, bpdl::SERVICE_PACKAGES,
    place as contract,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
pub use fly::{Fly, Refused, Settings};
use std::{sync::Arc, time::Duration};

/// The place at Fly.io.
#[derive(Default)]
pub struct FlyBrokerPlugin {
    /// Set in tests; read from the user's settings each time otherwise.
    fly: Option<Arc<Fly>>,
    runtime: RetainedRuntime,
}

impl FlyBrokerPlugin {
    /// With another `flyctl` than the installed one.
    #[must_use]
    pub fn with(fly: Fly) -> Self {
        Self {
            fly: Some(Arc::new(fly)),
            runtime: RetainedRuntime::default(),
        }
    }

    async fn work<T, E, W>(&self, work: impl FnOnce(Arc<Fly>) -> W + Send) -> author::Result<T>
    where
        T: Send + 'static,
        E: Into<Refused> + Send + 'static,
        W: Future<Output = Result<T, E>> + Send + 'static,
    {
        let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
            author::Error::failed(error.to_string())
        };
        let refused = |refused: Refused| author::Error::service(refused.code, refused.message);
        let fly = match &self.fly {
            Some(fly) => Arc::clone(fly),
            None => Arc::new(Fly::installed().map_err(|error| refused(error.into()))?),
        };
        let runtime = self.runtime.get().map_err(failed)?;
        let done = runtime.execute(work(fly)).await;
        done.map_err(failed)?.map_err(|error| refused(error.into()))
    }
}

impl Plugin for FlyBrokerPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::BrokerPlace>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let released = self.runtime.release(Duration::from_secs(5)).await;
        released.map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl contract::v1::BrokerPlace for FlyBrokerPlugin {
    async fn describe(&self, _cx: &Call) -> author::Result<PlaceInfo> {
        self.work(|fly| async move { Ok::<_, Refused>(fly.describe().await) })
            .await
    }

    async fn plan(&self, _cx: &Call, request: PlacePlanRequest) -> author::Result<PlacePlan> {
        self.work(|fly| async move { fly.plan(request.choice.as_deref()).await })
            .await
    }

    async fn apply(&self, _cx: &Call, request: PlaceApplyRequest) -> author::Result<PlaceStatus> {
        self.work(|fly| async move { fly.apply(&request).await })
            .await
    }

    async fn state(&self, _cx: &Call, request: PlaceRequest) -> author::Result<PlaceStatus> {
        self.work(|fly| async move { fly.state(&request).await })
            .await
    }

    async fn reach(&self, _cx: &Call, request: PlaceReachRequest) -> author::Result<PlaceCommand> {
        self.work(|fly| async move { fly.reach(&request) }).await
    }

    async fn log(&self, _cx: &Call, request: PlaceRequest) -> author::Result<PlaceLog> {
        self.work(|fly| async move { fly.log(&request.name).await })
            .await
    }

    async fn remove(&self, _cx: &Call, request: PlaceRequest) -> author::Result<PlaceRemoved> {
        self.work(|fly| async move {
            let was_there = fly.remove(&request).await?;
            Ok::<_, Refused>(PlaceRemoved {
                name: request.name,
                left: was_there.then(|| {
                    "Fly.io keeps snapshots of its volume, with the keys and sign-ins, for some \
                     days."
                        .to_owned()
                }),
            })
        })
        .await
    }
}

bcode_plugin_sdk::declared_plugin!(
    FlyBrokerPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(contract::SERVICE_DESCRIPTOR, SERVICE_PACKAGES)],
);
