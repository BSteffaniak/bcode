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

/// No command runs on this platform.
pub const fn children(_pid: u32) -> Vec<u32> {
    Vec::new()
}

/// See [`children`].
pub const fn in_group(_pid: u32, _leader: u32) -> bool {
    true
}

/// See [`children`].
pub const fn stop_process(_pid: u32, _stop: Stop) {}

/// See [`children`].
pub const fn in_session(_pid: u32, _leader: u32) -> bool {
    false
}

/// See [`children`].
pub const fn session_members(_leader: u32) -> Vec<u32> {
    Vec::new()
}
