//! Versioned managed-session application transport, distinct from native plugin dispatch.
use bcode_harness_models::{HarnessRequest, HarnessRequestKind, MAX_HARNESS_WIRE_BYTES};
use serde::{Deserialize, Serialize};

/// Host application interface. Native plugins use `harness/v1` instead.
pub const MANAGED_SESSION_INTERFACE_ID: &str = "bcode.managed-session/v1";
/// Application envelope version.
pub const MANAGED_SESSION_VERSION: u16 = 1;

/// Attachment-owned native polling intent. Cursor and retention evidence are host-selected.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionPollRequest {
    /// Canonical Bcode session, never a native process identity.
    pub session_id: bcode_session_models::SessionId,
    /// Explicit retained configured instance.
    pub instance_id: String,
    /// Expected canonical ownership generation.
    pub generation: u64,
    /// Bounded native page size.
    pub limit: u16,
}
impl ManagedSessionPollRequest {
    /// Validate shape only; caller and canonical ownership are admitted by the host.
    /// # Errors
    /// Rejects invalid identity, zero generation or excessive page size.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.instance_id.is_empty()
            || self.instance_id.len() > 256
            || self.instance_id.trim() != self.instance_id
            || self.instance_id.chars().any(char::is_control)
            || self.generation == 0
            || self.limit == 0
            || usize::from(self.limit) > bcode_harness_models::MAX_HARNESS_OBSERVATIONS
        {
            return Err("invalid managed poll request");
        }
        Ok(())
    }
}

/// Explicit existing-session recovery intent. Host selects the new owner and generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionRecoveryRequest {
    pub session_id: bcode_session_models::SessionId,
    pub instance_id: String,
    pub expected_generation: u64,
    pub recovery_id: String,
}
impl ManagedSessionRecoveryRequest {
    /// Validate bounded shape, never caller authority or prior owner quiescence.
    /// # Errors
    /// Rejects malformed identities and invalid/overflowing generation expectations.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.expected_generation == 0
            || self.expected_generation == u64::MAX
            || [&self.instance_id, &self.recovery_id].iter().any(|value| {
                value.is_empty()
                    || value.len() > 256
                    || value.trim() != value.as_str()
                    || value.chars().any(char::is_control)
            })
        {
            return Err("invalid managed recovery request");
        }
        Ok(())
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn recovery_transport_requires_explicit_bounded_identity_and_distinct_family() {
        let mut query = ManagedSessionRecoveryRequest {
            session_id: bcode_session_models::SessionId::new(),
            instance_id: "selected".into(),
            expected_generation: 1,
            recovery_id: "fresh-recovery".into(),
        };
        let envelope = |query: &ManagedSessionRecoveryRequest| ManagedSessionRequest {
            schema_version: 1,
            operation: ManagedSessionOperation::Recover,
            request_json: serde_json::to_string(query).unwrap(),
        };
        assert!(envelope(&query).decode_recovery().is_ok());
        assert!(envelope(&query).decode_call().is_err());
        query.expected_generation = u64::MAX;
        assert!(envelope(&query).decode_recovery().is_err());
        query.expected_generation = 1;
        query.recovery_id = "x".repeat(257);
        assert!(envelope(&query).decode_recovery().is_err());
        query.recovery_id = "fresh-recovery".into();
        let mut request = envelope(&query);
        request.operation = ManagedSessionOperation::Start;
        assert!(request.decode_recovery().is_err());
        request.operation = ManagedSessionOperation::Recover;
        request.request_json = serde_json::json!({"session_id":query.session_id,"instance_id":"selected", "expected_generation":1,
            "recovery_id":"fresh-recovery","replay_submission":"forbidden"}).to_string();
        assert!(request.decode_recovery().is_err());
    }
}

#[cfg(test)]
mod configure_tests {
    use super::*;

    fn call(mutation_id: &str, request_id: &str) -> ManagedSessionCall {
        let session = bcode_session_models::SessionId::new();
        let instance = bcode_harness_models::HarnessInstance {
            instance_id: "configured".into(),
            plugin_id: "native".into(),
            executable: "/native".into(),
            config_namespace: "/account".into(),
            auth: bcode_harness_models::HarnessAuthBinding {
                provider_id: "native-auth".into(),
                profile: "account".into(),
                credential_namespace: "/account".into(),
                custody: bcode_harness_models::HarnessAuthCustody::NativeManaged,
            },
        };
        ManagedSessionCall {
            session_id: Some(session),
            harness: HarnessRequest {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: request_id.into(),
                instance,
                kind: HarnessRequestKind::Configure {
                    request: bcode_harness_models::HarnessConfigureRequest {
                        target: bcode_harness_models::HarnessSessionTarget::Confirmed {
                            session: bcode_harness_models::HarnessSessionBinding {
                                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                                session_id: session.to_string(),
                                instance_id: "configured".into(),
                                native_session_id: "native".into(),
                                native_version: "1".into(),
                                generation: 2,
                            },
                        },
                        mutation_id: mutation_id.into(),
                        setting: bcode_harness_models::HarnessSessionSetting::Model {
                            model_id: "model".into(),
                        },
                    },
                },
            },
            parent_session_id: None,
            assistance_destination_session_id: None,
        }
    }

    fn envelope(
        operation: ManagedSessionOperation,
        call: &ManagedSessionCall,
    ) -> ManagedSessionRequest {
        ManagedSessionRequest {
            schema_version: MANAGED_SESSION_VERSION,
            operation,
            request_json: serde_json::to_string(call).unwrap(),
        }
    }

    #[test]
    fn configure_operation_requires_matching_family_and_mutation_correlation() {
        assert_eq!(ManagedSessionOperation::Configure.as_str(), "configure");
        assert!(!ManagedSessionOperation::Configure.is_auth());
        let valid = call("configure-1", "configure-1");
        assert!(
            envelope(ManagedSessionOperation::Configure, &valid)
                .decode_call()
                .is_ok()
        );
        assert!(
            envelope(ManagedSessionOperation::Interrupt, &valid)
                .decode_call()
                .is_err()
        );
        let mismatched = call("configure-1", "other");
        assert!(
            envelope(ManagedSessionOperation::Configure, &mismatched)
                .decode_call()
                .is_err()
        );
    }
}

/// Semantic application operations; correlation never conveys authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedSessionOperation {
    Start,
    Recover,
    Inspect,
    Followup,
    Respond,
    Interrupt,
    Observe,
    Close,
    Reconcile,
    History,
    AuthStatus,
    AuthBegin,
    AuthContinue,
    AuthCancel,
    AuthPrepare,
    AuthHandoff,
    /// Exact client child has exited and been reaped; never credential readiness.
    AuthReaped,
    AuthAcknowledge,
    Binding,
    /// Explicit opt-in execution catalog; does not select an ambient provider.
    ExecutionCatalog,
    /// Exact model-selected creation, never legacy Open fallback.
    StartSelected,
    /// Bounded enabled-plugin installation discovery before instance configuration.
    DiscoverCandidates,
    /// Revalidate one selected installation without committing configuration.
    PrepareCandidate,
    /// Revalidate and commit a reviewed native registration to user state.
    CommitRegistration,
    /// Read the bounded local registration snapshot.
    RegistrationSnapshot,
    /// Resolve declarations and local registrations without execution.
    RegistrationResolution,
    /// Attachment-owned daemon ingestion: drain once, then keep committing native pages
    /// while the attached client stays admitted. Uses the attachment poll request shape.
    Watch,
    /// Mid-session native setting change (model or permission mode). Carries a
    /// `HarnessRequestKind::Configure` call; the response is `Acknowledged` or `Failure`.
    Configure,
    /// List input held for the session until its native agent can take it.
    QueuedInput,
    /// Withdraw one held input before it is sent.
    WithdrawQueuedInput,
}
impl ManagedSessionOperation {
    /// Stable interface operation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::ExecutionCatalog => "execution_catalog",
            Self::StartSelected => "start_selected",
            Self::DiscoverCandidates => "discover_candidates",
            Self::CommitRegistration => "commit_registration",
            Self::RegistrationSnapshot => "registration_snapshot",
            Self::RegistrationResolution => "registration_resolution",
            Self::PrepareCandidate => "prepare_candidate",
            Self::Recover => "recover",
            Self::Binding => "binding",
            Self::Inspect => "inspect",
            Self::Followup => "followup",
            Self::Respond => "respond",
            Self::Interrupt => "interrupt",
            Self::Observe => "observe",
            Self::Watch => "watch",
            Self::QueuedInput => "queued_input",
            Self::WithdrawQueuedInput => "withdraw_queued_input",
            Self::Configure => "configure",
            Self::Close => "close",
            Self::Reconcile => "reconcile",
            Self::History => "history",
            Self::AuthStatus => "auth_status",
            Self::AuthBegin => "auth_begin",
            Self::AuthContinue => "auth_continue",
            Self::AuthCancel => "auth_cancel",
            Self::AuthPrepare => "auth_prepare",
            Self::AuthHandoff => "auth_handoff",
            Self::AuthReaped => "auth_reaped",
            Self::AuthAcknowledge => "auth_acknowledge",
        }
    }
    /// Auth interaction material must never enter ordinary tracing or model context.
    #[must_use]
    pub const fn is_auth(self) -> bool {
        matches!(
            self,
            Self::AuthStatus
                | Self::AuthBegin
                | Self::AuthContinue
                | Self::AuthCancel
                | Self::AuthPrepare
                | Self::AuthHandoff
                | Self::AuthReaped
                | Self::AuthAcknowledge
        )
    }
}

/// Read held native input for a session, or withdraw one held input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedQueuedInputRequest {
    /// Session whose held input is read.
    pub session_id: bcode_session_models::SessionId,
    /// Held input to withdraw; `None` only lists.
    #[serde(default)]
    pub withdraw: Option<String>,
}

/// Held native input, oldest first, and whether a requested withdrawal took effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedQueuedInput {
    /// Input still held after the request.
    pub queued: Vec<bcode_session_models::external_harness::QueuedNativeInput>,
    /// The requested input was withdrawn. False when it was already being sent or was gone.
    #[serde(default)]
    pub withdrawn: bool,
}

/// Bounded installation discovery across enabled manifest-declared harness plugins.
/// No native launch inputs or implicit provider credentials are accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedCandidatesRequest {
    pub request_id: String,
}
impl ManagedCandidatesRequest {
    /// Validate correlation before any plugin inspection.
    /// # Errors
    /// Rejects empty, excessive or malformed identities.
    pub fn validate(&self) -> Result<(), &'static str> {
        if execution_id(&self.request_id) {
            Ok(())
        } else {
            Err("invalid candidate discovery identity")
        }
    }
}

/// Correlated per-plugin candidate results, including explicit incomplete/failure evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedCandidatesResponse {
    pub request_id: String,
    pub plugins: Vec<bcode_harness_models::HarnessCandidatesResponse>,
    /// False if enabled service fanout exceeded the bounded inspection budget.
    pub complete: bool,
}

/// Reviewed native registration commit. The server re-prepares the exact candidate before saving.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedRegistrationCommitRequest {
    pub prepare: bcode_harness_models::HarnessPrepareCandidateRequest,
    pub expected_revision: String,
    pub expected_registration: bcode_harness_models::Registration,
}

/// Bounded discovery inputs. Instances are references revalidated by their owning plugin.
/// Omitting the provider explicitly excludes provider discovery and credential materialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedExecutionCatalogRequest {
    pub request_id: String,
    pub instances: Vec<bcode_harness_models::HarnessInstance>,
    pub provider_plugin_id: Option<String>,
}

/// Secret-safe discovery issue; a failed instance is not an empty successful catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedExecutionCatalogIssue {
    pub instance_id: Option<String>,
    pub code: String,
}

/// One bounded execution inventory. Advertisement is not proof of model entitlement.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedExecutionCatalog {
    pub request_id: String,
    pub models: Vec<bcode_model::execution::ExecutionModel>,
    pub issues: Vec<ManagedExecutionCatalogIssue>,
}

/// Immutable selected creation intent. The host resolves selection, never native default fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSelectedStartRequest {
    pub selection: bcode_model::execution::ExecutionModelSelection,
    pub instance: bcode_harness_models::HarnessInstance,
    pub open: bcode_harness_models::HarnessOpenRequest,
    pub parent_session_id: Option<bcode_session_models::SessionId>,
}

/// Successful canonical selected creation and exact native acknowledgment.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSelectedStartResponse {
    pub selection: bcode_model::execution::ResolvedExecutionModel,
    pub response: bcode_harness_models::HarnessModelsResponse,
}

impl ManagedExecutionCatalogRequest {
    /// Validate bounded identities before any discovery I/O.
    /// # Errors
    /// Rejects malformed identities, duplicate instances and excessive fanout.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !execution_id(&self.request_id)
            || self.instances.len() > 16
            || self
                .provider_plugin_id
                .as_ref()
                .is_some_and(|id| !execution_id(id))
        {
            return Err("invalid execution catalog request");
        }
        let mut instances = std::collections::BTreeSet::new();
        for instance in &self.instances {
            instance
                .validate()
                .map_err(|_| "invalid execution instance")?;
            if !instances.insert(&instance.instance_id) {
                return Err("duplicate execution instance");
            }
        }
        Ok(())
    }
}

impl ManagedSelectedStartRequest {
    /// Validate exact selected fresh-open correlation without granting execution authority.
    /// # Errors
    /// Rejects resume, a caller-supplied context, malformed selection, foreign route/account
    /// and invalid open identity.
    pub fn validate(&self) -> Result<(), &'static str> {
        use bcode_model::execution::ExecutionRoute;
        if self.open.open_id.is_empty() || self.open.open_id.len() > 256 {
            return Err("invalid selected start open identity");
        }
        if !execution_id(&self.selection.model_id)
            || self.open.resume.is_some()
            || self.open.parent_assistance.is_some()
            || self.open.context.is_some()
            || self.open.generation != 1
            || self
                .selection
                .account_reference
                .as_ref()
                .is_some_and(|account| account != &self.instance.auth.profile)
            || !matches!(&self.selection.route,
                Some(ExecutionRoute::ManagedHarness { instance_id, plugin_id })
                    if instance_id == &self.instance.instance_id && plugin_id == &self.instance.plugin_id)
        {
            return Err("invalid selected start route");
        }
        let session: bcode_session_models::SessionId = self
            .open
            .session_id
            .parse()
            .map_err(|_| "invalid selected start session")?;
        if self.parent_session_id == Some(session) {
            return Err("invalid selected start parent");
        }
        let request = bcode_harness_models::HarnessModelsRequest {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: self.open.open_id.clone(),
            instance: self.instance.clone(),
            kind: bcode_harness_models::HarnessModelsRequestKind::OpenSelected {
                open: Box::new(self.open.clone()),
                selection: bcode_harness_models::HarnessModelSelection {
                    model_id: self.selection.model_id.clone(),
                },
            },
        };
        request
            .validate()
            .map_err(|_| "invalid selected start contract")
    }
}

fn execution_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod execution_contract_tests {
    use super::*;

    fn instance() -> bcode_harness_models::HarnessInstance {
        bcode_harness_models::HarnessInstance {
            instance_id: "configured".into(),
            plugin_id: "native".into(),
            executable: "/native".into(),
            config_namespace: "/account".into(),
            auth: bcode_harness_models::HarnessAuthBinding {
                provider_id: "native-auth".into(),
                profile: "account".into(),
                credential_namespace: "/account".into(),
                custody: bcode_harness_models::HarnessAuthCustody::NativeManaged,
            },
        }
    }

    #[test]
    fn catalog_is_explicit_bounded_and_not_a_legacy_call() {
        let mut query = ManagedExecutionCatalogRequest {
            request_id: "discover".into(),
            instances: vec![instance()],
            provider_plugin_id: None,
        };
        assert!(query.validate().is_ok());
        let envelope = ManagedSessionRequest {
            schema_version: MANAGED_SESSION_VERSION,
            operation: ManagedSessionOperation::ExecutionCatalog,
            request_json: serde_json::to_string(&query).unwrap(),
        };
        assert!(envelope.decode_execution_catalog().is_ok());
        assert!(envelope.decode_call().is_err());
        assert!(envelope.decode_selected_start().is_err());
        query.instances.push(instance());
        assert!(query.validate().is_err());
        query.instances.clear();
        query.provider_plugin_id = Some(" ".into());
        assert!(query.validate().is_err());
    }

    #[test]
    fn selected_start_requires_exact_route_and_fresh_open() {
        let instance = instance();
        let mut query = ManagedSelectedStartRequest {
            selection: bcode_model::execution::ExecutionModelSelection {
                model_id: "advertised-key".into(),
                route: Some(bcode_model::execution::ExecutionRoute::ManagedHarness {
                    instance_id: instance.instance_id.clone(),
                    plugin_id: instance.plugin_id.clone(),
                }),
                account_reference: Some(instance.auth.profile.clone()),
            },
            instance,
            open: bcode_harness_models::HarnessOpenRequest {
                context: None,
                open_id: "open".into(),
                session_id: bcode_session_models::SessionId::new().to_string(),
                generation: 1,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
            parent_session_id: None,
        };
        assert!(query.validate().is_ok());
        query.selection.route = None;
        assert!(query.validate().is_err());
        query.selection.route = Some(bcode_model::execution::ExecutionRoute::ModelProvider {
            provider_plugin_id: "unrelated".into(),
        });
        assert!(query.validate().is_err());
    }
}

/// Bounded application request.
///
/// JSON is used only at the nested semantic contract boundary, avoiding positional
/// serialization of the shared protocol's internally tagged enums.
/// Decode and validate before admission; do not log its contents.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionRequest {
    pub schema_version: u16,
    pub operation: ManagedSessionOperation,
    pub request_json: String,
}
impl Drop for ManagedSessionRequest {
    fn drop(&mut self) {
        if self.operation.is_auth() {
            zeroize::Zeroize::zeroize(&mut self.request_json);
        }
    }
}
impl std::fmt::Debug for ManagedSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSessionRequest")
            .field("schema_version", &self.schema_version)
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}
/// Authoritative protocol plus non-authoritative association/routing hints.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionCall {
    /// Exact Bcode target for instance inspection, which has no native binding yet.
    /// Other operations carry their session identity in the shared harness contract.
    #[serde(default)]
    pub session_id: Option<bcode_session_models::SessionId>,
    pub harness: HarnessRequest,
    pub parent_session_id: Option<String>,
    pub assistance_destination_session_id: Option<String>,
}
/// Canonical offline target, including a prepared session with no native session ID.
/// Reading this evidence grants no live transport, resume, or mutation authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionTargetSnapshot {
    pub session_id: bcode_session_models::SessionId,
    pub instance: bcode_harness_models::HarnessInstance,
    pub target: bcode_harness_models::HarnessSessionTarget,
}
impl ManagedSessionTargetSnapshot {
    /// Validate exact target ownership without promoting Prepared to Confirmed.
    /// # Errors
    /// Rejects malformed instances, targets, and session identity mismatches.
    pub fn validate(&self) -> Result<(), bcode_harness_models::HarnessContractError> {
        self.instance.validate()?;
        self.target
            .validate_owner(&self.session_id.to_string(), self.target.generation())?;
        let instance_id = match &self.target {
            bcode_harness_models::HarnessSessionTarget::Prepared { session: value } => {
                &value.instance_id
            }
            bcode_harness_models::HarnessSessionTarget::Confirmed { session: value } => {
                &value.instance_id
            }
        };
        if instance_id != &self.instance.instance_id {
            return Err(bcode_harness_models::HarnessContractError::InvalidShape);
        }
        Ok(())
    }
}

/// Indexed offline history, independent of native plugin availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionHistoryRequest {
    pub session_id: bcode_session_models::SessionId,
    pub after: Option<String>,
    pub limit: u16,
}
impl ManagedSessionRequest {
    /// Decode a selected native installation preparation without granting setup or auth authority.
    /// # Errors
    /// Rejects other operations, incompatible envelopes and malformed candidate metadata.
    pub fn decode_prepare_candidate(
        &self,
    ) -> Result<bcode_harness_models::HarnessPrepareCandidateRequest, &'static str> {
        self.validate_envelope()?;
        if self.operation != ManagedSessionOperation::PrepareCandidate {
            return Err("candidate preparation operation mismatch");
        }
        let query: bcode_harness_models::HarnessPrepareCandidateRequest =
            serde_json::from_str(&self.request_json)
                .map_err(|_| "invalid candidate preparation request")?;
        query
            .validate()
            .map_err(|_| "invalid candidate preparation request")?;
        Ok(query)
    }

    /// Decode the opt-in execution inventory without accepting native mutation payloads.
    /// # Errors
    /// Rejects other operations, incompatible envelopes and invalid bounded queries.
    pub fn decode_execution_catalog(&self) -> Result<ManagedExecutionCatalogRequest, &'static str> {
        self.validate_envelope()?;
        if self.operation != ManagedSessionOperation::ExecutionCatalog {
            return Err("execution catalog operation mismatch");
        }
        let query: ManagedExecutionCatalogRequest = serde_json::from_str(&self.request_json)
            .map_err(|_| "invalid execution catalog request")?;
        query.validate()?;
        Ok(query)
    }

    /// Decode exact selected creation without interpreting it as legacy Open.
    /// # Errors
    /// Rejects other operations, incompatible envelopes and invalid selection correlation.
    pub fn decode_selected_start(&self) -> Result<ManagedSelectedStartRequest, &'static str> {
        self.validate_envelope()?;
        if self.operation != ManagedSessionOperation::StartSelected {
            return Err("selected start operation mismatch");
        }
        let query: ManagedSelectedStartRequest = serde_json::from_str(&self.request_json)
            .map_err(|_| "invalid selected start request")?;
        query.validate()?;
        Ok(query)
    }

    /// Decode shared native semantics without deriving any caller or owner authority.
    /// # Errors
    /// Rejects incompatible versions, excessive input, malformed data, operation mismatch and
    /// an Open carrying a caller-supplied context.
    pub fn decode_call(&self) -> Result<ManagedSessionCall, &'static str> {
        self.validate_envelope()?;
        let call: ManagedSessionCall = serde_json::from_str(&self.request_json)
            .map_err(|_| "invalid managed session request")?;
        call.harness
            .validate()
            .map_err(|_| "invalid harness contract")?;
        // The host composes an Open's context for each delivery and never retains it; a caller
        // cannot supply one.
        if matches!(&call.harness.kind, HarnessRequestKind::Open { request: open } if open.context.is_some())
        {
            return Err("managed open context is host-composed");
        }
        let matches = matches!(
            (&self.operation, &call.harness.kind),
            (
                ManagedSessionOperation::Start,
                HarnessRequestKind::Open { .. }
            ) | (
                ManagedSessionOperation::Inspect,
                HarnessRequestKind::Inspect
                    | HarnessRequestKind::Observe { .. }
                    | HarnessRequestKind::Reconcile { .. }
            ) | (
                ManagedSessionOperation::Followup,
                HarnessRequestKind::Submit { .. }
            ) | (
                ManagedSessionOperation::Respond,
                HarnessRequestKind::Respond { .. }
            ) | (
                ManagedSessionOperation::Interrupt,
                HarnessRequestKind::Interrupt { .. }
            ) | (
                ManagedSessionOperation::Configure,
                HarnessRequestKind::Configure { .. }
            ) | (
                ManagedSessionOperation::Observe,
                HarnessRequestKind::Observe { .. }
            ) | (
                ManagedSessionOperation::Close,
                HarnessRequestKind::Close { .. }
            ) | (
                ManagedSessionOperation::Reconcile,
                HarnessRequestKind::Reconcile { .. }
            )
        );
        if !matches {
            return Err("managed session operation mismatch");
        }
        let mutation_id = match &call.harness.kind {
            HarnessRequestKind::Open { request: value } => Some(value.open_id.as_str()),
            HarnessRequestKind::Submit { submission, .. } => {
                Some(submission.submission_id.as_str())
            }
            HarnessRequestKind::Respond { response, .. } => Some(response.response_id.as_str()),
            HarnessRequestKind::Interrupt { request: value }
            | HarnessRequestKind::Close { request: value } => Some(value.mutation_id.as_str()),
            HarnessRequestKind::Configure { request: value } => Some(value.mutation_id.as_str()),
            _ => None,
        };
        if mutation_id.is_some_and(|id| id != call.harness.request_id) {
            return Err("mutation correlation mismatch");
        }
        if call.parent_session_id.is_some() && self.operation != ManagedSessionOperation::Start {
            return Err("parent association is creation-only");
        }
        for hint in [
            &call.parent_session_id,
            &call.assistance_destination_session_id,
        ]
        .into_iter()
        .flatten()
        {
            hint.parse::<bcode_session_models::SessionId>()
                .map_err(|_| "invalid session association")?;
        }
        Ok(call)
    }
    /// Check the independently versioned bounded transport envelope.
    /// # Errors
    /// Rejects unknown versions or oversized JSON before allocation of decoded contracts.
    pub const fn validate_envelope(&self) -> Result<(), &'static str> {
        if self.schema_version != MANAGED_SESSION_VERSION {
            return Err("unsupported managed session version");
        }
        if self.request_json.len() > MAX_HARNESS_WIRE_BYTES {
            return Err("managed session request exceeds bound");
        }
        Ok(())
    }
    /// Decode an explicit recovery intent without interpreting it as a native call.
    /// # Errors
    /// Rejects wrong family, malformed/oversized envelopes and invalid exact identities.
    pub fn decode_recovery(&self) -> Result<ManagedSessionRecoveryRequest, &'static str> {
        self.validate_envelope()?;
        if self.operation != ManagedSessionOperation::Recover {
            return Err("managed session operation mismatch");
        }
        let request: ManagedSessionRecoveryRequest = serde_json::from_str(&self.request_json)
            .map_err(|_| "invalid managed recovery request")?;
        request.validate()?;
        Ok(request)
    }

    /// Validate an offline history page request.
    /// # Errors
    /// Rejects invalid shape, excessive page sizes and unbounded cursors.
    pub fn decode_history(&self) -> Result<ManagedSessionHistoryRequest, &'static str> {
        self.validate_envelope()?;
        if self.operation != ManagedSessionOperation::History {
            return Err("managed session operation mismatch");
        }
        let value: ManagedSessionHistoryRequest =
            serde_json::from_str(&self.request_json).map_err(|_| "invalid history request")?;
        if value.limit == 0
            || usize::from(value.limit) > bcode_harness_models::MAX_HARNESS_OBSERVATIONS
            || value.after.as_ref().is_some_and(|cursor| {
                cursor.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
                    || cursor.chars().any(char::is_control)
            })
        {
            return Err("history bounds exceeded");
        }
        Ok(value)
    }
}
/// Dedicated client-only auth route. Handles are correlation, never caller authority.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionAuthRequest {
    pub session_id: bcode_session_models::SessionId,
    pub instance_id: String,
    pub handle: Option<bcode_provider_auth_models::managed::ManagedAuthHandle>,
    pub input: Option<bcode_provider_auth_models::managed::AuthSensitiveInput>,
    #[serde(default)]
    pub sensitive_interaction: bool,
}

/// Reserve a scoped client-terminal flow without launching native login.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionPrepareHandoffRequest {
    pub session_id: bcode_session_models::SessionId,
    pub instance_id: String,
    pub interface_id: String,
}

/// Client-only request for a plugin-owned native login plan. The interface selection is
/// checked against the owning enabled plugin; it never grants generic service authority.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionHandoffRequest {
    pub session_id: bcode_session_models::SessionId,
    pub instance_id: String,
    pub handle: bcode_provider_auth_models::managed::ManagedAuthHandle,
    pub interaction_id: String,
    pub interface_id: String,
}

/// Supported non-launching native login preparation method.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedNativeLoginMethod {
    pub method_id: String,
    pub support: bcode_harness_models::HarnessSupportLevel,
    pub custody: bcode_provider_auth_models::managed::AuthCustodyMode,
    pub execution: ManagedNativeLoginExecution,
    pub native_inactivity: ManagedNativeLoginInactivity,
}

/// Explicit client-owned launch surface.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedNativeLoginExecution {
    ClientTerminal,
}

/// Native activity evidence, independent of preparation permission.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedNativeLoginInactivity {
    Inactive,
    Active,
    Unknown,
}

/// Native terminal execution plan returned by the admitted plugin extension. No shell is used.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedNativeLoginPlan {
    pub schema_version: u16,
    pub namespace: bcode_provider_auth_models::managed::AuthNamespace,
    pub method: ManagedNativeLoginMethod,
    pub executable: std::path::PathBuf,
    pub expected_version: String,
    pub working_directory: std::path::PathBuf,
    pub arguments: Vec<String>,
    pub environment: std::collections::BTreeMap<String, String>,
}
impl ManagedNativeLoginPlan {
    /// Check bounded direct-execution shape; host admission must additionally bind namespace.
    /// # Errors
    /// Rejects unsupported versions, relative paths, invalid environment and excessive data.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != 1
            || self.method.method_id.is_empty()
            || self.method.method_id.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
            || self.method.method_id.trim() != self.method.method_id
            || self.method.method_id.chars().any(char::is_control)
            || self.method.support != bcode_harness_models::HarnessSupportLevel::Supported
            || self.method.custody
                != bcode_provider_auth_models::managed::AuthCustodyMode::NativeManaged
            || matches!(
                self.method.native_inactivity,
                ManagedNativeLoginInactivity::Active
            )
            || !self.namespace.is_valid()
            || !self.executable.is_absolute()
            || !self.working_directory.is_absolute()
            || self.expected_version.is_empty()
            || self.expected_version.len() > 256
            || self.expected_version.chars().any(char::is_control)
            || self.arguments.is_empty()
            || self.arguments.len() > 32
            || self.environment.len() > 32
            || self
                .arguments
                .iter()
                .any(|arg| arg.len() > 4096 || arg.chars().any(char::is_control))
            || self.environment.iter().any(|(key, value)| {
                key.is_empty()
                    || key.len() > 128
                    || !key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || value.len() > 16384
                    || value.contains('\0')
            })
        {
            return Err("invalid native login plan");
        }
        Ok(())
    }
}

/// Redacted debug output also applies to sensitive authentication responses.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSessionResponse {
    pub schema_version: u16,
    pub response_json: String,
}
impl Drop for ManagedSessionResponse {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.response_json);
    }
}
impl std::fmt::Debug for ManagedSessionResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSessionResponse")
            .field("schema_version", &self.schema_version)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn attachment_poll_request_is_bounded_and_cannot_supply_cursor_or_retention() {
        let mut query = super::ManagedSessionPollRequest {
            session_id: bcode_session_models::SessionId::new(),
            instance_id: "primary".into(),
            generation: 1,
            limit: 64,
        };
        query.validate().unwrap();
        for field in ["after", "retention", "target"] {
            let mut json = serde_json::to_value(&query).unwrap();
            json[field] = serde_json::json!("client-inferred");
            assert!(serde_json::from_value::<super::ManagedSessionPollRequest>(json).is_err());
        }
        query.limit = 0;
        assert!(query.validate().is_err());
        query.limit = u16::MAX;
        assert!(query.validate().is_err());
        query.limit = 1;
        query.generation = 0;
        assert!(query.validate().is_err());
    }

    use super::*;
    #[test]
    fn incompatible_and_oversized_requests_fail_closed() {
        let mut request = ManagedSessionRequest {
            schema_version: 2,
            operation: ManagedSessionOperation::Inspect,
            request_json: "{}".into(),
        };
        assert!(request.decode_call().is_err());
        request.schema_version = 1;
        request.request_json = "x".repeat(MAX_HARNESS_WIRE_BYTES + 1);
        assert!(request.validate_envelope().is_err());
    }
    #[test]
    fn debug_never_contains_sensitive_material() {
        let request = ManagedSessionRequest {
            schema_version: 1,
            operation: ManagedSessionOperation::AuthContinue,
            request_json: "private-callback".into(),
        };
        assert!(!format!("{request:?}").contains("private-callback"));
        let response = ManagedSessionResponse {
            schema_version: 1,
            response_json: "private-callback".into(),
        };
        assert!(!format!("{response:?}").contains("private-callback"));
    }
    #[test]
    fn offline_target_snapshot_preserves_prepared_without_native_binding() {
        let snapshot = ManagedSessionTargetSnapshot {
            session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11".parse().unwrap(),
            instance: serde_json::from_value(serde_json::json!({"instance_id":"instance","plugin_id":"native",
                "executable":"/explicit/native","config_namespace":"/isolated/config",
                "auth":{"provider_id":"auth","profile":"native","credential_namespace":"/isolated/config","custody":"native_managed"}})).unwrap(),
            target: bcode_harness_models::HarnessSessionTarget::Prepared { session: bcode_harness_models::HarnessPreparedSession {
                open_id: "open".into(), session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11".into(),
                instance_id: "instance".into(), generation: 1, native_version: "1.2.3".into(), requested_native_session_id: None,
            } },
        };
        snapshot.validate().unwrap();
        let encoded = serde_json::to_string(&Some(snapshot.clone())).unwrap();
        let decoded: Option<ManagedSessionTargetSnapshot> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, Some(snapshot.clone()));
        let mut foreign = snapshot;
        foreign.session_id = bcode_session_models::SessionId::new();
        assert!(foreign.validate().is_err());
    }

    #[test]
    fn prepared_target_remains_prepared_across_application_and_ipc_roundtrip() {
        use bcode_harness_models::*;
        let prepared = HarnessPreparedSession {
            open_id: "open".into(),
            session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11".into(),
            instance_id: "instance".into(),
            generation: 1,
            native_version: "1.2.3".into(),
            requested_native_session_id: None,
        };
        let call = ManagedSessionCall {
            session_id: None,
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "submit".into(),
                instance: HarnessInstance {
                    instance_id: "instance".into(),
                    plugin_id: "native".into(),
                    executable: "/explicit/native".into(),
                    config_namespace: "/isolated/config".into(),
                    auth: HarnessAuthBinding {
                        provider_id: "auth".into(),
                        profile: "native".into(),
                        credential_namespace: "/isolated/config".into(),
                        custody: HarnessAuthCustody::NativeManaged,
                    },
                },
                kind: HarnessRequestKind::Submit {
                    target: HarnessSessionTarget::Prepared {
                        session: prepared.clone(),
                    },
                    submission: HarnessSubmission {
                        submission_id: "submit".into(),
                        attempt_id: "attempt".into(),
                        session_id: prepared.session_id.clone(),
                        generation: 1,
                        text: "explicit first input".into(),
                        placement: HarnessPlacement::NextTurn,
                    },
                },
            },
        };
        let request = ManagedSessionRequest {
            schema_version: MANAGED_SESSION_VERSION,
            operation: ManagedSessionOperation::Followup,
            request_json: serde_json::to_string(&call).unwrap(),
        };
        let decoded = request.decode_call().unwrap();
        assert!(
            matches!(decoded.harness.kind, HarnessRequestKind::Submit { target: HarnessSessionTarget::Prepared { session: value }, .. } if value == prepared)
        );
        let response = ManagedSessionResponse {
            schema_version: MANAGED_SESSION_VERSION,
            response_json: serde_json::to_string(&HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "open".into(),
                operation: HarnessOperation::Open,
                kind: HarnessServiceResponseKind::Prepared {
                    response: prepared.clone(),
                },
            })
            .unwrap(),
        };
        let response = crate::Response::Ok(crate::ResponsePayload::ManagedSession { response });
        let decoded = crate::decode_response(&crate::encode_response(&response).unwrap()).unwrap();
        let crate::Response::Ok(crate::ResponsePayload::ManagedSession { response }) = decoded
        else {
            panic!("wrong response");
        };
        let decoded: HarnessServiceResponse =
            serde_json::from_str(&response.response_json).unwrap();
        assert!(
            matches!(decoded.kind, HarnessServiceResponseKind::Prepared { response: value } if value == prepared)
        );
    }

    #[test]
    fn native_login_plan_is_explicit_bounded_and_never_a_shell_string() {
        let mut plan = ManagedNativeLoginPlan {
            schema_version: 1,
            namespace: bcode_provider_auth_models::managed::AuthNamespace {
                plugin_id: "native".into(),
                credential_namespace: "/isolated/config".into(),
            },
            method: ManagedNativeLoginMethod {
                method_id: "native-login".into(),
                support: bcode_harness_models::HarnessSupportLevel::Supported,
                custody: bcode_provider_auth_models::managed::AuthCustodyMode::NativeManaged,
                execution: ManagedNativeLoginExecution::ClientTerminal,
                native_inactivity: ManagedNativeLoginInactivity::Unknown,
            },
            executable: "/explicit/native".into(),
            expected_version: "1.2.3".into(),
            working_directory: "/isolated/workspace".into(),
            arguments: vec!["auth".into(), "login".into()],
            environment: std::collections::BTreeMap::from([(
                "NATIVE_CONFIG_DIR".into(),
                "/isolated/config".into(),
            )]),
        };
        assert!(plan.validate().is_ok());
        plan.method.native_inactivity = ManagedNativeLoginInactivity::Active;
        assert!(plan.validate().is_err());
        plan.method.native_inactivity = ManagedNativeLoginInactivity::Unknown;
        plan.method.support = bcode_harness_models::HarnessSupportLevel::Unsupported;
        assert!(plan.validate().is_err());
        plan.method.support = bcode_harness_models::HarnessSupportLevel::Supported;
        plan.executable = "native".into();
        assert!(plan.validate().is_err());
        plan.executable = "/explicit/native".into();
        plan.environment
            .insert("INVALID=KEY".into(), "value".into());
        assert!(plan.validate().is_err());
    }

    #[test]
    fn managed_application_envelopes_roundtrip_through_real_ipc_codec() {
        let request = crate::Request::ManagedSession { request: Box::new(ManagedSessionRequest {
            schema_version: MANAGED_SESSION_VERSION, operation: ManagedSessionOperation::AuthContinue,
            request_json: serde_json::json!({"session_id":"062eb7ca-1970-4e5c-9f2e-43121a388b11", "input":{"request_id":"step", "value":"private-callback"}}).to_string(),
        }) };
        let wire = crate::encode_request(&request).unwrap();
        let decoded = crate::decode_request(&wire).unwrap();
        assert_eq!(decoded, request);
        assert!(!format!("{decoded:?}").contains("private-callback"));
        let response = crate::Response::Ok(crate::ResponsePayload::ManagedSession {
            response: ManagedSessionResponse {
                schema_version: MANAGED_SESSION_VERSION,
                response_json: "{\"phase\":\"uncertain\"}".into(),
            },
        });
        assert_eq!(
            crate::decode_response(&crate::encode_response(&response).unwrap()).unwrap(),
            response
        );
    }

    #[test]
    fn history_is_bounded_and_does_not_accept_authority_fields() {
        let request = ManagedSessionRequest { schema_version: 1, operation: ManagedSessionOperation::History,
            request_json: serde_json::json!({"session_id": "062eb7ca-1970-4e5c-9f2e-43121a388b11", "after": null, "limit": 129}).to_string() };
        assert!(request.decode_history().is_err());
    }
    #[test]
    fn callers_cannot_supply_an_open_context() {
        use super::*;
        use bcode_harness_models::*;
        let open = |context: Option<HarnessContext>| ManagedSessionRequest {
            schema_version: MANAGED_SESSION_VERSION,
            operation: ManagedSessionOperation::Start,
            request_json: serde_json::to_string(&ManagedSessionCall {
                session_id: None,
                parent_session_id: None,
                assistance_destination_session_id: None,
                harness: HarnessRequest {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: "open".into(),
                    instance: HarnessInstance {
                        instance_id: "instance".into(),
                        plugin_id: "native".into(),
                        executable: "/explicit/native".into(),
                        config_namespace: "/isolated/config".into(),
                        auth: HarnessAuthBinding {
                            provider_id: "auth".into(),
                            profile: "native".into(),
                            credential_namespace: "/isolated/config".into(),
                            custody: HarnessAuthCustody::NativeManaged,
                        },
                    },
                    kind: HarnessRequestKind::Open {
                        request: HarnessOpenRequest {
                            open_id: "open".into(),
                            session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11".into(),
                            generation: 1,
                            working_directory: "/workspace".into(),
                            resume: None,
                            parent_assistance: None,
                            bridged_tools: Vec::new(),
                            context,
                        },
                    },
                },
            })
            .unwrap(),
        };
        assert!(open(None).decode_call().is_ok());
        assert_eq!(
            open(Some(HarnessContext {
                text: "injected".into()
            }))
            .decode_call()
            .err(),
            Some("managed open context is host-composed")
        );
    }
}
