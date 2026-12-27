//! Typed import discovery and explicit canonical import operations.

use std::{future::Future, path::PathBuf};

/// Explicit import destination context; paths are hints checked by the owning host.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApplicationImportRequest {
    /// Exact enabled import source.
    pub source_id: String,
    /// Exact source-owned session identity.
    pub external_session_id: String,
    /// Explicit fallback workspace for imported history.
    pub working_directory: PathBuf,
}

/// Canonical import receipt with source-owned warnings, never a transient rendering state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ApplicationImportResult {
    /// Verified canonical session summary.
    pub session: bcode_session_models::SessionSummary,
    /// Normalized source warnings, or what to know about an earlier import of the session.
    pub warnings: Vec<crate::ImportWarning>,
}

/// Secret-safe import failure; callers must inspect canonical state before retrying mutations.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportApplicationFailure {
    /// Extensible diagnostic category.
    pub code: String,
    /// Normalized public diagnostic.
    pub message: String,
}

/// Import access through the existing source routing and canonical import owners.
pub trait ImportApplication: Sync {
    /// Discover source metadata without importing history.
    ///
    /// Disabled sources are omitted, so the list is empty when import is disabled.
    ///
    /// # Errors
    ///
    /// Fails when the host is shutting down or cannot be reached, a provider cannot list its
    /// sources, source ownership is invalid or ambiguous, or the response exceeds its limit.
    fn import_sources(
        &self,
    ) -> impl Future<Output = Result<crate::ListImportSourcesResponse, ImportApplicationFailure>> + Send;
    /// Discover importable sessions from the requested source, or from every enabled source
    /// when the request names none.
    ///
    /// The result is size-limited and not paginated: if not all sessions fit, the oldest are left
    /// out, which is reported only when the request includes diagnostics. When the request names
    /// no source, one whose discovery fails is reported by a row with the status `Unavailable`,
    /// even without diagnostics.
    ///
    /// # Errors
    ///
    /// Fails in the cases listed for [`Self::import_sources`], and when the requested source ID
    /// is malformed, unknown or disabled, its discovery fails, or a provider returns a source it
    /// does not own.
    fn discover_importable_sessions(
        &self,
        request: crate::DiscoverImportableSessionsRequest,
    ) -> impl Future<
        Output = Result<crate::DiscoverImportableSessionsResponse, ImportApplicationFailure>,
    > + Send;
    /// Read source-owned import material without making it canonical implicitly.
    ///
    /// # Errors
    ///
    /// Fails in the cases listed for [`Self::import_sources`], and when a request field is
    /// empty, the source is unknown or disabled, or its provider cannot load the session.
    fn load_importable_session(
        &self,
        request: crate::LoadImportableSessionRequest,
    ) -> impl Future<Output = Result<crate::ImportableSession, ImportApplicationFailure>> + Send;
    /// Explicitly import through canonical identity, collision and ownership checks.
    ///
    /// Only a session that its source lists as available can be imported. That includes one that
    /// the size limit left out of [`Self::discover_importable_sessions`]. An already imported one
    /// is returned without reloading its source.
    ///
    /// # Errors
    ///
    /// Fails when the host is shutting down or cannot be reached, the working directory is not
    /// absolute, import is disabled, the source or session cannot be found, or loading or
    /// creating the session fails. It can also fail after the session was imported, if that
    /// session cannot be read at the selected location or is active for an incompatible client.
    /// A failure while creating the session leaves none behind.
    fn import_session(
        &self,
        request: ApplicationImportRequest,
    ) -> impl Future<Output = Result<ApplicationImportResult, ImportApplicationFailure>> + Send;
}

impl From<crate::ImportFailure> for ImportApplicationFailure {
    fn from(failure: crate::ImportFailure) -> Self {
        Self {
            code: failure.code,
            message: failure.message,
        }
    }
}
