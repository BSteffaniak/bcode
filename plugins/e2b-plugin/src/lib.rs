#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines of services with E2B's sandbox API, such as [Minitap
//! Machines](https://www.minitap.ai/docs/machines) and [E2B](https://e2b.dev/docs) itself. Each service is
//! an entry of the settings, and a provider of its own.

mod cli;
mod config;
mod envd;
mod key;
mod offers;
mod place;
mod provider;
mod reach;
mod renew;
mod service;
mod terminal;
#[cfg(all(test, unix))]
mod tests;

use bcode_machine_models::{
    Entry as Named, EntryAnswer, EntryList, EntryRequest, bpdl::SERVICE_PACKAGES, entries,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
use place::Place;
use provider::Provider;
use std::{future::ready, sync::Arc, time::Duration};

/// The providers of all entries.
#[derive(Default)]
pub struct E2bPlugin {
    /// Connections need a runtime, which the host does not lend.
    runtime: Arc<RetainedRuntime>,
    /// The entries of a test, in place of those in the settings.
    places: Option<Vec<Place>>,
}

impl E2bPlugin {
    /// The entries as the settings are now. When these are wrong, the bundled ones say so.
    fn places(&self) -> author::Result<Vec<Place>> {
        if let Some(places) = &self.places {
            return Ok(places.clone());
        }
        let (entries, broken) = match config::load() {
            Ok(entries) => (entries, None),
            Err(error) => {
                let bundled = config::entries(None).map_err(author::Error::failed)?;
                (bundled, Some(error))
            }
        };
        let places = entries.into_iter().map(|entry| Place {
            broken: broken.clone(),
            ..Place::new(entry)
        });
        Ok(places.collect())
    }
}

impl Plugin for E2bPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn entries::v1::MachineEntries>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let released = self.runtime.release(Duration::from_secs(5)).await;
        released.map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl entries::v1::MachineEntries for E2bPlugin {
    fn entries(&self, _cx: &Call) -> impl Future<Output = author::Result<EntryList>> + Send {
        let named = |place: &Place| Named {
            id: place.entry.id.clone(),
            interfaces: provider::interfaces(&place.entry),
        };
        ready(self.places().map(|places| EntryList {
            entries: places.iter().map(named).collect(),
        }))
    }

    async fn ask(&self, cx: &Call, request: EntryRequest) -> author::Result<EntryAnswer> {
        let mut places = self.places()?.into_iter();
        let place = places.find(|place| place.entry.id == request.entry);
        let place = place.ok_or_else(|| {
            author::Error::failed(format!("no service is called {}", request.entry))
        })?;
        let response = Provider::new(place, self.runtime.clone())
            .answer(cx, &request)
            .await?;
        Ok(EntryAnswer { response })
    }
}

/// The `bcode e2b` command for statically linked hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    E2bPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(entries::SERVICE_DESCRIPTOR, SERVICE_PACKAGES)],
);
