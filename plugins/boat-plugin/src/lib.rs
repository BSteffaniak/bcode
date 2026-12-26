#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines on [boat.dev](https://boat.dev), through its `boat` command and the sign-in
//! that command already has.

mod boat;

use bcode_machine_models::{
    Machine, MachineAllowance, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    allowances, contract,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::future::{Future, ready};

/// The boat.dev machine provider.
#[derive(Default)]
pub struct BoatPlugin {
    boat: boat::Boat,
}

impl Plugin for BoatPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn allowances::v1::MachineAllowances>();
    }
}

impl contract::v1::MachineProvider for BoatPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.boat.describe()))
    }

    fn list_machines(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineList>> + Send {
        ready(answer(self.boat.list().map(|machines| MachineList {
            machines,
            problems: Vec::new(),
        })))
    }

    fn get(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.boat.get(&request.id)))
    }

    fn create(
        &self,
        _cx: &Call,
        request: MachineCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.boat.create(&request)))
    }

    fn extend(
        &self,
        _cx: &Call,
        request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(
            self.boat.extend(&request.id, request.lifetime_seconds),
        ))
    }

    fn start(
        &self,
        _cx: &Call,
        request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(
            self.boat.start(&request.id, request.lifetime_seconds),
        ))
    }

    fn stop(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.boat.stop(&request.id)))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineDeleted>> + Send {
        ready(answer(
            self.boat
                .delete(&request.id)
                .map(|()| MachineDeleted { id: request.id }),
        ))
    }

    fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(answer(self.boat.reach(&request.id, request.terminal)))
    }
}

impl allowances::v1::MachineAllowances for BoatPlugin {
    fn allowance(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineAllowance>> + Send {
        ready(answer(self.boat.allowance()))
    }
}

fn answer<T>(result: Result<T, boat::Failure>) -> author::Result<T> {
    result.map_err(|failure| author::Error::service(failure.code, failure.message))
}

bcode_plugin_sdk::declared_plugin!(
    BoatPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            allowances::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
