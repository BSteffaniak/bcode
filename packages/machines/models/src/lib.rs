#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The contract between Bcode's machine commands and the services machines run on.
//!
//! It also holds separate contracts for services that keep files for machines, [`store`], and for
//! those whose credentials machines get, [`credential`], and the
//! state of machines and their agents, [`MachinesStatus`], and what waits for one, [`MachinesQueue`],
//! that the machine commands tell.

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

mod attempt;
mod existing;
mod losses;
mod offered;
mod queue;
mod status;

pub use attempt::{LATE_SECONDS, Refused, is_attempt};
pub use existing::{OWN_COMPUTER, existing_offers};
pub use losses::{Ending, Losses};
pub use offered::{Ability, Offered};
pub use queue::*;
pub use status::*;

pub use bpdl::machine_account::{AccountCheck, SignInRequest, SignedOut};
pub use bpdl::machine_actions::{ActionRequest, ActionResult};
pub use bpdl::machine_allowances::MachineAllowance;
pub use bpdl::machine_attempts::{AttemptName, AttemptRequest, AttemptResult, Refusal};
pub use bpdl::machine_care::{
    KeptMachine, KeptMachines, LogRequest, MachineAmount, MachineLog, MachineUsage, RenameRequest,
};
pub use bpdl::machine_entries::{Entry, EntryAnswer, EntryList, EntryRequest};
pub use bpdl::machine_identity::Identity;
pub use bpdl::machine_kind::{CredentialsConcern, KindOfMachines};
pub use bpdl::machine_looks::LookAnswer;
pub use bpdl::machine_notices::{NoticeRequest, Notices};
pub use bpdl::machine_offers::{
    MachineAbility, MachineAction, MachineChoice, MachineParameter, Offers,
};
pub use bpdl::machine_projects::{Project, ProjectList};
/// Interface identity, operations and endpoints of `machine-provider/v1`, which every provider
/// serves, and of the optional interfaces beside it.
pub use bpdl::machine_provider as contract;
pub use bpdl::machine_provider::{
    Machine, MachineCommand, MachineCommandRequest, MachineCreateRequest, MachineDeleted,
    MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest, MachineState,
};
pub use bpdl::machine_reclaim::ReclaimRule;
pub use bpdl::machine_resize::{OtherSizes, SizedResult, SizedStart};
pub use bpdl::machine_room::{OtherUse, Pool, Room, RoomRequest};
pub use bpdl::machine_sign_in::SignInState;
pub use bpdl::machine_sign_in_page::SignInPage;
pub use bpdl::machine_sizes::{Price, Rate, Size, SizeList, SizesRequest};
pub use bpdl::machine_sleep::SleepingMachines;
pub use bpdl::machine_snapshots::{
    Snapshot, SnapshotCreateRequest, SnapshotList, SnapshotRequest, SnapshotSaveRequest,
    SnapshotState,
};
pub use bpdl::machine_spending_limit::{
    LimitAnswer, LimitCheck, LimitFound, LimitQuestion, LimitRequest, LimitResult, LimitState,
};
pub use bpdl::machine_start::{StartRequest, StartResult};
pub use bpdl::{
    machine_account as account, machine_actions as actions, machine_allowances as allowances,
    machine_attempts as attempts, machine_care as care, machine_entries as entries,
    machine_identity as identity, machine_kind as kind, machine_looks as looks,
    machine_notices as notices, machine_offers as offers, machine_projects as projects,
    machine_reclaim as reclaim, machine_resize as resize, machine_room as room,
    machine_sign_in as sign_in, machine_sign_in_page as sign_in_page, machine_sizes as sizes,
    machine_sleep as sleep, machine_snapshots as snapshots,
    machine_spending_limit as spending_limit, machine_start as starting,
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

/// The contract of plugins whose agents' sign-ins machines can use, generated from
/// `bpdl/agent-sign-ins.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod agent_bpdl {
    include!(concat!(env!("OUT_DIR"), "/agent_sign_ins.rs"));
}

/// Interface identity, operations and endpoints of `agent-sign-in/v1`.
pub use agent_bpdl::agent_sign_in as agent;

/// The sign-in with the broker's API credit that a machine can have beside a Claude subscription, for
/// when that is at its limit.
pub const CLAUDE_CREDIT: &str = "claude-credit";

/// The same of `agent-sign-in-check/v1`.
pub use agent_bpdl::agent_sign_in_check as agent_check;

/// The same of `agent-sign-in-share/v1`.
pub use agent_bpdl::agent_sign_in_share as agent_share;

/// The same of `agent-sign-in-use/v1`.
pub use agent_bpdl::agent_sign_in_use as agent_use;

/// The contract of whoever knows the user's accounts here and on machines, generated from
/// `bpdl/accounts.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod accounts_bpdl {
    include!(concat!(env!("OUT_DIR"), "/accounts.rs"));
}

/// Interface identity, operations and endpoints of `accounts/v1`.
pub use accounts_bpdl::accounts;

mod placed_files;
pub use placed_files::{NOTED_AT, PlacedFile, REPLACE};

/// The contract of commands on machines and the folders that they begin with, generated from
/// `bpdl/machine-runs.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod runs_bpdl {
    include!(concat!(env!("OUT_DIR"), "/machine_runs.rs"));
}

/// Interface identity, operations and endpoints of `machine-runs/v1` and `machine-folders/v1`.
pub use runs_bpdl::{machine_folders as folders, machine_runs as runs};

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    /// Each interface with its identity now, and the one that it was published with.
    const PUBLISHED: &[(&str, &[u8], &str)] = &[
        (
            "machine-provider",
            crate::contract::SERVICE_CONTRACT,
            "61d3249b1491917eb762547068f94ee32e68320256ff303ad097ba427cb128c8",
        ),
        (
            "machine-offers",
            crate::offers::SERVICE_CONTRACT,
            "0d1af6528c080951a48e9a23c58fc47152120419cfb3931468357aaf69a976a2",
        ),
        (
            "machine-account",
            crate::account::SERVICE_CONTRACT,
            "21e8c9fd303c2247d8dfb58e389a81e1be4efbb699fdb94b4d6120b102896306",
        ),
        (
            "machine-care",
            crate::care::SERVICE_CONTRACT,
            "b62021f13838d46aaf842b2673887c03588591dadb5a54e23983d760873ec727",
        ),
        (
            "machine-snapshots",
            crate::snapshots::SERVICE_CONTRACT,
            "00cf80a2f0c3b7d4891d1dc6d0679f8b8114ed4b425b53c479e9fb12581e58bf",
        ),
        (
            "machine-allowances",
            crate::allowances::SERVICE_CONTRACT,
            "fa9bf91a5367a8ed5fb676963abfb04e964049df4ab2bf1b7c4f61321fb59409",
        ),
        (
            "machine-sleep",
            crate::sleep::SERVICE_CONTRACT,
            "b67073cdb6faea25746d108d1db0994d744f9e6e37d45789375f9465710c48c1",
        ),
        (
            "machine-actions",
            crate::actions::SERVICE_CONTRACT,
            "4dbda4c3bda65a37bccbd6f07eacf6c961524da979fcf6a7e8c31c1caece12f8",
        ),
        (
            "machine-sign-in",
            crate::sign_in::SERVICE_CONTRACT,
            "140d2084cbe4003d11c58527dcaf49151478c454c4d99042e3dc0efed1f79708",
        ),
        (
            "machine-sizes",
            crate::sizes::SERVICE_CONTRACT,
            "b47c1ca8b0b63cc0a0d47e86efd48c3eeb30d06552adc3fdd5f69618cbbd786d",
        ),
        (
            "machine-room",
            crate::room::SERVICE_CONTRACT,
            "0d03797f117ac793bc40b271721de9eac7adfb4ef42db4882804ab0ff3e64924",
        ),
        (
            "machine-attempts",
            crate::attempts::SERVICE_CONTRACT,
            "4dda87c5af19365557437267dae951ff0aae133a83ae436fe952a35a83e7f6ec",
        ),
        (
            "machine-kind",
            crate::kind::SERVICE_CONTRACT,
            "df945092368dc06d305ba15d9f4bbfd76a8561dea96755ea261cd8582f060aba",
        ),
        (
            "machine-notices",
            crate::notices::SERVICE_CONTRACT,
            "febd250e3d6a566def2ff34c73b3ef5a354a6c86acdf3111e4c7ae894b37d145",
        ),
        (
            "machine-looks",
            crate::looks::SERVICE_CONTRACT,
            "37e7c79da1b7962576856c5df25a259e36c78427442068d1793dd3a2683a8abd",
        ),
        (
            "machine-identity",
            crate::identity::SERVICE_CONTRACT,
            "b3115b2adcc741d29ab1de2d0b824a6f7a2a983600f27bd730842ff0b1eca2bc",
        ),
        (
            "machine-projects",
            crate::projects::SERVICE_CONTRACT,
            "98a8dbda459529ff3218f65f20228f08149c4f38d3e08c489408327324e5aced",
        ),
        (
            "machine-sign-in-page",
            crate::sign_in_page::SERVICE_CONTRACT,
            "283eba7bb15c3e50194d7bff49715cd514890a06e3811cb2fde0abc6e5676026",
        ),
        (
            "machine-spending-limit",
            crate::spending_limit::SERVICE_CONTRACT,
            "c84513452ef1b764fb2c0973145bc892316dc8e63da839d079def325f9b2c0c8",
        ),
        (
            "machine-start",
            crate::starting::SERVICE_CONTRACT,
            "fcc5d32a5f6264ee7e2b80a3171d7a62c6232b899b600d587a003aaf6cdcb059",
        ),
        (
            "machine-reclaim",
            crate::reclaim::SERVICE_CONTRACT,
            "87edf8884597de40a388f439743a25affe57239b1a8ef20b8042f54c84df7b58",
        ),
        (
            "machine-resize",
            crate::resize::SERVICE_CONTRACT,
            "269e70db60508002a63e1385fde2d515b05f897f9c26b355ef845e3ba7ffbcbb",
        ),
        (
            "machine-entries",
            crate::entries::SERVICE_CONTRACT,
            "1a68b144d40f416bd9401950be852eb28e15db9b870f1ad56d63d62866730498",
        ),
        (
            "agent-sign-in",
            crate::agent::SERVICE_CONTRACT,
            "ce89d6ec228ae33dd2e56bf19da9fd5b12d758517cdf4fe44c5dc8c77b301eb1",
        ),
        (
            "agent-sign-in-check",
            crate::agent_check::SERVICE_CONTRACT,
            "79a995f6a7b128078bb31b36ae27ab746ee3c85250c7bcfa88be7c5f458c091a",
        ),
        (
            "agent-sign-in-share",
            crate::agent_share::SERVICE_CONTRACT,
            "72c5416219695b940a02a901da1fd2a906413cabd014e19758ec267021c31b90",
        ),
        (
            "agent-sign-in-use",
            crate::agent_use::SERVICE_CONTRACT,
            "ab2b62e71a82034ce22a0b3168fb7c47a1705df74594622d5eda0ea3188cd192",
        ),
        (
            "machine-runs",
            crate::runs::SERVICE_CONTRACT,
            "600e9138ac3d14974e88ada80e53c6fcd62f23cf09e10dc5f61f38950e518fab",
        ),
        (
            "machine-folders",
            crate::folders::SERVICE_CONTRACT,
            "998806f47b81556426dab6edcd0265e7bb6965d0197caa0c9751d8ae50cfcc6d",
        ),
    ];

    /// Plugins that were built with an interface send and expect its identity. A change of it locks
    /// all of them out, so what is new needs an interface of its own.
    #[test]
    fn published_interfaces_stay_as_they_are() {
        for (interface, identity, published) in PUBLISHED {
            let identity = identity.iter().fold(String::new(), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            });
            assert_eq!(identity, *published, "{interface}/v1 changed");
        }
    }
}
