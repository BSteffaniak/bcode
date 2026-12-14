#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Contract types for session import provider plugins.

pub mod application;

use serde::{Deserialize, Serialize};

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
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportSourceInfo, ImportWarning, ImportableSession, ImportableSessionEvent,
    ImportableSessionEventKind, ImportableSessionStatus, ImportableSessionSummary,
    ListImportSourcesResponse, LoadImportableSessionRequest, SessionImportProviderAdapter,
    SessionImportService, client,
};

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

/// A complete normalized remote revision returned by a history adapter.
///
/// Version 1 is independent of the one-shot session-import interface. Consumers
/// must reject unsupported versions before publication. This payload does not
/// attest remote account scope: the host must establish that separately before
/// associating the revision with a canonical session. Source identifiers are
/// opaque and must not be converted into website URLs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportableHistorySnapshot {
    /// Payload compatibility version (currently 1).
    pub schema_version: u32,
    /// API conversation identity within a separately verified remote scope.
    pub conversation_id: String,
    /// Source title, not trusted instructions.
    pub title: Option<String>,
    /// Selected source graph leaf; events follow this ancestry only.
    pub selected_node: String,
    /// Adapter-defined versioned identity of the normalized revision.
    pub revision_id: String,
    /// Complete selected-branch historical events, never executable authority.
    /// V1 remote history accepts only user/assistant text events. Tools and privileged
    /// source roles must be represented as labelled historical text with source metadata,
    /// not operational tool, agent, model, compaction, reasoning or usage events.
    pub events: Vec<ImportableSessionEvent>,
    /// Source message metadata keyed by the event's external node identity.
    /// Values describe untrusted history, never local model/tool routing.
    #[serde(default)]
    pub message_metadata: std::collections::BTreeMap<String, HistoryMessageMetadata>,
    /// Fidelity limitations that must remain visible with the imported content.
    pub warnings: Vec<ImportWarning>,
}

/// Portable source labels retained without granting executable authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessageMetadata {
    /// Original message identity, which may differ from its graph node identity.
    pub message_id: Option<String>,
    /// Source model label, not a locally resolved model selection.
    pub model: Option<String>,
    /// Original source role, not a trusted instruction role.
    pub role: String,
    /// Historical author or tool label.
    pub author: Option<String>,
    /// Historical destination, never a local routing instruction.
    pub recipient: Option<String>,
    /// Source content discriminator, not a claim of attachment preservation.
    pub content_type: Option<String>,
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
