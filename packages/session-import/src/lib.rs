#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Contract types for session import provider plugins.

pub mod application;

/// The session-import contract generated from `bpdl/session-import.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_import.rs"));
}

/// Interface identity, operations and provider adapter of the generated contract.
pub use bpdl::session_import as contract;
pub use bpdl::session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, HistoryMessageMetadata,
    ImportFailure, ImportSourceInfo, ImportWarning, ImportableHistorySnapshot, ImportableSession,
    ImportableSessionEvent, ImportableSessionEventKind, ImportableSessionStatus,
    ImportableSessionSummary, ListImportSourcesResponse, LoadImportableSessionRequest,
    SessionImportProviderAdapter, SessionImportService, client,
};

/// Failure code of a provider asked to load a file without saying which of its sessions.
///
/// The message lists the sessions the file holds.
pub const SESSION_REQUIRED_CODE: &str = "session_required";

impl Default for DiscoverImportableSessionsRequest {
    /// Aggregate discovery over every registered provider, without diagnostics.
    fn default() -> Self {
        Self {
            source_id: None,
            working_directory: None,
            include_diagnostics: false,
        }
    }
}

impl ImportFailure {
    /// Create a provider failure.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl ImportWarning {
    /// Create a new import warning.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            count: None,
        }
    }

    /// Create a counted import warning.
    #[must_use]
    pub fn counted(code: impl Into<String>, message: impl Into<String>, count: u64) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            count: Some(count),
        }
    }
}
