#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines on [Oracle Cloud](https://cloud.oracle.com), through its `oci` command and the
//! sign-in that command already has. Only what is always free is made unless the user allows more.

mod cloud;
mod free;
mod network;
mod oci;
mod offers;
mod oracle;
mod placing;
mod settings;
#[cfg(all(test, unix))]
mod tests;

use bcode_machine_models::{
    AccountCheck, AttemptName, AttemptRequest, AttemptResult, KeptMachines, KindOfMachines,
    LogRequest, Machine, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineLog, MachineProviderInfo,
    MachineRequest, MachineUsage, Offers, OtherSizes, ReclaimRule, RenameRequest, Room,
    RoomRequest, SignInRequest, SignInState, SignedOut, SizeList, SizedResult, SizedStart,
    SizesRequest, StartRequest, StartResult, account, attempts, care, contract, kind,
    offers as offering, reclaim, resize, room, sign_in, sizes, starting,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use oracle::Started;
use std::{
    future::{Future, ready},
    sync::Arc,
};

/// The provider of machines on Oracle Cloud.
#[derive(Default)]
pub struct OraclePlugin {
    oracle: Arc<oracle::Oracle>,
}

impl Plugin for OraclePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn offering::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn sign_in::v1::MachineSignIn>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn sizes::v1::MachineSizes>();
        d.provide::<dyn resize::v1::MachineResize>();
        d.provide::<dyn room::v1::MachineRoom>();
        d.provide::<dyn attempts::v1::MachineAttempts>();
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn starting::v1::MachineStart>();
        d.provide::<dyn reclaim::v1::MachineReclaim>();
    }
}

impl contract::v1::MachineProvider for OraclePlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.oracle.describe()))
    }

    fn list_machines(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineList>> + Send {
        ready(answer(self.oracle.list()))
    }

    fn get(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.get(&request.id)))
    }

    fn create(
        &self,
        _cx: &Call,
        request: MachineCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.create(&request)))
    }

    fn extend(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(Err(unsupported("Oracle Cloud has no time limit"))))
    }

    fn start(
        &self,
        _cx: &Call,
        request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.start(&request.id)))
    }

    fn stop(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.stop(&request.id)))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineDeleted>> + Send {
        let deleted = self.oracle.delete(&request.id);
        ready(answer(deleted.map(|()| MachineDeleted { id: request.id })))
    }

    fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(answer(self.oracle.reach(&request.id, request.terminal)))
    }
}

impl offering::v1::MachineOffers for OraclePlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(self.oracle.offers()))
    }
}

impl account::v1::MachineAccount for OraclePlugin {
    fn check(&self, _cx: &Call) -> impl Future<Output = author::Result<AccountCheck>> + Send {
        ready(answer(self.oracle.check()))
    }

    fn sign_in(
        &self,
        _cx: &Call,
        request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(answer(self.oracle.sign_in(request.token)))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(answer(Err(unsupported(
            "the sign-in is that of the `oci` command",
        ))))
    }
}

impl sign_in::v1::MachineSignIn for OraclePlugin {
    fn state(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInState>> + Send {
        let missing = self.oracle.lacks_sign_in();
        ready(Ok(SignInState { missing }))
    }
}

impl care::v1::MachineCare for OraclePlugin {
    fn rename(
        &self,
        _cx: &Call,
        request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.rename(&request.id, &request.name)))
    }

    fn recover(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.oracle.recover(&request.id)))
    }

    fn usage(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(answer(Err(unsupported("that is not known here"))))
    }

    fn logs(
        &self,
        _cx: &Call,
        _request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        ready(answer(Err(unsupported("there is no log"))))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        ready(answer(Err(unsupported(
            "disks are kept until they are deleted",
        ))))
    }
}

impl sizes::v1::MachineSizes for OraclePlugin {
    fn sizes(
        &self,
        _cx: &Call,
        _request: SizesRequest,
    ) -> impl Future<Output = author::Result<SizeList>> + Send {
        ready(answer(self.oracle.sizes()))
    }
}

impl room::v1::MachineRoom for OraclePlugin {
    fn room(
        &self,
        _cx: &Call,
        request: RoomRequest,
    ) -> impl Future<Output = author::Result<Room>> + Send {
        ready(answer(self.oracle.room(&request)))
    }
}

impl attempts::v1::MachineAttempts for OraclePlugin {
    fn create_once(
        &self,
        _cx: &Call,
        request: AttemptRequest,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.oracle.create_once(&request)))
    }

    fn find_attempt(
        &self,
        _cx: &Call,
        request: AttemptName,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.oracle.find_attempt(&request)))
    }
}

impl kind::v1::MachineKind for OraclePlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // They are in the user's own account, opened by a key of this computer alone, and a stopped one
        // keeps its disk.
        ready(Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: None,
        }))
    }
}

impl starting::v1::MachineStart for OraclePlugin {
    fn start(
        &self,
        _cx: &Call,
        request: StartRequest,
    ) -> impl Future<Output = author::Result<StartResult>> + Send {
        let started = self.oracle.start_after(&request.id, request.agreed);
        ready(answer(started.map(|started| match started {
            Started::On(machine) => StartResult {
                started: Some(machine),
                ask: None,
            },
            Started::Asks { why, .. } => StartResult {
                started: None,
                ask: Some(why),
            },
        })))
    }
}

impl resize::v1::MachineResize for OraclePlugin {
    fn sizes_for(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<OtherSizes>> + Send {
        ready(answer(self.oracle.sizes_for(&request.id)))
    }

    fn start_sized(
        &self,
        _cx: &Call,
        request: SizedStart,
    ) -> impl Future<Output = author::Result<SizedResult>> + Send {
        let started = (self.oracle).start_sized(&request.id, &request.size, request.agreed);
        ready(answer(started.map(|started| match started {
            Started::On(machine) => SizedResult {
                started: Some(machine),
                ask: None,
            },
            Started::Asks { why, .. } => SizedResult {
                started: None,
                ask: Some(why),
            },
        })))
    }
}

impl reclaim::v1::MachineReclaim for OraclePlugin {
    fn rule(&self, _cx: &Call) -> impl Future<Output = author::Result<ReclaimRule>> + Send {
        ready(Ok(offers::reclaim()))
    }
}

fn unsupported(message: &str) -> oci::Failure {
    oci::Failure::new(oci::UNSUPPORTED, message)
}

fn answer<T>(result: Result<T, oci::Failure>) -> author::Result<T> {
    result.map_err(|failure| author::Error::service(failure.code, failure.message))
}

bcode_plugin_sdk::declared_plugin!(
    OraclePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            resize::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            offering::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            account::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            sign_in::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            care::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            sizes::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            room::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            attempts::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            kind::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            starting::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            reclaim::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
