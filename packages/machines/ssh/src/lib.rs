#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Reaching remote machines with the installed `ssh` command.
//!
//! * [`Connection`] is how a command gets to one address, whatever signs in there.
//! * [`Access`] is a key that is only for the machines of one provider, with the host keys that they
//!   have to show. The user's own keys and `~/.ssh/config` stay out of it.
//! * [`HostKey`] is made before its machine is, and [`cloud_config`] gives it to a new machine, so that
//!   already the first connection is checked.

mod access;
mod connection;

pub use access::{Access, HostKey, cloud_config};
pub use connection::{Answer, Connection};
