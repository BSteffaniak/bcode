#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Utility crate for structured observability logging in brouter.
//!
//! Provides functions for masking secrets, a timer, and serializable metadata
//! types for structured logs. It does not emit log records itself.

mod logging;
pub use logging::*;
