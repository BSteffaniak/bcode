#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! The computers that the user's `bmux` is connected to as machines, through the installed program.
//!
//! This is no part of the plugin `bcode.bmux`, which tells a BMUX pane what its session does: that one
//! is of use without any other computer, and this one outside of BMUX's panes. Each can be disabled
//! without the other.

mod bmux;
mod cli;
mod known;
mod reach;
#[cfg(all(test, unix))]
mod tests;

use bcode_machine_models::{
    AccountCheck, KeptMachines, KindOfMachines, LogRequest, Machine, MachineCommand,
    MachineCommandRequest, MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList,
    MachineLog, MachineProviderInfo, MachineRequest, MachineUsage, Offers, RenameRequest,
    SignInRequest, SignedOut, account, care, contract, kind, offers,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::future::{Future, ready};

/// The provider of the computers that `bmux` knows.
#[derive(Default)]
pub struct BmuxMachinesPlugin {
    bmux: bmux::Bmux,
}

/// What an operation came to, as clients want it.
fn told<T>(result: Result<T, bmux::Failure>) -> author::Result<T> {
    result.map_err(|failure| author::Error::service(failure.code, failure.message))
}

impl Plugin for BmuxMachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn kind::v1::MachineKind>();
        d.provide::<dyn offers::v1::MachineOffers>();
        d.provide::<dyn account::v1::MachineAccount>();
        d.provide::<dyn care::v1::MachineCare>();
    }
}

impl contract::v1::MachineProvider for BmuxMachinesPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineProviderInfo>> + Send {
        ready(Ok(self.bmux.describe()))
    }

    fn list_machines(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<MachineList>> + Send {
        // What bmux could not tell of its plugins' hosts is for `check`: most users have none.
        ready(told(self.bmux.list().map(|machines| MachineList {
            machines,
            problems: Vec::new(),
        })))
    }

    fn get(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(told(self.bmux.get(&request.id)))
    }

    fn create(
        &self,
        _cx: &Call,
        _request: MachineCreateRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(author::Error::service(
            "machine_unsupported",
            "the computers are those that bmux knows; `bmux connect --pair` adds one",
        )))
    }

    fn extend(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn start(
        &self,
        _cx: &Call,
        _request: MachineExtendRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn stop(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineDeleted>> + Send {
        let deleted = self.bmux.delete(&request.id);
        ready(told(deleted.map(|()| MachineDeleted { id: request.id })))
    }

    fn reach(
        &self,
        _cx: &Call,
        request: MachineCommandRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(told(self.bmux.reach(&request.id, request.terminal)))
    }
}

impl offers::v1::MachineOffers for BmuxMachinesPlugin {
    fn declare(&self, _cx: &Call) -> impl Future<Output = author::Result<Offers>> + Send {
        ready(Ok(bmux::offers()))
    }
}

impl account::v1::MachineAccount for BmuxMachinesPlugin {
    fn check(&self, _cx: &Call) -> impl Future<Output = author::Result<AccountCheck>> + Send {
        ready(told(self.bmux.check()))
    }

    fn sign_in(
        &self,
        _cx: &Call,
        _request: SignInRequest,
    ) -> impl Future<Output = author::Result<MachineCommand>> + Send {
        ready(Err(unsupported()))
    }

    fn sign_out(&self, _cx: &Call) -> impl Future<Output = author::Result<SignedOut>> + Send {
        ready(Err(unsupported()))
    }
}

impl care::v1::MachineCare for BmuxMachinesPlugin {
    fn rename(
        &self,
        _cx: &Call,
        request: RenameRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(told(self.bmux.rename(&request.id, &request.name)))
    }

    fn recover(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<Machine>> + Send {
        ready(Err(unsupported()))
    }

    fn usage(
        &self,
        _cx: &Call,
        _request: MachineRequest,
    ) -> impl Future<Output = author::Result<MachineUsage>> + Send {
        ready(Err(unsupported()))
    }

    fn logs(
        &self,
        _cx: &Call,
        _request: LogRequest,
    ) -> impl Future<Output = author::Result<MachineLog>> + Send {
        ready(Err(unsupported()))
    }

    fn kept(&self, _cx: &Call) -> impl Future<Output = author::Result<KeptMachines>> + Send {
        ready(Err(unsupported()))
    }
}

fn unsupported() -> author::Error {
    author::Error::service("machine_unsupported", bcode_machine_models::OWN_COMPUTER)
}

impl kind::v1::MachineKind for BmuxMachinesPlugin {
    fn kind(&self, _cx: &Call) -> impl Future<Output = author::Result<KindOfMachines>> + Send {
        // Whoever may use bmux on a computer can let others in, and it may be anybody's. The user
        // says of which ones it is not so, with `private` in the settings of this provider.
        ready(Ok(KindOfMachines {
            private: false,
            kept: true,
            against_credentials: None,
        }))
    }
}

/// The `bcode bmux-machines` command for statically linked hosts.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    BmuxMachinesPlugin,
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
    ],
);
