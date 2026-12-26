//! Ephemeral host/adapter managed-tool queue. This ordinary non-secret service never carries
//! credentials, ownership claims or grant payloads. Only daemon-selected dispatch may
//! bind it; it is not reachable through the native tool/service router.
use crate::{HarnessContractError, id, wire};
use crate::{ManagedToolQueueRequest, ManagedToolQueueScope};

/// Maximum requests drained per host poll and maximum outstanding native callbacks.
pub const MAX_MANAGED_TOOL_QUEUE: usize = 16;

impl ManagedToolQueueScope {
    /// Validate bounded correlation only.
    /// # Errors
    /// Rejects malformed identities or zero generation.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.session_id)?;
        id(&self.bridge_id)?;
        if self.generation == 0 {
            return Err(HarnessContractError::StaleGeneration);
        }
        Ok(())
    }
}

impl ManagedToolQueueRequest {
    /// Validate the scope and the encoded size; the response carried by `Complete` is not
    /// otherwise checked.
    /// # Errors
    /// Rejects malformed scope identities, zero generation and oversized messages.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        self.scope().validate()?;
        wire(self, crate::MAX_MANAGED_TOOL_MESSAGE_BYTES)
    }
    /// Exact bound correlation, not authority.
    #[must_use]
    pub const fn scope(&self) -> &ManagedToolQueueScope {
        match self {
            Self::Bind { scope }
            | Self::Drain { scope }
            | Self::Complete { scope, .. }
            | Self::Revoke { scope } => scope,
        }
    }
    /// Exact service operation name.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::Bind { .. } => "bind",
            Self::Drain { .. } => "drain",
            Self::Complete { .. } => "complete",
            Self::Revoke { .. } => "revoke",
        }
    }
}
