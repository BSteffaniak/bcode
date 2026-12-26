//! Portable harness identities, capabilities and semantic observations.
use crate::{
    HARNESS_SCHEMA_VERSION, HarnessContractError, MAX_HARNESS_ITEMS, MAX_HARNESS_PREVIEW_BYTES,
    MAX_HARNESS_TOOL_INPUT_BYTES, MAX_HARNESS_VENDOR_BYTES, bounded, id, text, wire,
};
use crate::{
    HarnessAuthBinding, HarnessCapabilities, HarnessCapability, HarnessInstance,
    HarnessInteraction, HarnessInteractionKind, HarnessObservation, HarnessObservationKind,
    HarnessPlacement, HarnessPreparedSession, HarnessResponse, HarnessResponseValue,
    HarnessSessionBinding, HarnessSessionTarget, HarnessSubmission, HarnessSupportLevel,
};

/// Reuse provider-auth custody rather than defining a second auth subsystem.
pub use bcode_provider_auth_models::managed::AuthCustodyMode as HarnessAuthCustody;

impl HarnessAuthBinding {
    /// Validate non-secret references. Does not read credentials or prove readiness.
    /// # Errors
    /// Returns an error for invalid or excessive identities.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.provider_id)?;
        id(&self.profile)?;
        id(&self.credential_namespace)
    }
}

impl HarnessInstance {
    /// Validate bounded instance references, not filesystem authority.
    /// # Errors
    /// Returns an error for invalid or excessive identity/config fields.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.instance_id)?;
        id(&self.plugin_id)?;
        text(&self.executable)?;
        if self.executable.trim().is_empty() {
            return Err(HarnessContractError::InvalidShape);
        }
        text(&self.config_namespace)?;
        if self.config_namespace.trim().is_empty() {
            return Err(HarnessContractError::InvalidShape);
        }
        self.auth.validate()
    }
}

impl HarnessSessionBinding {
    /// Validate compatibility and bounded identity.
    /// # Errors
    /// Rejects unknown versions, missing identities and generation zero.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.session_id)?;
        id(&self.instance_id)?;
        id(&self.native_session_id)?;
        id(&self.native_version)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        Ok(())
    }
    /// Check one inbound mutation against an already verified host binding.
    /// # Errors
    /// Returns wrong-owner or stale-generation errors, or those of [`Self::validate`]; never
    /// transfers authority.
    pub fn validate_owner(
        &self,
        session_id: &str,
        generation: u64,
    ) -> Result<(), HarnessContractError> {
        self.validate()?;
        if self.session_id != session_id {
            return Err(HarnessContractError::WrongOwner);
        }
        if self.generation != generation {
            return Err(HarnessContractError::StaleGeneration);
        }
        Ok(())
    }
}

impl HarnessPreparedSession {
    /// Validate bounded correlation fields without asserting native confirmation.
    /// # Errors
    /// Rejects invalid IDs, versions or generation zero.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.open_id)?;
        id(&self.session_id)?;
        id(&self.instance_id)?;
        id(&self.native_version)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        if let Some(selection) = &self.requested_native_session_id {
            id(selection)?;
        }
        Ok(())
    }
}

impl HarnessSessionTarget {
    /// Validate shape, not authority or process liveness.
    /// # Errors
    /// Rejects malformed target fields and unsupported confirmed binding versions.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        match self {
            Self::Prepared { session: value } => value.validate(),
            Self::Confirmed { session: value } => value.validate(),
        }
    }
    /// Canonical Bcode identity, independent of native identity confirmation.
    #[must_use]
    pub fn session_id(&self) -> &str {
        match self {
            Self::Prepared { session: value } => &value.session_id,
            Self::Confirmed { session: value } => &value.session_id,
        }
    }
    /// Explicit instance routing identity.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        match self {
            Self::Prepared { session: value } => &value.instance_id,
            Self::Confirmed { session: value } => &value.instance_id,
        }
    }
    /// Host ownership generation; never inferred from native process state.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        match self {
            Self::Prepared { session: value } => value.generation,
            Self::Confirmed { session: value } => value.generation,
        }
    }
    /// Validate exact session/generation correlation, not ownership authority.
    /// # Errors
    /// Rejects malformed targets, foreign sessions and stale generations.
    pub fn validate_owner(
        &self,
        session_id: &str,
        generation: u64,
    ) -> Result<(), HarnessContractError> {
        self.validate()?;
        if self.session_id() != session_id {
            return Err(HarnessContractError::WrongOwner);
        }
        if self.generation() != generation {
            return Err(HarnessContractError::StaleGeneration);
        }
        Ok(())
    }
    /// Check native-confirmation evidence against this retained routing target.
    /// Host must additionally verify native provenance before canonical promotion.
    /// # Errors
    /// Rejects malformed identifiers or bindings, and open, session, instance, native
    /// selection, version or generation contradictions.
    pub fn validate_confirmation(
        &self,
        open_id: &str,
        binding: &HarnessSessionBinding,
    ) -> Result<(), HarnessContractError> {
        id(open_id)?;
        binding.validate()?;
        self.validate_owner(&binding.session_id, binding.generation)?;
        if self.instance_id() != binding.instance_id {
            return Err(HarnessContractError::WrongOwner);
        }
        match self {
            Self::Prepared { session: value } => {
                if value.open_id != open_id
                    || value.native_version != binding.native_version
                    || value
                        .requested_native_session_id
                        .as_ref()
                        .is_some_and(|selection| selection != &binding.native_session_id)
                {
                    return Err(HarnessContractError::WrongOwner);
                }
            }
            Self::Confirmed { session: value } if value != binding => {
                return Err(HarnessContractError::WrongOwner);
            }
            Self::Confirmed { .. } => {}
        }
        Ok(())
    }
}

impl HarnessCapability {
    /// Explicitly unsupported capability with no constraints.
    ///
    /// The decoded default of capabilities added after a plugin was built, so an older
    /// inspection never advertises a newer control surface.
    #[must_use]
    pub const fn unsupported() -> Self {
        Self {
            support: HarnessSupportLevel::Unsupported,
            constraints: Vec::new(),
        }
    }

    fn validate(&self) -> Result<(), HarnessContractError> {
        if self.constraints.len() > MAX_HARNESS_ITEMS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        if self.support == HarnessSupportLevel::Constrained && self.constraints.is_empty() {
            return Err(HarnessContractError::InvalidShape);
        }
        for value in &self.constraints {
            text(value)?;
        }
        Ok(())
    }
}
impl HarnessCapabilities {
    /// Validate bounded capability descriptions.
    /// # Errors
    /// Returns an error for excessive or inconsistent declarations.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        for value in [
            &self.resume,
            &self.steering,
            &self.approval,
            &self.questions,
            &self.assistance,
            &self.interrupt,
            &self.authoritative_settlement,
            &self.background_continuation,
            &self.authentication,
            &self.model_switch,
            &self.permission_mode,
        ] {
            value.validate()?;
        }
        Ok(())
    }
}

impl HarnessSubmission {
    /// Validate bounded retained submission fields.
    /// # Errors
    /// Rejects malformed identities, generation zero and excessive text.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.submission_id)?;
        id(&self.attempt_id)?;
        id(&self.session_id)?;
        text(&self.text)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        if let HarnessPlacement::Steer {
            expected_native_turn_id,
        } = &self.placement
        {
            id(expected_native_turn_id)?;
        }
        Ok(())
    }
}

impl HarnessInteraction {
    /// Validate bounded interaction shape, including unique choices.
    /// # Errors
    /// Rejects invalid identity, generation, duplicate choices and excessive content.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.request_id)?;
        id(&self.session_id)?;
        text(&self.prompt)?;
        text(&self.scope)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        if let Some(name) = &self.tool_name {
            id(name)?;
        }
        if let Some(preview) = &self.input_preview {
            bounded(preview, MAX_HARNESS_PREVIEW_BYTES)?;
        }
        if self.choices.len() > MAX_HARNESS_ITEMS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen = std::collections::BTreeSet::new();
        for choice in &self.choices {
            id(&choice.choice_id)?;
            text(&choice.label)?;
            if let Some(description) = &choice.description {
                text(description)?;
            }
            if !seen.insert(&choice.choice_id) {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        Ok(())
    }
}
impl HarnessResponse {
    /// Validate shape against the exact outstanding interaction.
    /// # Errors
    /// Rejects invalid interactions or response identities, stale generations, mismatched
    /// requests, invalid choices, kind mismatch, excessive text and blank or excessive reasons.
    pub fn validate_for(
        &self,
        interaction: &HarnessInteraction,
    ) -> Result<(), HarnessContractError> {
        interaction.validate()?;
        id(&self.response_id)?;
        if self.session_id != interaction.session_id || self.request_id != interaction.request_id {
            return Err(HarnessContractError::WrongOwner);
        }
        if self.generation != interaction.generation {
            return Err(HarnessContractError::StaleGeneration);
        }
        match (&self.value, interaction.kind) {
            (HarnessResponseValue::Cancel, _) => Ok(()),
            (HarnessResponseValue::Approval { reason, .. }, HarnessInteractionKind::Approval) => {
                reason.as_deref().map_or(Ok(()), crate::reason)
            }
            (
                HarnessResponseValue::Assistance { text: value },
                HarnessInteractionKind::Assistance,
            ) => text(value),
            (
                HarnessResponseValue::Answer {
                    choice_id,
                    text: value,
                },
                HarnessInteractionKind::Question,
            ) => {
                text(value)?;
                if let Some(choice) = choice_id
                    && !interaction
                        .choices
                        .iter()
                        .any(|item| item.choice_id == *choice)
                {
                    return Err(HarnessContractError::InvalidShape);
                }
                Ok(())
            }
            _ => Err(HarnessContractError::InvalidShape),
        }
    }
}

impl HarnessObservation {
    /// Validate normalized semantic payload and bounded vendor detail.
    /// # Errors
    /// Returns an error for malformed or excessive content, generation zero, or an embedded
    /// interaction or binding that belongs to another session or generation.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.observation_id)?;
        id(&self.session_id)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        if self.native_correlations.len() > MAX_HARNESS_ITEMS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        for correlation in &self.native_correlations {
            id(correlation)?;
        }
        match &self.kind {
            HarnessObservationKind::Execution { event } => event.validate(),
            HarnessObservationKind::SubmissionAccepted {
                submission_id,
                attempt_id,
                native_turn_id,
            } => {
                id(submission_id)?;
                id(attempt_id)?;
                id(native_turn_id)
            }
            HarnessObservationKind::SubmissionConsumed {
                submission_id,
                attempt_id,
                native_frame_id,
            }
            | HarnessObservationKind::SubmissionResultObserved {
                submission_id,
                attempt_id,
                native_frame_id,
                ..
            } => {
                id(submission_id)?;
                id(attempt_id)?;
                id(native_frame_id)
            }
            HarnessObservationKind::BindingConfirmed { open_id, binding } => {
                id(open_id)?;
                binding.validate_owner(&self.session_id, self.generation)
            }
            HarnessObservationKind::Text { .. }
            | HarnessObservationKind::Reasoning { .. }
            | HarnessObservationKind::Tool { .. }
            | HarnessObservationKind::ToolResult { .. }
            | HarnessObservationKind::Usage { .. } => validate_display_kind(&self.kind),
            HarnessObservationKind::Result { text: value } => text(value),
            HarnessObservationKind::Subagent {
                native_agent_id,
                status,
            } => {
                id(native_agent_id)?;
                text(status)
            }
            HarnessObservationKind::Interaction { interaction } => {
                interaction.validate()?;
                if interaction.session_id != self.session_id
                    || interaction.generation != self.generation
                {
                    return Err(HarnessContractError::WrongOwner);
                }
                Ok(())
            }
            HarnessObservationKind::InteractionWithdrawn { request_id } => id(request_id),
            HarnessObservationKind::Status { .. } => Ok(()),
            HarnessObservationKind::Diagnostic { code, message } => {
                id(code)?;
                text(message)
            }
            HarnessObservationKind::Settlement { native_turn_id }
            | HarnessObservationKind::NativeTurnTerminal { native_turn_id, .. } => {
                id(native_turn_id)
            }
            HarnessObservationKind::Vendor { namespace, detail } => {
                id(namespace)?;
                wire(detail, MAX_HARNESS_VENDOR_BYTES)
            }
        }
    }
}

/// Bounds for untrusted native display observations (text, reasoning, tools, usage).
fn validate_display_kind(kind: &HarnessObservationKind) -> Result<(), HarnessContractError> {
    match kind {
        HarnessObservationKind::Text {
            text: value,
            segment_id,
        }
        | HarnessObservationKind::Reasoning {
            text: value,
            segment_id,
            ..
        } => {
            if let Some(segment) = segment_id {
                id(segment)?;
            }
            text(value)
        }
        HarnessObservationKind::Tool {
            native_tool_id,
            name,
            status,
            input_json,
        } => {
            id(native_tool_id)?;
            text(name)?;
            text(status)?;
            if let Some(input) = input_json {
                bounded(input, MAX_HARNESS_TOOL_INPUT_BYTES)?;
                serde_json::from_str::<serde::de::IgnoredAny>(input)
                    .map_err(|_| HarnessContractError::InvalidShape)?;
            }
            Ok(())
        }
        HarnessObservationKind::ToolResult {
            native_tool_id,
            output,
            ..
        } => {
            id(native_tool_id)?;
            text(output)
        }
        HarnessObservationKind::Usage { model, .. } => model.as_deref().map_or(Ok(()), id),
        _ => Ok(()),
    }
}
