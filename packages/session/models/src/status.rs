//! What the sessions of one computer do now: the output of `bcode session status --json`.

use crate::SessionGlance;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Version of [`SessionStatusReport`]. Fields may be added with defaults within a version.
pub const SESSION_STATUS_VERSION: u32 = 1;

/// What several sessions do, as one question for it found them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatusReport {
    /// [`SESSION_STATUS_VERSION`].
    pub version: u32,
    /// When the question was answered, in milliseconds since the Unix epoch.
    pub observed_at_ms: u64,
    /// The sessions, most recently used first.
    pub sessions: Vec<SessionStatus>,
    /// What could not be read, one line for each. Empty when nothing is missing.
    #[serde(default)]
    pub issues: Vec<String>,
}

/// One session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    /// Its derived state.
    pub glance: SessionGlance,
    /// The directory it works in, when known.
    #[serde(default)]
    pub working_directory: Option<PathBuf>,
    /// When it was created, in milliseconds since the Unix epoch, when known.
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    /// What it asked and waits for.
    #[serde(default)]
    pub asks: Vec<SessionAsk>,
}

/// Something that a session asked and waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAsk {
    /// What `bcode permission` or `bcode interaction` name it by.
    pub id: String,
    /// What kind of answer it needs.
    pub kind: SessionAskKind,
    /// The question, or what it wants to do, in one bounded line.
    pub text: String,
}

/// What kind of answer a session needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAskKind {
    /// Yes or no: `bcode permission approve` or `deny`.
    Permission,
    /// An answer: `bcode interaction respond`.
    Question,
}
