//! Versioned bounded service envelopes. Auth payloads are ephemeral and trace-exempt.
use crate::{
    HARNESS_SCHEMA_VERSION, HarnessCompleteness, HarnessContractError, HarnessInstance,
    HarnessObservationKind, HarnessPlacement, HarnessReceipt, HarnessResponseValue,
    HarnessSessionBinding, HarnessSessionTarget, MAX_HARNESS_OBSERVATIONS, MAX_HARNESS_WIRE_BYTES,
    id, text, wire,
};
use crate::{
    HarnessAssistanceGrant, HarnessContext, HarnessControlRequest, HarnessObservationPage,
    HarnessObserveRequest, HarnessOpenRequest, HarnessOperation, HarnessReconcileRequest,
    HarnessReconciliation, HarnessRequest, HarnessRequestKind, HarnessServiceResponse,
    HarnessServiceResponseKind, HarnessSessionSetting,
};
use bcode_provider_auth_models::managed::ManagedAuthStatus;

impl HarnessOperation {
    /// Stable service ABI operation name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Open => "open",
            Self::Submit => "submit",
            Self::Observe => "observe",
            Self::Respond => "respond",
            Self::Interrupt => "interrupt",
            Self::Configure => "configure",
            Self::Close => "close",
            Self::Reconcile => "reconcile",
            Self::AuthStatus => "auth_status",
            Self::AuthBegin => "auth_begin",
            Self::AuthContinue => "auth_continue",
            Self::AuthCancel => "auth_cancel",
        }
    }
    /// Login flow calls (begin, continue and cancel) must bypass ordinary request/event
    /// tracing; this is `false` for `AuthStatus`.
    #[must_use]
    pub const fn is_sensitive(self) -> bool {
        matches!(
            self,
            Self::AuthBegin | Self::AuthContinue | Self::AuthCancel
        )
    }
}

impl HarnessAssistanceGrant {
    /// Check bounded identities, distinct sessions and nonzero generations.
    /// Does not authorize assistance or prove current ownership/policy.
    /// # Errors
    /// Rejects malformed identities, empty/excessive scope and invalid relationships.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.admission_id)?;
        id(&self.child_session_id)?;
        id(&self.parent_session_id)?;
        text(&self.scope)?;
        if self.child_generation == 0
            || self.parent_generation == 0
            || self.child_session_id == self.parent_session_id
            || self.scope.trim().is_empty()
        {
            return Err(HarnessContractError::InvalidShape);
        }
        Ok(())
    }

    /// Check correlation with the exact child open request; never grants authority.
    /// # Errors
    /// Rejects malformed grants, mismatched child identity or stale generation.
    pub fn validate_for(&self, open: &HarnessOpenRequest) -> Result<(), HarnessContractError> {
        self.validate()?;
        if self.child_session_id != open.session_id {
            return Err(HarnessContractError::WrongOwner);
        }
        if self.child_generation != open.generation {
            return Err(HarnessContractError::StaleGeneration);
        }
        Ok(())
    }
}

impl HarnessContext {
    /// Validate bounded, non-blank instruction text.
    ///
    /// # Errors
    /// * Returns [`HarnessContractError::BoundsExceeded`] when the text is too long.
    /// * Returns [`HarnessContractError::InvalidShape`] when the text is blank.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.text.len() > crate::MAX_HARNESS_TEXT_BYTES {
            return Err(HarnessContractError::BoundsExceeded);
        }
        if self.text.trim().is_empty() {
            return Err(HarnessContractError::InvalidShape);
        }
        Ok(())
    }
}

impl HarnessOpenRequest {
    /// Validate bounded open-request shape, identities, and bridged tool advertisements.
    ///
    /// Does not verify instance-specific ownership of `resume`; use [`validate_open_request`]
    /// when validating against a concrete [`HarnessInstance`].
    ///
    /// # Errors
    /// * Returns [`HarnessContractError::InvalidIdentity`] for malformed identifiers.
    /// * Returns [`HarnessContractError::BoundsExceeded`] when text, advertisement count,
    ///   or total wire size exceeds contract bounds.
    /// * Returns [`HarnessContractError::InvalidShape`] for zero generation, blank working
    ///   directory, malformed assistance grants, non-object tool input schemas, duplicate
    ///   canonical/wire tool names, or blank context text.
    /// * Returns [`HarnessContractError::UnsupportedVersion`] when `resume` has an unknown
    ///   schema version.
    /// * Returns [`HarnessContractError::WrongOwner`] or
    ///   [`HarnessContractError::StaleGeneration`] when `resume` or `parent_assistance`
    ///   conflicts with this open request.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        id(&self.open_id)?;
        id(&self.session_id)?;
        text(&self.working_directory)?;
        if self.generation == 0 || self.working_directory.trim().is_empty() {
            return Err(HarnessContractError::InvalidShape);
        }
        if let Some(binding) = &self.resume {
            binding.validate_owner(&self.session_id, self.generation)?;
        }
        if let Some(grant) = &self.parent_assistance {
            grant.validate_for(self)?;
        }
        if self.bridged_tools.len() > crate::MAX_BRIDGED_TOOL_ADVERTISEMENTS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen_canonical = std::collections::BTreeSet::new();
        let mut seen_wire = std::collections::BTreeSet::new();
        for tool in &self.bridged_tools {
            tool.validate()?;
            if !seen_canonical.insert(tool.canonical_name.as_str())
                || !seen_wire.insert(tool.wire_name.as_str())
            {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        if let Some(context) = &self.context {
            context.validate()?;
        }
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessSessionSetting {
    /// Validate bounded setting shape, not native availability.
    /// # Errors
    /// Rejects malformed model identities.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        match self {
            Self::Model { model_id } => id(model_id),
            Self::PermissionMode { .. } => Ok(()),
        }
    }
}

impl HarnessRequestKind {
    /// Retained mutation identity of a control request answered by `Acknowledged`.
    ///
    /// `None` for operations that are not interrupt, close or configure.
    #[must_use]
    pub fn control_mutation_id(&self) -> Option<&str> {
        match self {
            Self::Interrupt { request: value } | Self::Close { request: value } => {
                Some(&value.mutation_id)
            }
            Self::Configure { request: value } => Some(&value.mutation_id),
            _ => None,
        }
    }

    /// Exact operation corresponding to the typed request variant.
    #[must_use]
    pub const fn operation(&self) -> HarnessOperation {
        match self {
            Self::Inspect => HarnessOperation::Inspect,
            Self::Open { .. } => HarnessOperation::Open,
            Self::Submit { .. } => HarnessOperation::Submit,
            Self::Observe { .. } => HarnessOperation::Observe,
            Self::Respond { .. } => HarnessOperation::Respond,
            Self::Interrupt { .. } => HarnessOperation::Interrupt,
            Self::Configure { .. } => HarnessOperation::Configure,
            Self::Close { .. } => HarnessOperation::Close,
            Self::Reconcile { .. } => HarnessOperation::Reconcile,
            Self::AuthStatus { .. } => HarnessOperation::AuthStatus,
            Self::AuthBegin { .. } => HarnessOperation::AuthBegin,
            Self::AuthContinue { .. } => HarnessOperation::AuthContinue,
            Self::AuthCancel { .. } => HarnessOperation::AuthCancel,
        }
    }
}
impl HarnessRequest {
    /// Validate size, compatibility, identity and internal ownership consistency.
    ///
    /// An observe request needs a `limit` from 1 to [`MAX_HARNESS_OBSERVATIONS`] and a
    /// `wait_millis` of at most 30000. A `respond` answer is not checked against its
    /// interaction; see [`crate::HarnessResponse::validate_for`].
    /// # Errors
    /// Rejects unknown versions, invalid shape/identity, wrong owners, stale generations and
    /// excessive payloads.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        self.instance.validate()?;
        match &self.kind {
            HarnessRequestKind::Open { request: value } => {
                validate_open_request(value, &self.instance)?;
            }
            HarnessRequestKind::Submit { target, submission } => {
                submission.validate()?;
                target.validate_owner(&submission.session_id, submission.generation)?;
                validate_target_instance(target, &self.instance)?;
                if matches!(target, HarnessSessionTarget::Prepared { .. })
                    && !matches!(submission.placement, HarnessPlacement::NextTurn)
                {
                    return Err(HarnessContractError::InvalidShape);
                }
            }
            HarnessRequestKind::Observe { request: value } => {
                validate_observe(value, &self.instance)?;
            }
            HarnessRequestKind::Respond { target, response } => {
                id(&response.response_id)?;
                id(&response.request_id)?;
                target.validate_owner(&response.session_id, response.generation)?;
                validate_target_instance(target, &self.instance)?;
                validate_response_value(&response.value)?;
                // Plugin must also validate_for the exact outstanding interaction.
            }
            HarnessRequestKind::Interrupt { request: value }
            | HarnessRequestKind::Close { request: value } => {
                validate_control(value, &self.instance)?;
            }
            HarnessRequestKind::Configure { request: value } => {
                id(&value.mutation_id)?;
                validate_target_instance(&value.target, &self.instance)?;
                value.setting.validate()?;
            }
            HarnessRequestKind::Reconcile { request: value } => {
                id(&value.session_id)?;
                if value.generation == 0
                    || value.submission_id.is_some() != value.attempt_id.is_some()
                {
                    return Err(HarnessContractError::InvalidShape);
                }
                for identity in [&value.open_id, &value.submission_id, &value.attempt_id]
                    .into_iter()
                    .flatten()
                {
                    id(identity)?;
                }
                if let Some(binding) = &value.binding {
                    binding.validate_owner(&value.session_id, value.generation)?;
                    if binding.instance_id != self.instance.instance_id {
                        return Err(HarnessContractError::WrongOwner);
                    }
                }
            }
            HarnessRequestKind::AuthBegin { request: value }
            | HarnessRequestKind::AuthContinue { request: value }
            | HarnessRequestKind::AuthCancel { request: value } => {
                id(&value.flow_id)?;
                id(&value.method_id)?;
                if let Some(input) = &value.input
                    && (!matches!(self.kind, HarnessRequestKind::AuthContinue { .. })
                        || !input.is_valid())
                {
                    return Err(HarnessContractError::InvalidShape);
                }
            }
            HarnessRequestKind::Inspect | HarnessRequestKind::AuthStatus { .. } => {}
        }
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessObservationPage {
    /// Validate optional retention, hydration requests, non-atomic inventory progress, live
    /// updates, whole approval inputs, native calls and the page's encoded size.
    /// # Errors
    /// Rejects excessive/duplicate requests, malformed metadata or live updates, approval inputs
    /// that are excessive or belong to no approval of the page, excessive or repeated native
    /// calls, mismatched
    /// digest, observations that cannot be digested when `retention` is present, or an
    /// oversized page.
    pub fn validate_retention(&self) -> Result<(), HarnessContractError> {
        if let Some(retention) = &self.retention {
            retention.validate()?;
            if retention.observations_digest
                != crate::harness_observations_digest(&self.observations)?
            {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        if self.hydration_requests.len() > crate::MAX_HARNESS_ITEMS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen = std::collections::BTreeSet::new();
        for request in &self.hydration_requests {
            request.validate()?;
            if !seen.insert(&request.request_id) {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        if let Some(inventory) = &self.inventory_page {
            inventory.validate()?;
        }
        crate::validate_live_updates(&self.live)?;
        self.validate_approval_inputs()?;
        self.validate_native_calls()?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }

    /// Native calls are bounded together and have identities of their own.
    fn validate_native_calls(&self) -> Result<(), HarnessContractError> {
        if self.native_calls.len() > crate::MAX_HARNESS_NATIVE_CALLS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut bytes = 0_usize;
        for call in &self.native_calls {
            id(&call.call_id)?;
            id(&call.tool_name)?;
            bytes = bytes.saturating_add(call.input_json.len());
            if !seen.insert(&call.call_id) {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        if bytes > crate::MAX_HARNESS_NATIVE_CALL_BYTES {
            return Err(HarnessContractError::BoundsExceeded);
        }
        Ok(())
    }

    /// Whole approval inputs are bounded together, and each belongs to one approval of this page.
    fn validate_approval_inputs(&self) -> Result<(), HarnessContractError> {
        let bytes = self.approval_inputs.iter().fold(0_usize, |sum, input| {
            sum.saturating_add(input.input_json.len())
        });
        if self.approval_inputs.len() > crate::MAX_HARNESS_ITEMS
            || bytes > crate::MAX_HARNESS_APPROVAL_INPUT_BYTES
        {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen = std::collections::BTreeSet::new();
        for input in &self.approval_inputs {
            let approval = self.observations.iter().any(|observation| {
                matches!(
                    &observation.kind,
                    HarnessObservationKind::Interaction { interaction }
                        if interaction.kind == crate::HarnessInteractionKind::Approval
                            && interaction.request_id == input.request_id
                )
            });
            if !approval || !seen.insert(&input.request_id) {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        Ok(())
    }
}

impl HarnessServiceResponse {
    /// Validate bounded data and compatibility independent of a pending request.
    ///
    /// The `admission` evidence of an auth status is not checked beyond its encoded size.
    /// # Errors
    /// Rejects unknown versions, invalid identities or shapes, inconsistent embedded evidence
    /// and excessive pages/payloads.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        match &self.kind {
            HarnessServiceResponseKind::Inspection { response: value } => {
                id(&value.native_version)?;
                text(&value.executable_identity)?;
                text(&value.config_namespace)?;
                value.capabilities.validate()?;
            }
            HarnessServiceResponseKind::Prepared { response: value } => value.validate()?,
            HarnessServiceResponseKind::Opened { response: value } => value.validate()?,
            HarnessServiceResponseKind::Receipt { response: value } => validate_receipt(value)?,
            HarnessServiceResponseKind::Observations { response: value } => {
                value.validate_retention()?;
                if value.observations.len() > MAX_HARNESS_OBSERVATIONS {
                    return Err(HarnessContractError::BoundsExceeded);
                }
                let mut seen = std::collections::BTreeSet::new();
                for observation in &value.observations {
                    observation.validate()?;
                    if !seen.insert(&observation.observation_id) {
                        return Err(HarnessContractError::InvalidShape);
                    }
                }
                if let Some(cursor) = &value.next_after {
                    id(cursor)?;
                }
            }
            HarnessServiceResponseKind::Acknowledged { mutation_id } => id(mutation_id)?,
            HarnessServiceResponseKind::Reconciled {
                response:
                    HarnessReconciliation::Known {
                        binding, receipt, ..
                    },
            } => {
                binding.validate()?;
                if let Some(receipt) = receipt {
                    validate_receipt(receipt)?;
                    binding.validate_owner(&receipt.session_id, receipt.generation)?;
                }
            }
            HarnessServiceResponseKind::Reconciled {
                response:
                    HarnessReconciliation::KnownPrepared {
                        prepared, receipt, ..
                    },
            } => {
                prepared.validate()?;
                if let Some(receipt) = receipt {
                    validate_receipt(receipt)?;
                    HarnessSessionTarget::Prepared {
                        session: prepared.clone(),
                    }
                    .validate_owner(&receipt.session_id, receipt.generation)?;
                }
            }
            HarnessServiceResponseKind::AuthStatus {
                response: value, ..
            } => validate_auth_status(value)?,
            HarnessServiceResponseKind::AuthStep { response: value } => {
                id(&value.flow_id)?;
                validate_auth_status(&value.status)?;
                if let Some(interaction) = &value.interaction
                    && (value.complete || !interaction.is_valid())
                {
                    return Err(HarnessContractError::InvalidShape);
                }
            }
            HarnessServiceResponseKind::Reconciled { .. }
            | HarnessServiceResponseKind::Failure { .. } => {}
        }
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
    /// Validate reply against exact request, including page size, generation and mutation IDs.
    /// # Errors
    /// Rejects an invalid request or response, and mismatched operation/correlation, owner,
    /// generation or response family.
    pub fn validate_for(&self, request: &HarnessRequest) -> Result<(), HarnessContractError> {
        request.validate()?;
        self.validate()?;
        if self.request_id != request.request_id || self.operation != request.kind.operation() {
            return Err(HarnessContractError::OperationMismatch);
        }
        if matches!(self.kind, HarnessServiceResponseKind::Failure { .. }) {
            return Ok(());
        }
        match (&request.kind, &self.kind) {
            (
                HarnessRequestKind::Inspect,
                HarnessServiceResponseKind::Inspection { response: value },
            ) => {
                if value.config_namespace != request.instance.config_namespace {
                    return Err(HarnessContractError::WrongOwner);
                }
            }
            (
                HarnessRequestKind::Open { request: open },
                HarnessServiceResponseKind::Prepared { .. }
                | HarnessServiceResponseKind::Opened { .. },
            ) => validate_open_reply(&self.kind, open, &request.instance)?,
            (
                HarnessRequestKind::Submit { submission, .. },
                HarnessServiceResponseKind::Receipt { response: receipt },
            ) => {
                if receipt.session_id != submission.session_id
                    || receipt.submission_id != submission.submission_id
                    || receipt.attempt_id != submission.attempt_id
                {
                    return Err(HarnessContractError::WrongOwner);
                }
                if receipt.generation != submission.generation {
                    return Err(HarnessContractError::StaleGeneration);
                }
            }
            (
                HarnessRequestKind::Observe { request: observe },
                HarnessServiceResponseKind::Observations { response: page },
            ) => validate_observation_page_for(page, observe)?,
            (
                HarnessRequestKind::Respond { response, .. },
                HarnessServiceResponseKind::Acknowledged { mutation_id },
            ) => {
                if *mutation_id != response.response_id {
                    return Err(HarnessContractError::WrongOwner);
                }
            }
            (kind, HarnessServiceResponseKind::Acknowledged { mutation_id })
                if kind.control_mutation_id().is_some() =>
            {
                if kind.control_mutation_id() != Some(mutation_id.as_str()) {
                    return Err(HarnessContractError::WrongOwner);
                }
            }
            (
                HarnessRequestKind::Reconcile { request: value },
                HarnessServiceResponseKind::Reconciled { response: result },
            ) => validate_reconciliation_for(result, value, &request.instance)?,
            (
                HarnessRequestKind::AuthStatus { .. },
                HarnessServiceResponseKind::AuthStatus {
                    response: status, ..
                },
            ) => validate_auth_owner(status, request)?,
            (
                HarnessRequestKind::AuthBegin { request: value }
                | HarnessRequestKind::AuthContinue { request: value }
                | HarnessRequestKind::AuthCancel { request: value },
                HarnessServiceResponseKind::AuthStep { response: step },
            ) => {
                if step.flow_id != value.flow_id {
                    return Err(HarnessContractError::WrongOwner);
                }
                validate_auth_owner(&step.status, request)?;
            }
            _ => return Err(HarnessContractError::OperationMismatch),
        }
        Ok(())
    }
}
/// Validate the bounded Open envelope against its exact native instance.
///
/// # Errors
/// Rejects invalid identities, working directories, generations, resume bindings, assistance
/// grants, tool advertisements, context or oversized requests. The instance itself is not
/// validated.
pub fn validate_open_request(
    value: &HarnessOpenRequest,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    value.validate()?;
    if let Some(binding) = &value.resume
        && binding.instance_id != instance.instance_id
    {
        return Err(HarnessContractError::WrongOwner);
    }
    Ok(())
}

fn validate_observation_page_for(
    page: &HarnessObservationPage,
    observe: &HarnessObserveRequest,
) -> Result<(), HarnessContractError> {
    if let Some(context) = &observe.retention {
        // A page that transfers nothing (an idle wait or a live-only streaming window) needs
        // no post-commit acknowledgment, so it may omit retention even after an acknowledged
        // predecessor. Any page carrying evidence, requests or a gap must stay retained.
        let transfers = !page.observations.is_empty()
            || !page.hydration_requests.is_empty()
            || page.completeness == HarnessCompleteness::Gap;
        match &page.retention {
            Some(retention) if retention.connection_id != context.connection_id => {
                return Err(HarnessContractError::WrongOwner);
            }
            None if transfers => return Err(HarnessContractError::InvalidShape),
            _ => {}
        }
    }
    if page.observations.len() > usize::from(observe.limit) {
        return Err(HarnessContractError::BoundsExceeded);
    }
    // A page carrying observations must advance the cursor. One carrying none (an idle wait
    // or a live-only streaming window) may echo the request cursor: the canonical cursor is
    // reduced from `next_after`, so omitting it would rewind observation to the start.
    if !page.observations.is_empty()
        && page.next_after.is_some()
        && page.next_after == observe.after
    {
        return Err(HarnessContractError::InvalidShape);
    }
    let mut confirmation: Option<&HarnessSessionBinding> = None;
    for value in &page.observations {
        observe
            .target
            .validate_owner(&value.session_id, value.generation)?;
        if let HarnessObservationKind::BindingConfirmed { open_id, binding } = &value.kind {
            observe.target.validate_confirmation(open_id, binding)?;
            if confirmation.is_some_and(|previous| previous != binding) {
                return Err(HarnessContractError::WrongOwner);
            }
            confirmation = Some(binding);
        }
    }
    Ok(())
}

fn validate_reconciliation_for(
    result: &HarnessReconciliation,
    value: &HarnessReconcileRequest,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    let receipt = match result {
        HarnessReconciliation::Known {
            binding, receipt, ..
        } => {
            binding.validate_owner(&value.session_id, value.generation)?;
            if binding.instance_id != instance.instance_id
                || value
                    .binding
                    .as_ref()
                    .is_some_and(|expected| expected != binding)
            {
                return Err(HarnessContractError::WrongOwner);
            }
            receipt.as_ref()
        }
        HarnessReconciliation::KnownPrepared {
            prepared, receipt, ..
        } => {
            if value.binding.is_some() {
                return Err(HarnessContractError::InvalidShape);
            }
            let target = HarnessSessionTarget::Prepared {
                session: prepared.clone(),
            };
            target.validate_owner(&value.session_id, value.generation)?;
            validate_target_instance(&target, instance)?;
            if value.open_id.as_ref() != Some(&prepared.open_id) {
                return Err(HarnessContractError::WrongOwner);
            }
            receipt.as_ref()
        }
        HarnessReconciliation::Uncertain | HarnessReconciliation::NotApplied => None,
    };
    if let Some(receipt) = receipt
        && (value.submission_id.as_ref() != Some(&receipt.submission_id)
            || value.attempt_id.as_ref() != Some(&receipt.attempt_id))
    {
        return Err(HarnessContractError::WrongOwner);
    }
    Ok(())
}

fn validate_open_reply(
    kind: &HarnessServiceResponseKind,
    open: &HarnessOpenRequest,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    match kind {
        HarnessServiceResponseKind::Prepared { response: prepared } => {
            if open.resume.is_some() {
                return Err(HarnessContractError::InvalidShape);
            }
            HarnessSessionTarget::Prepared {
                session: prepared.clone(),
            }
            .validate_owner(&open.session_id, open.generation)?;
            if prepared.open_id != open.open_id || prepared.instance_id != instance.instance_id {
                return Err(HarnessContractError::WrongOwner);
            }
        }
        HarnessServiceResponseKind::Opened { response: binding } => {
            binding.validate_owner(&open.session_id, open.generation)?;
            if binding.instance_id != instance.instance_id
                || open
                    .resume
                    .as_ref()
                    .is_some_and(|expected| expected != binding)
            {
                return Err(HarnessContractError::WrongOwner);
            }
        }
        _ => return Err(HarnessContractError::OperationMismatch),
    }
    Ok(())
}

fn validate_observe(
    value: &HarnessObserveRequest,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    if value.limit == 0
        || usize::from(value.limit) > MAX_HARNESS_OBSERVATIONS
        || value.wait_millis > 30_000
    {
        return Err(HarnessContractError::BoundsExceeded);
    }
    if let Some(cursor) = &value.after {
        id(cursor)?;
    }
    validate_target_instance(&value.target, instance)?;
    if let Some(retention) = &value.retention {
        retention.validate_for(value.target.session_id(), value.target.generation())?;
    }
    if value.native_verdicts.len() > crate::MAX_HARNESS_NATIVE_CALLS {
        return Err(HarnessContractError::BoundsExceeded);
    }
    for verdict in &value.native_verdicts {
        id(&verdict.call_id)?;
        verdict.reason.as_deref().map_or(Ok(()), crate::reason)?;
    }
    Ok(())
}

fn validate_response_value(value: &HarnessResponseValue) -> Result<(), HarnessContractError> {
    match value {
        HarnessResponseValue::Answer {
            choice_id,
            text: value,
        } => {
            if let Some(choice) = choice_id {
                id(choice)?;
            }
            text(value)
        }
        HarnessResponseValue::Assistance { text: value } => text(value),
        HarnessResponseValue::Approval { reason, .. } => {
            reason.as_deref().map_or(Ok(()), crate::reason)
        }
        HarnessResponseValue::Cancel => Ok(()),
    }
}

fn validate_control(
    control: &HarnessControlRequest,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    id(&control.mutation_id)?;
    if let Some(expected) = &control.expected_submission_id {
        id(expected)?;
    }
    validate_target_instance(&control.target, instance)
}

fn validate_target_instance(
    target: &HarnessSessionTarget,
    instance: &HarnessInstance,
) -> Result<(), HarnessContractError> {
    target.validate()?;
    if target.instance_id() != instance.instance_id {
        return Err(HarnessContractError::WrongOwner);
    }
    Ok(())
}
fn validate_receipt(value: &HarnessReceipt) -> Result<(), HarnessContractError> {
    id(&value.submission_id)?;
    id(&value.attempt_id)?;
    id(&value.session_id)?;
    if value.generation == 0 {
        return Err(HarnessContractError::InvalidShape);
    }
    if let Some(native) = &value.native_request_id {
        id(native)?;
    }
    Ok(())
}
fn validate_auth_status(value: &ManagedAuthStatus) -> Result<(), HarnessContractError> {
    if !value.namespace.is_valid() {
        return Err(HarnessContractError::InvalidIdentity);
    }
    Ok(())
}
fn validate_auth_owner(
    value: &ManagedAuthStatus,
    request: &HarnessRequest,
) -> Result<(), HarnessContractError> {
    if value.namespace.plugin_id != request.instance.plugin_id
        || value.namespace.credential_namespace != request.instance.auth.credential_namespace
        || value.custody != request.instance.auth.custody
    {
        return Err(HarnessContractError::WrongOwner);
    }
    Ok(())
}
