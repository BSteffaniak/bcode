//! The exact targets of control actions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow::RunId;
use crate::{AbortTarget, RetryTarget};

/// Start a run of a catalog definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRun {
    /// The catalog entry's name.
    pub definition: String,
    /// The run input.
    #[serde(default)]
    pub input: Value,
    /// Exact tools the person launching the run pre-approved for its agent steps' turns. The
    /// workflow service rejects patterns, duplicates and more than 256 names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
}

impl RetryTarget {
    /// The run the target is in.
    #[must_use]
    pub const fn run(&self) -> &RunId {
        match self {
            Self::Run { run } | Self::Task { run, .. } => run,
        }
    }
}

impl AbortTarget {
    /// The run the target is in.
    #[must_use]
    pub const fn run(&self) -> &RunId {
        match self {
            Self::Run { run } | Self::Task { run, .. } => run,
        }
    }
}
