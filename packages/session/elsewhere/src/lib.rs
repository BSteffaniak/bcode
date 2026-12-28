#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What a plugin tells of Bcode's sessions in other places, such as on other computers.
//!
//! The session list shows them beside the sessions of this computer. A provider answers from what
//! it already knows, so that listing never waits for a place and never wakes one.

/// The contract generated from `bpdl/elsewhere-sessions.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/elsewhere_sessions.rs"));
}

/// Interface identity, operations and provider adapter of the generated contract.
pub use bpdl::elsewhere_sessions as contract;
pub use bpdl::elsewhere_sessions::{
    ElsewhereSession, ElsewhereSessionState, ListElsewhereSessionsRequest,
    ListElsewhereSessionsResponse,
};

/// The most sessions that the session list asks one plugin for.
pub const MAX_ELSEWHERE_SESSIONS: u32 = 512;
