//! Transient, plugin-owned advisory session categorization labels.
//!
//! The provider contract (`session-categorization/v1`) is declared in the plugin SDK's
//! `bpdl/session-categorization.bpdl`. This crate keeps the bounds hosts apply to its input
//! and the labels the daemon retains in memory and reports to clients.

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 source bytes supplied transiently to the plugin.
pub const MAX_CATEGORIZATION_SOURCE_BYTES: usize = 8192;
/// Maximum encoded service request, allowing escaping of the bounded source.
pub const MAX_CATEGORIZATION_REQUEST_BYTES: usize = 6 * MAX_CATEGORIZATION_SOURCE_BYTES + 1024;

/// Advisory model labels, not task, permission, authority, or completion state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCategorization {
    /// Source activation sequence.
    pub source_sequence: u64,
    /// Fixed-vocabulary task label supplied by the plugin.
    pub task: String,
    /// Fixed-vocabulary domain label supplied by the plugin.
    pub domain: String,
}
