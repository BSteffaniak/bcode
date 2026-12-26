//! Optional recovery evidence interface. Discovery and validation confer no authority.
//! Absence is unsupported; an ordinary `close` acknowledgement is never release evidence.

use crate::{
    HarnessContractError, HarnessRecoveryRequest, HarnessRecoveryRequestKind,
    MAX_HARNESS_WIRE_BYTES, id, wire,
};

/// Recovery envelope version. Unknown versions fail closed.
pub const HARNESS_RECOVERY_SCHEMA_VERSION: u16 = 1;

impl HarnessRecoveryRequestKind {
    /// Stable extension operation name.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::PrepareResume { .. } => "prepare_resume",
            Self::ReleaseTransport { .. } => "release_transport",
        }
    }
}

impl HarnessRecoveryRequest {
    /// Check compatibility, correlation and the selected instance before reading evidence.
    ///
    /// The open or control request carried by `kind` is not validated beyond its encoded size.
    /// # Errors
    /// Rejects unknown versions, malformed identities, invalid instances or excessive payloads.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_RECOVERY_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        self.instance.validate()?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}
