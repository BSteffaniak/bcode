#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Read session logs that other agents write as one JSON entry per line.
//!
//! An importer describes its log as a [`SessionLog`]: where the files are and what each entry
//! means. This crate does what every such importer needs:
//!
//! * finding the files below the configured roots, and refusing every other path;
//! * discovery from a bounded part of each file, which is read again only after it changed;
//! * reading a damaged file, or one that is still being written, as far as it is readable;
//! * a [`Transcript`] in which every tool call is closed, so imported calls are only history.
//!
//! Files are opened for reading only. Nothing is written, locked or created beside them.

mod files;
mod log;
#[cfg(test)]
mod tests;
mod transcript;

pub use files::{HEAD_BYTES, MAX_LINE_BYTES, TAIL_BYTES};
pub use log::{
    Discovery, LogReader, MAX_NEW_LOGS, Preview, SessionLog, Settings, agent_directory,
    list_sources, load,
};
pub use transcript::{NO_RESULT, Origin, Transcript};

use serde_json::Value;

/// Marker that stands where an image was; image data is not imported.
pub const IMAGE_PLACEHOLDER: &str = "[image not imported]";

/// The text at a JSON pointer, when it is there and not blank.
#[must_use]
pub fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

/// Milliseconds since the Unix epoch of an RFC 3339 timestamp at or after the epoch.
#[must_use]
pub fn timestamp_ms(timestamp: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
}
