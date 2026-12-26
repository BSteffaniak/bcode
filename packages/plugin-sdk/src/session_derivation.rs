//! The host's generic session-derivation application.
//!
//! The contract (`session-derivation/v1`, [`contract`]) is declared in
//! `bpdl/session-derivation.bpdl`. The host serves it over the invocation bridge, within a
//! command's canonical session context, so a call carries the JSON of the generated request
//! frame (`bcode_model::host_operation::bridge_call`) and the answer the JSON of the generated response.
//!
//! The host persists derivation requests and operation snapshots in its derivation receipts,
//! so those keep their domain types in `bcode_session_models`; [`wire`] converts them to and
//! from the contract's records at the boundary.

/// The session-derivation contract generated from `bpdl/session-derivation.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_derivation.rs"));
}

/// Interface identity, operations and endpoints of `session-derivation/v1`: `snapshot`,
/// `prompts`, `prompt`, `prompt-position`, `derive`, `status` and `cancel`.
pub use bpdl::session_derivation as contract;

pub mod wire;
