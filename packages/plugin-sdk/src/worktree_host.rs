//! The nested host service `worktree-host/v1`, through which a tool removes a worktree.
//!
//! Only the host knows which sessions use a worktree. A tool therefore asks it during its
//! invocation instead of removing the worktree itself. The contract is declared in
//! `bpdl/worktree-host.bpdl`; a call crosses the invocation bridge as its request frame's JSON.

/// The contract generated from `bpdl/worktree-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/worktree_host.rs"));
}

pub use bpdl::worktree_host as contract;
pub use bpdl::worktree_host::{NamedSession, RemoveRequest, RemoveResponse};
