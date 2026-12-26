//! Optional native installation discovery. Candidates are observations, not configuration writes.
use crate::{
    HARNESS_SCHEMA_VERSION, HarnessAuthCustody, HarnessContractError, MAX_HARNESS_WIRE_BYTES, id,
    text, wire,
};
use crate::{
    HarnessCandidateExecutableIdentity, HarnessCandidatesRequest, HarnessCandidatesResponse,
    HarnessCandidatesResponseKind, HarnessInstallationCandidate, HarnessPrepareCandidateRequest,
    HarnessPrepareCandidateResponse, HarnessPrepareCandidateResponseKind,
};
use std::collections::BTreeSet;

/// Upper bound; incompleteness must be reported rather than silently called complete.
pub const MAX_HARNESS_CANDIDATES: usize = 8;

impl HarnessCandidatesRequest {
    /// Check compatibility and correlation before inspection.
    /// # Errors
    /// Rejects unknown versions, malformed identities or excessive payloads.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessCandidateExecutableIdentity {
    /// The path a configured instance invokes: the search-path entry when known, otherwise the
    /// canonical file.
    #[must_use]
    pub fn invocation(&self) -> &str {
        self.invocation_path
            .as_deref()
            .unwrap_or(&self.canonical_path)
    }
}

impl HarnessInstallationCandidate {
    /// Validate bounded nonsecret metadata; not filesystem or execution authority.
    /// # Errors
    /// Rejects malformed fields and non-native custody.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.plugin_id)?;
        id(&self.native_version)?;
        text(&self.executable.canonical_path)?;
        text(&self.config_namespace)?;
        if self.executable.canonical_path.trim().is_empty()
            || self.config_namespace.trim().is_empty()
            || self.custody != HarnessAuthCustody::NativeManaged
        {
            return Err(HarnessContractError::InvalidShape);
        }
        if let Some(key) = &self.executable.file_key {
            id(key)?;
        }
        if let Some(sign_in) = &self.sign_in {
            id(sign_in)?;
        }
        if let Some(path) = &self.executable.invocation_path {
            text(path)?;
            if !std::path::Path::new(path).is_absolute() {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        Ok(())
    }
}

impl HarnessCandidatesResponse {
    /// Validate exact request/producer correlation, bounds and duplicate executable identities.
    /// # Errors
    /// Rejects unknown versions, mismatches, duplicate executables, malformed metadata and
    /// excessive payloads.
    pub fn validate_for(
        &self,
        request: &HarnessCandidatesRequest,
        plugin_id: &str,
    ) -> Result<(), HarnessContractError> {
        request.validate()?;
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.plugin_id)?;
        if self.request_id != request.request_id || self.plugin_id != plugin_id {
            return Err(HarnessContractError::WrongOwner);
        }
        if let HarnessCandidatesResponseKind::Candidates { candidates, .. } = &self.kind {
            if candidates.len() > MAX_HARNESS_CANDIDATES {
                return Err(HarnessContractError::BoundsExceeded);
            }
            let mut unique = BTreeSet::new();
            for candidate in candidates {
                candidate.validate()?;
                if candidate.plugin_id != self.plugin_id
                    || !unique.insert(&candidate.executable.canonical_path)
                {
                    return Err(HarnessContractError::WrongOwner);
                }
            }
        }
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessPrepareCandidateRequest {
    /// Check compatibility, bounded identity and candidate metadata before reinspection.
    /// # Errors
    /// Unknown versions, invalid fields or excessive payloads.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        id(&self.instance_id)?;
        self.candidate.validate()?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessPrepareCandidateResponse {
    /// Validate correlation and unchanged candidate/instance selection before presenting.
    /// # Errors
    /// Unknown versions, mismatched selection, malformed settings or oversized payloads.
    pub fn validate_for(
        &self,
        request: &HarnessPrepareCandidateRequest,
        plugin_id: &str,
    ) -> Result<(), HarnessContractError> {
        request.validate()?;
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        if self.request_id != request.request_id
            || self.plugin_id != plugin_id
            || request.candidate.plugin_id != plugin_id
        {
            return Err(HarnessContractError::WrongOwner);
        }
        if let HarnessPrepareCandidateResponseKind::Prepared { response: prepared } = &self.kind {
            prepared.instance.validate()?;
            if prepared.candidate != request.candidate
                || prepared.instance.instance_id != request.instance_id
                || prepared.instance.plugin_id != plugin_id
                || prepared.instance.executable != request.candidate.executable.invocation()
                || prepared.instance.config_namespace != request.candidate.config_namespace
                || prepared.instance.auth.custody != HarnessAuthCustody::NativeManaged
                || !prepared.adapter_settings.is_object()
            {
                return Err(HarnessContractError::WrongOwner);
            }
            wire(&prepared.adapter_settings, crate::MAX_HARNESS_TEXT_BYTES)?;
        }
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidates_require_exact_request_and_producer() {
        let request = HarnessCandidatesRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "inspect-1".into(),
        };
        let mut response = HarnessCandidatesResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            plugin_id: "native-plugin".into(),
            kind: HarnessCandidatesResponseKind::Candidates {
                candidates: Vec::new(),
                complete: false,
            },
        };
        assert!(response.validate_for(&request, "native-plugin").is_ok());
        assert!(response.validate_for(&request, "other-plugin").is_err());
        response.request_id = "other-inspection".into();
        assert!(response.validate_for(&request, "native-plugin").is_err());
    }
}
