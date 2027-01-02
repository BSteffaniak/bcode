//! Platforms without background command support.

use super::{ProcessIdentity, ProcessRecord, Stop};
use std::process::{Child, Command, ExitStatus};

fn unsupported() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "background commands are not supported on this platform",
    )
}

/// No group exists on this platform.
pub struct Group;

impl Group {
    pub const fn stop(&self, _stop: Stop) {}
    pub const fn hang_up(&self) {}
    pub const fn job_object_name(&self) -> Option<String> {
        None
    }
}

pub fn spawn_in_group(_command: Command, _job_id: &str) -> std::io::Result<(Child, Group)> {
    Err(unsupported())
}

pub fn spawn_detached(_command: &mut Command) -> std::io::Result<Child> {
    Err(unsupported())
}

pub const fn exit_signal(_status: ExitStatus) -> Option<i32> {
    None
}

pub const fn stop_recorded(_process: &ProcessRecord, _stop: Stop) -> bool {
    false
}

pub const fn start_time(_pid: u32) -> Option<u64> {
    None
}

pub const fn alive(_identity: &ProcessIdentity) -> bool {
    false
}

pub const fn wait_gone(
    _identity: &ProcessIdentity,
    _limit: Option<std::time::Duration>,
) -> Option<bool> {
    None
}

/// No command runs on this platform.
pub struct Processes;

#[allow(clippy::unused_self)]
impl Processes {
    pub const fn read() -> Self {
        Self
    }

    pub const fn children(&self, _pid: u32) -> Vec<u32> {
        Vec::new()
    }

    pub const fn session_members(&self, _leader: u32) -> Vec<u32> {
        Vec::new()
    }
}

/// See [`Processes`].
pub const fn in_group(_pid: u32, _leader: u32) -> bool {
    true
}

/// See [`Processes`].
pub const fn stop_process(_pid: u32, _stop: Stop) {}

/// See [`Processes`].
pub const fn in_session(_pid: u32, _leader: u32) -> bool {
    false
}
