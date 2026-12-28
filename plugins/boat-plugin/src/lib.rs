#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Remote machines on [boat.dev](https://boat.dev), through its `boat` command and the sign-in
//! that command already has.

mod boat;

use bcode_machine_models::{
    AccountCheck, ActionRequest, ActionResult, AttemptName, AttemptRequest, AttemptResult,
    KeptMachines, KindOfMachines, LogRequest, Machine, MachineAllowance, MachineCommand,
    MachineCommandRequest, MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList,
    MachineLog, MachineProviderInfo, MachineRequest, MachineUsage, Offers, OtherSizes, RenameRequest, Room,
    RoomRequest, SignInRequest, SignInState, SignedOut, SizeList, SizedResult, SizedStart, SizesRequest, Snapshot,
    SnapshotCreateRequest, SnapshotList, SnapshotRequest, SnapshotSaveRequest, account, actions,
    allowances, attempts, care, contract, kind, offers, resize, room, sign_in, sizes, snapshots,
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
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn allowances::v1::MachineAllowances>();
        d.provide::<dyn offers::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn care::v1::MachineCare>();
        d.provide::<dyn snapshots::v1::MachineSnapshots>();
        d.provide::<dyn actions::v1::MachineActions>();
        d.provide::<dyn sizes::v1::MachineSizes>();
        d.provide::<dyn resize::v1::MachineResize>();
        d.provide::<dyn room::v1::MachineRoom>();
        d.provide::<dyn attempts::v1::MachineAttempts>();
        d.provide::<dyn sign_in::v1::MachineSignIn>();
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

impl offers::v1::MachineOffers for BoatPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(boat::more::offers()))
    }
}

impl account::v1::MachineAccount for BoatPlugin {
    fn check(&self, _cx: &Call) -> impl Future<Output = author::Result<AccountCheck>> + Send {
        ready(answer(self.boat.check()))
    }

    fn sign_in(
        &self,
        _cx: &Call,
        request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(Ok(self.boat.sign_in(request.token)))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(answer(
            self.boat.sign_out().map(|()| SignedOut { note: None }),
        ))
    }
}

impl sign_in::v1::MachineSignIn for BoatPlugin {
    fn state(&self, _cx: &Call) -> impl Future<Output = author::Result<SignInState>> + Send {
        let missing = self.boat.lacks_sign_in();
        ready(Ok(SignInState { missing }))
    }
}

impl care::v1::MachineCare for BoatPlugin {
    fn rename(
        &self,
        _cx: &Call,
        request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.boat.rename(&request.id, &request.name)))
    }

    fn recover(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(self.boat.recover(&request.id)))
    }

    fn usage(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(answer(self.boat.usage(&request.id)))
    }

    fn logs(
        &self,
        _cx: &Call,
        request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        let lines = self.boat.logs(&request.id, request.lines);
        ready(answer(lines.map(|lines| MachineLog { lines })))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        let machines = self.boat.kept();
        ready(answer(machines.map(|machines| KeptMachines { machines })))
    }
}

impl snapshots::v1::MachineSnapshots for BoatPlugin {
    fn list_snapshots(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<SnapshotList>> + Send {
        let snapshots = self.boat.snapshots();
        ready(answer(
            snapshots.map(|snapshots| SnapshotList { snapshots }),
        ))
    }

    fn save_snapshot(
        &self,
        _cx: &Call,
        request: SnapshotSaveRequest,
    ) -> impl Future<Output = author::Result<Snapshot>> + Send {
        ready(answer(self.boat.save(&request.id, &request.name)))
    }

    fn delete_snapshot(
        &self,
        _cx: &Call,
        request: SnapshotRequest,
    ) -> impl Future<Output = author::Result<SnapshotRequest>> + Send {
        let deleted = self.boat.delete_snapshot(&request.name);
        ready(answer(deleted.map(|()| request)))
    }

    fn create_from_snapshot(
        &self,
        _cx: &Call,
        request: SnapshotCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(answer(
            self.boat.create_from(&request.machine, Some(&request.name)),
        ))
    }
}

impl actions::v1::MachineActions for BoatPlugin {
    fn act(
        &self,
        _cx: &Call,
        request: ActionRequest,
    ) -> impl Future<Output = author::Result<ActionResult>> + Send {
        let message = self.boat.act(&request);
        ready(answer(message.map(|message| ActionResult { message })))
    }
}

impl sizes::v1::MachineSizes for BoatPlugin {
    fn sizes(
        &self,
        _cx: &Call,
        _request: SizesRequest,
    ) -> impl Future<Output = author::Result<SizeList>> + Send {
        ready(answer(self.boat.sizes()))
    }
}

impl resize::v1::MachineResize for BoatPlugin {
    fn sizes_for(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<OtherSizes>> + Send {
        ready(answer(self.boat.sizes_for(&request.id)))
    }

    fn start_sized(
        &self,
        _cx: &Call,
        request: SizedStart,
    ) -> impl Future<Output = author::Result<SizedResult>> + Send {
        let started =
            (self.boat).start_sized(&request.id, &request.size, request.lifetime_seconds);
        ready(answer(started.map(|started| SizedResult {
            started: Some(started),
            ask: None,
        })))
    }
}

impl room::v1::MachineRoom for BoatPlugin {
    fn room(
        &self,
        _cx: &Call,
        _request: RoomRequest,
    ) -> impl Future<Output = author::Result<Room>> + Send {
        ready(answer(self.boat.room()))
    }
}

impl attempts::v1::MachineAttempts for BoatPlugin {
    fn create_once(
        &self,
        _cx: &Call,
        request: AttemptRequest,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.boat.create_once(&request)))
    }

    fn find_attempt(
        &self,
        _cx: &Call,
        request: AttemptName,
    ) -> impl Future<Output = author::Result<AttemptResult>> + Send {
        ready(answer(self.boat.find_attempt(&request)))
    }
}

fn answer<T>(result: Result<T, boat::Failure>) -> author::Result<T> {
    result.map_err(|failure| author::Error::service(failure.code, failure.message))
}

impl kind::v1::MachineKind for BoatPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // Only the owner of the account can get at its machines, and a stopped one keeps its disk.
        // Its terms count secrets among what users have there, and leave them to the user.
        ready(Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: None,
        }))
    }
}

bcode_plugin_sdk::declared_plugin!(
    BoatPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            kind::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            allowances::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            offers::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            account::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            care::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            snapshots::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            actions::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            sizes::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            resize::SERVICE_DESCRIPTOR,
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
            sign_in::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
