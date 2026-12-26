#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The contract between Bcode's machine commands and the services machines run on.
//!
//! It also holds a separate contract, [`store`], for services that keep files for machines, and the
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
mod status;

pub use losses::{Ending, Losses};
pub use status::*;

/// Interface identity, operations and endpoints of `machine-provider/v1`.
pub use bpdl::machine_provider as contract;
pub use bpdl::machine_provider::{
    Machine, MachineAllowance, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    MachineState,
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
