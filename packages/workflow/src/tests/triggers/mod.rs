//! Trigger tests: exactly-once admission across crashes, the built-in kinds, the supervisor,
//! binding leases and validation.

mod crash;
mod cron;
mod params;
mod signal;
mod supervisor;
pub mod support;
mod validation;
