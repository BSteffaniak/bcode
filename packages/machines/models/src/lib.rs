#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The contract between Bcode's machine commands and the services machines run on.
//!
//! It also holds separate contracts for services that keep files for machines, [`store`], and for
//! those whose credentials machines get, [`credential`], and the
//! state of machines and their agents, [`MachinesStatus`], that the machine commands tell.

/// The contract generated from `bpdl/machine-provider.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/machine_provider.rs"));
}

mod losses;
mod offered;
mod status;

pub use losses::{Ending, Losses};
pub use offered::{Ability, Offered};
pub use status::*;

pub use bpdl::machine_account::{AccountCheck, SignInRequest, SignedOut};
pub use bpdl::machine_actions::{ActionRequest, ActionResult};
pub use bpdl::machine_allowances::MachineAllowance;
pub use bpdl::machine_care::{
    KeptMachine, KeptMachines, LogRequest, MachineAmount, MachineLog, MachineUsage, RenameRequest,
};
pub use bpdl::machine_offers::{
    MachineAbility, MachineAction, MachineChoice, MachineParameter, Offers,
};
/// Interface identity, operations and endpoints of `machine-provider/v1`, which every provider
/// serves, and of the optional interfaces beside it.
pub use bpdl::machine_provider as contract;
pub use bpdl::machine_provider::{
    Machine, MachineCommand, MachineCommandRequest, MachineCreateRequest, MachineDeleted,
    MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest, MachineState,
};
pub use bpdl::machine_sign_in::SignInState;
pub use bpdl::machine_sleep::SleepingMachines;
pub use bpdl::machine_snapshots::{
    Snapshot, SnapshotCreateRequest, SnapshotList, SnapshotRequest, SnapshotSaveRequest,
    SnapshotState,
};
pub use bpdl::{
    machine_account as account, machine_actions as actions, machine_allowances as allowances,
    machine_care as care, machine_offers as offers, machine_sign_in as sign_in,
    machine_sleep as sleep, machine_snapshots as snapshots,
};

/// The contract of services that keep files for machines, generated from `bpdl/file-store.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod store_bpdl {
    include!(concat!(env!("OUT_DIR"), "/file_store.rs"));
}

/// Interface identity, operations and endpoints of `file-store/v1`.
pub use store_bpdl::file_store as store;

/// The contract of services whose credentials machines get, generated from
/// `bpdl/machine-credentials.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod credential_bpdl {
    include!(concat!(env!("OUT_DIR"), "/machine_credentials.rs"));
}

/// Interface identity, operations and endpoints of `machine-credential/v1`.
pub use credential_bpdl::machine_credential as credential;

#[cfg(test)]
mod tests {
    /// Plugins that were built with an interface send and expect its identity. A change of it locks
    /// all of them out, so what is new needs an interface of its own.
    #[test]
    fn published_interfaces_stay_as_they_are() {
        assert_eq!(
            crate::contract::SERVICE_CONTRACT,
            [
                97, 211, 36, 155, 20, 145, 145, 126, 183, 98, 84, 112, 104, 249, 78, 227, 46, 104,
                50, 2, 86, 255, 48, 58, 208, 151, 186, 66, 124, 177, 40, 200
            ]
        );
    }
}
