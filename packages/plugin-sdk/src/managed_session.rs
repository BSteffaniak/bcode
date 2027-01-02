//! The host-served managed-session application contract.
//!
//! Clients and the harness plugin's tool bridge drive managed external sessions through
//! `managed-session/v1` ([`contract`]), declared in `bpdl/managed-session.bpdl`. It is distinct
//! from `harness/v1`, which the host calls on a native plugin. Every operation is admitted by
//! the host against canonical ownership; nothing here grants authority.
//!
//! The generated records are the wire types. This module adds what serde cannot express: the
//! bounds and cross-field invariants each request is validated against after decode, the
//! harness kinds each call operation admits ([`CallOperation`]), the checked frames both
//! transports carry, and conversions to the execution and queued-input domain types the
//! records mirror.
//!
//! Sensitive authentication material crosses only in [`ManagedAuthContinueRequest::input`] and
//! [`ManagedAuthInteraction::interaction`]: both are `@secret` (redacted from `Debug`) and their
//! types zeroize on drop. Frames are bytes the caller owns; the encoders here zeroize their
//! intermediate buffers, and the IPC carrier zeroizes the frame it holds.

use std::collections::BTreeSet;

use bcode_harness_models::{
    HarnessContractError, HarnessObservationPage, HarnessRequestKind, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_OBSERVATIONS, MAX_HARNESS_WIRE_BYTES,
};
use bmux_plugin_sdk::TypedServiceEndpoint;
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroize as _;

/// Error code of a host that is starting or resuming the agent of the session right now.
///
/// The host answers otherwise once that ended, so whoever needs the session's binding asks again.
/// Hosts from before this code say that there is no binding meanwhile.
pub const SESSION_STARTING: &str = "managed_session_starting";

/// Error code of a host that did not take a message, because the agent of the session is gone and no
/// model was chosen since.
pub const SESSION_MODEL_REQUIRED: &str = "session_model_required";

/// The managed-session contract generated from `bpdl/managed-session.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/managed_session.rs"));
}

/// Interface identity, operations and endpoints of `managed-session/v1`.
pub use bpdl::managed_session as contract;
pub use bpdl::managed_session::{
    ExecutionAttemptEligibility, ExecutionBillingRoute, ExecutionModel, ExecutionModelAccess,
    ExecutionModelProvenance, ExecutionModelReadiness, ExecutionModelSelection, ExecutionRoute,
    ManagedAuthCancellation, ManagedAuthContinueRequest, ManagedAuthFlowRequest,
    ManagedAuthInteraction, ManagedAuthRequest, ManagedCandidatesRequest,
    ManagedCandidatesResponse, ManagedDelegationAgent, ManagedDelegationBinding,
    ManagedDelegationBindingRequest, ManagedDelegationBindingResponse,
    ManagedDelegationHistoryRequest, ManagedDelegationHistoryResponse, ManagedEndLimitWait,
    ManagedEndLimitWaitRequest, ManagedExecutionCatalog, ManagedExecutionCatalogIssue,
    ManagedExecutionCatalogRequest, ManagedLimitAction, ManagedLimitWait, ManagedLimitWaits,
    ManagedLimitWaitsRequest, ManagedQueuedInput, ManagedQueuedInputRequest,
    ManagedRegistrationCommitRequest, ManagedSelectedStartRequest, ManagedSelectedStartResponse,
    ManagedSessionBindingRequest, ManagedSessionCall, ManagedSessionHistoryRequest,
    ManagedSessionPollRequest, ManagedSessionRecoveryRequest, ManagedSessionTargetSnapshot,
    ManagedSignIn, ManagedSignInUse, ManagedSignIns, ManagedSignInsRequest,
    ManagedTerminalPrepareRequest, ManagedTerminalRequest, ManagedWithdrawQueuedInputRequest,
    QueuedNativeInput, ResolvedExecutionModel,
};

/// `managed-session/v1`.
pub const INTERFACE_ID_STR: &str = contract::INTERFACE_ID_STR;

/// `delegated-binding`, as a `&'static str` through [`bmux_plugin_sdk::OperationId::as_str`].
pub static DELEGATED_BINDING: bmux_plugin_sdk::OperationId = contract::OP_DELEGATED_BINDING;
/// `delegated-history`, as a `&'static str` through [`bmux_plugin_sdk::OperationId::as_str`].
pub static DELEGATED_HISTORY: bmux_plugin_sdk::OperationId = contract::OP_DELEGATED_HISTORY;

/// The authentication operations. Their requests and responses never enter ordinary tracing,
/// session events or model context, and they cross only the dedicated sensitive transport.
pub static AUTH_OPERATIONS: [bmux_plugin_sdk::OperationId; 13] = [
    contract::OP_AUTH_STATUS,
    contract::OP_AUTH_BEGIN,
    contract::OP_AUTH_FLOW_STATUS,
    contract::OP_AUTH_INTERACTION,
    contract::OP_AUTH_CONTINUE,
    contract::OP_AUTH_CANCEL,
    contract::OP_AUTH_ACKNOWLEDGE,
    contract::OP_TERMINAL_PREPARE,
    contract::OP_TERMINAL_HANDOFF,
    contract::OP_TERMINAL_INTERACTION,
    contract::OP_TERMINAL_CONTINUE,
    contract::OP_TERMINAL_REAPED,
    contract::OP_TERMINAL_ACKNOWLEDGE,
];

/// Whether `operation` is an authentication operation (see [`AUTH_OPERATIONS`]).
#[must_use]
pub fn is_auth_operation(operation: &str) -> bool {
    AUTH_OPERATIONS
        .iter()
        .any(|candidate| candidate.as_str() == operation)
}

/// A frame that could not be encoded, exceeded the bound, or did not decode as the expected
/// message. Carries no payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidFrame;

impl std::fmt::Display for InvalidFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid managed-session frame")
    }
}

impl std::error::Error for InvalidFrame {}

/// Build a frame from an encoded message, then zeroize the message: it may hold
/// authentication material the frame now owns.
fn seal(
    message: &mut Vec<u8>,
    build: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, InvalidFrame> {
    let frame = build(message);
    message.zeroize();
    match frame {
        Some(frame) if frame.len() <= MAX_HARNESS_WIRE_BYTES => Ok(frame),
        Some(mut frame) => {
            frame.zeroize();
            Err(InvalidFrame)
        }
        None => Err(InvalidFrame),
    }
}

/// The checked request frame of endpoint `E` carrying `request`.
///
/// # Errors
///
/// Returns [`InvalidFrame`] when the request cannot be encoded or its frame exceeds the bound.
pub fn request_frame<E: TypedServiceEndpoint>(request: &E::Request) -> Result<Vec<u8>, InvalidFrame>
where
    E::Request: Serialize,
{
    let mut message = bmux_plugin_sdk::encode_service_message(request).map_err(|_| InvalidFrame)?;
    seal(&mut message, |message| {
        bmux_plugin_sdk::service_contract::encode(
            E::INTERFACE_ID.as_str(),
            E::SERVICE_CONTRACT,
            message,
        )
        .ok()
    })
}

/// Decode endpoint `E`'s checked request frame. Callers validate the decoded request.
///
/// # Errors
///
/// Returns [`InvalidFrame`] for an oversized frame, another interface or contract, or a
/// message that is not `E`'s request.
pub fn decode_request_frame<E: TypedServiceEndpoint>(
    frame: &[u8],
) -> Result<E::Request, InvalidFrame>
where
    E::Request: DeserializeOwned,
{
    if frame.len() > MAX_HARNESS_WIRE_BYTES {
        return Err(InvalidFrame);
    }
    bmux_plugin_sdk::service_contract::decode_for(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        frame,
    )
    .and_then(bmux_plugin_sdk::decode_service_message)
    .map_err(|_| InvalidFrame)
}

/// The checked response frame of endpoint `E` carrying `response`.
///
/// # Errors
///
/// Returns [`InvalidFrame`] when the response cannot be encoded or its frame exceeds the bound.
pub fn response_frame<E: TypedServiceEndpoint>(
    response: &E::Response,
) -> Result<Vec<u8>, InvalidFrame>
where
    E::Response: Serialize,
{
    let mut message =
        bmux_plugin_sdk::encode_service_message(response).map_err(|_| InvalidFrame)?;
    seal(&mut message, |message| {
        Some(bmux_plugin_sdk::service_contract::encode_response(message))
    })
}

/// Decode endpoint `E`'s checked response frame. Callers validate it against their request.
///
/// # Errors
///
/// Returns [`InvalidFrame`] for an oversized frame or a message that is not `E`'s response.
pub fn decode_response_frame<E: TypedServiceEndpoint>(
    frame: &[u8],
) -> Result<E::Response, InvalidFrame>
where
    E::Response: DeserializeOwned,
{
    if frame.len() > MAX_HARNESS_WIRE_BYTES {
        return Err(InvalidFrame);
    }
    bmux_plugin_sdk::service_contract::decode_response(frame)
        .and_then(bmux_plugin_sdk::decode_service_message)
        .map_err(|_| InvalidFrame)
}

/// The operations carrying one [`ManagedSessionCall`] and answered by a
/// `HarnessServiceResponse`, with the harness kinds each admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOperation {
    /// `start`: `open`.
    Start,
    /// `inspect`: `inspect`, `observe` or `reconcile`.
    Inspect,
    /// `followup`: `submit`.
    Followup,
    /// `respond`: `respond`.
    Respond,
    /// `interrupt`: `interrupt`.
    Interrupt,
    /// `observe`: `observe`.
    Observe,
    /// `close`: `close`.
    Close,
    /// `reconcile`: `reconcile`.
    Reconcile,
    /// `configure`: `configure`; interactive clients only.
    Configure,
}

macro_rules! call_operations {
    ($($variant:ident => $op:ident, $endpoint:ident, $request:ident;)+) => {
        impl CallOperation {
            /// Every call operation.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The contract operation name.
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => {
                        static OPERATION: bmux_plugin_sdk::OperationId = contract::$op;
                        OPERATION.as_str()
                    })+
                }
            }

            /// The call operation named `operation`, if it is one.
            #[must_use]
            pub fn from_operation(operation: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|candidate| candidate.as_str() == operation)
            }

            /// The checked request frame sending `call` to this operation. Validate first.
            ///
            /// # Errors
            ///
            /// Returns [`InvalidFrame`] when the call cannot be encoded within the bound.
            pub fn request_frame(self, call: &ManagedSessionCall) -> Result<Vec<u8>, InvalidFrame> {
                match self {
                    $(Self::$variant => request_frame::<contract::client::$endpoint>(
                        &contract::client::$request { call: call.clone() },
                    ),)+
                }
            }

            /// Decode and validate a call frame sent to this operation.
            ///
            /// # Errors
            ///
            /// Returns why the frame or the call it carries is refused.
            pub fn decode_frame(self, frame: &[u8]) -> Result<ManagedSessionCall, &'static str> {
                let call = match self {
                    $(Self::$variant => decode_request_frame::<contract::client::$endpoint>(frame)
                        .map(|request| request.call),)+
                }
                .map_err(|_| "invalid managed session request")?;
                call.validate(self)?;
                Ok(call)
            }
        }
    };
}

call_operations! {
    Start => OP_START, StartEndpoint, StartRequest;
    Inspect => OP_INSPECT, InspectEndpoint, InspectRequest;
    Followup => OP_FOLLOWUP, FollowupEndpoint, FollowupRequest;
    Respond => OP_RESPOND, RespondEndpoint, RespondRequest;
    Interrupt => OP_INTERRUPT, InterruptEndpoint, InterruptRequest;
    Observe => OP_OBSERVE, ObserveEndpoint, ObserveRequest;
    Close => OP_CLOSE, CloseEndpoint, CloseRequest;
    Reconcile => OP_RECONCILE, ReconcileEndpoint, ReconcileRequest;
    Configure => OP_CONFIGURE, ConfigureEndpoint, ConfigureRequest;
}

impl CallOperation {
    /// Whether this operation carries a harness request of `kind`.
    #[must_use]
    pub const fn admits(self, kind: &HarnessRequestKind) -> bool {
        matches!(
            (self, kind),
            (Self::Start, HarnessRequestKind::Open { .. })
                | (
                    Self::Inspect,
                    HarnessRequestKind::Inspect
                        | HarnessRequestKind::Observe { .. }
                        | HarnessRequestKind::Reconcile { .. }
                )
                | (Self::Followup, HarnessRequestKind::Submit { .. })
                | (Self::Respond, HarnessRequestKind::Respond { .. })
                | (Self::Interrupt, HarnessRequestKind::Interrupt { .. })
                | (Self::Configure, HarnessRequestKind::Configure { .. })
                | (Self::Observe, HarnessRequestKind::Observe { .. })
                | (Self::Close, HarnessRequestKind::Close { .. })
                | (Self::Reconcile, HarnessRequestKind::Reconcile { .. })
        )
    }
}

/// A bounded identity or cursor: nonempty, at most [`MAX_HARNESS_ID_BYTES`], unpadded and free
/// of control characters.
fn bounded_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HARNESS_ID_BYTES
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

impl ManagedSessionCall {
    /// Validate shared native semantics for `operation` without deriving caller or owner
    /// authority.
    ///
    /// # Errors
    ///
    /// Rejects an invalid harness request, an open carrying a caller-supplied context, a kind
    /// `operation` does not carry, a mutation whose identity is not the request's correlation,
    /// a parent association outside creation and malformed association hints.
    pub fn validate(&self, operation: CallOperation) -> Result<(), &'static str> {
        self.harness
            .validate()
            .map_err(|_| "invalid harness contract")?;
        // The host composes an open's context for each delivery and never retains it; a
        // caller cannot supply one.
        if matches!(&self.harness.kind, HarnessRequestKind::Open { request: open } if open.context.is_some())
        {
            return Err("managed open context is host-composed");
        }
        if !operation.admits(&self.harness.kind) {
            return Err("managed session operation mismatch");
        }
        let mutation_id = match &self.harness.kind {
            HarnessRequestKind::Open { request } => Some(request.open_id.as_str()),
            HarnessRequestKind::Submit { submission, .. } => {
                Some(submission.submission_id.as_str())
            }
            HarnessRequestKind::Respond { response, .. } => Some(response.response_id.as_str()),
            HarnessRequestKind::Interrupt { request } | HarnessRequestKind::Close { request } => {
                Some(request.mutation_id.as_str())
            }
            HarnessRequestKind::Configure { request } => Some(request.mutation_id.as_str()),
            _ => None,
        };
        if mutation_id.is_some_and(|id| id != self.harness.request_id) {
            return Err("mutation correlation mismatch");
        }
        if self.parent_session_id.is_some() && operation != CallOperation::Start {
            return Err("parent association is creation-only");
        }
        for hint in [
            &self.parent_session_id,
            &self.assistance_destination_session_id,
        ]
        .into_iter()
        .flatten()
        {
            hint.parse::<bcode_session_models::SessionId>()
                .map_err(|_| "invalid session association")?;
        }
        Ok(())
    }
}

impl ManagedSessionPollRequest {
    /// Validate shape only; the host admits the caller and canonical ownership.
    ///
    /// # Errors
    ///
    /// Rejects an invalid identity, a zero generation or a zero or excessive page size.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !bounded_identity(&self.instance_id)
            || self.generation == 0
            || self.limit == 0
            || usize::from(self.limit) > MAX_HARNESS_OBSERVATIONS
        {
            return Err("invalid managed poll request");
        }
        Ok(())
    }
}

impl ManagedSessionRecoveryRequest {
    /// Validate bounded shape, never caller authority or prior owner quiescence.
    ///
    /// # Errors
    ///
    /// Rejects malformed identities and invalid or overflowing generation expectations.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.expected_generation == 0
            || self.expected_generation == u64::MAX
            || !bounded_identity(&self.instance_id)
            || !bounded_identity(&self.recovery_id)
        {
            return Err("invalid managed recovery request");
        }
        Ok(())
    }
}

impl ManagedSessionHistoryRequest {
    /// Validate an offline history page request.
    ///
    /// # Errors
    ///
    /// Rejects zero or excessive page sizes and unbounded cursors.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.limit == 0
            || usize::from(self.limit) > MAX_HARNESS_OBSERVATIONS
            || self.after.as_ref().is_some_and(|cursor| {
                cursor.len() > MAX_HARNESS_ID_BYTES || cursor.chars().any(char::is_control)
            })
        {
            return Err("history bounds exceeded");
        }
        Ok(())
    }
}

impl ManagedSessionTargetSnapshot {
    /// Validate exact target ownership without promoting a prepared target to confirmed.
    ///
    /// # Errors
    ///
    /// Rejects malformed instances and targets, and session or instance mismatches.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        self.instance.validate()?;
        self.target
            .validate_owner(&self.session_id.to_string(), self.target.generation())?;
        if self.target.instance_id() != self.instance.instance_id {
            return Err(HarnessContractError::InvalidShape);
        }
        Ok(())
    }
}

impl ManagedWithdrawQueuedInputRequest {
    /// Validate the withdrawn submission identity.
    ///
    /// # Errors
    ///
    /// Rejects an empty, oversized or malformed identity.
    pub fn validate(&self) -> Result<(), &'static str> {
        if bounded_identity(&self.submission_id) {
            Ok(())
        } else {
            Err("invalid queued input identity")
        }
    }
}

impl ManagedCandidatesRequest {
    /// Validate correlation before any plugin inspection.
    ///
    /// # Errors
    ///
    /// Rejects empty, excessive or malformed identities.
    pub fn validate(&self) -> Result<(), &'static str> {
        if bounded_identity(&self.request_id) {
            Ok(())
        } else {
            Err("invalid candidate discovery identity")
        }
    }
}

impl ManagedExecutionCatalogRequest {
    /// Validate bounded identities before any discovery I/O.
    ///
    /// # Errors
    ///
    /// Rejects malformed identities, duplicate instances and more than 16 instances.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !bounded_identity(&self.request_id)
            || self.instances.len() > 16
            || self
                .provider_plugin_id
                .as_ref()
                .is_some_and(|id| !bounded_identity(id))
            || self
                .model_id
                .as_ref()
                .is_some_and(|id| !bounded_identity(id))
        {
            return Err("invalid execution catalog request");
        }
        let mut instances = BTreeSet::new();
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
    ///
    /// # Errors
    ///
    /// Rejects resume, a caller-supplied context, a generation other than 1, parent assistance,
    /// a malformed selection or harness contract, a foreign route or account, and an invalid
    /// open, session or parent identity.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.open.open_id.is_empty() || self.open.open_id.len() > MAX_HARNESS_ID_BYTES {
            return Err("invalid selected start open identity");
        }
        if !bounded_identity(&self.selection.model_id)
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
        if self.parent_session_id == Some(session.into()) {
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

impl ManagedAuthRequest {
    /// Validate the instance identity.
    ///
    /// # Errors
    ///
    /// Rejects an empty or oversized instance identity.
    pub fn validate(&self) -> Result<(), &'static str> {
        auth_instance(&self.instance_id)
    }
}

impl ManagedAuthFlowRequest {
    /// Validate the instance identity.
    ///
    /// # Errors
    ///
    /// Rejects an empty or oversized instance identity.
    pub fn validate(&self) -> Result<(), &'static str> {
        auth_instance(&self.instance_id)
    }
}

impl ManagedAuthContinueRequest {
    /// Validate the instance identity and the bounds of any sensitive input.
    ///
    /// # Errors
    ///
    /// Rejects an empty or oversized instance identity and invalid sensitive input.
    pub fn validate(&self) -> Result<(), &'static str> {
        auth_instance(&self.instance_id)?;
        if self.input.as_ref().is_some_and(|input| !input.is_valid()) {
            return Err("invalid sensitive authentication input");
        }
        Ok(())
    }
}

const fn auth_instance(instance_id: &str) -> Result<(), &'static str> {
    if instance_id.is_empty() || instance_id.len() > MAX_HARNESS_ID_BYTES {
        return Err("invalid managed auth instance");
    }
    Ok(())
}

impl ManagedTerminalPrepareRequest {
    /// Validate the login extension interface identity.
    ///
    /// # Errors
    ///
    /// Rejects an empty or oversized interface identity.
    pub const fn validate(&self) -> Result<(), &'static str> {
        if self.interface_id.is_empty() || self.interface_id.len() > MAX_HARNESS_ID_BYTES {
            return Err("invalid terminal login interface");
        }
        Ok(())
    }
}

impl ManagedTerminalRequest {
    /// Validate the interaction and interface identities. Only an interaction read may omit
    /// the interaction identity.
    ///
    /// # Errors
    ///
    /// Rejects a missing interaction identity (unless `interaction_read`) and empty or
    /// oversized identities.
    pub const fn validate(&self, interaction_read: bool) -> Result<(), &'static str> {
        if (self.interaction_id.is_empty() && !interaction_read)
            || self.interaction_id.len() > MAX_HARNESS_ID_BYTES
            || self.interface_id.is_empty()
            || self.interface_id.len() > MAX_HARNESS_ID_BYTES
        {
            return Err("invalid terminal login request");
        }
        Ok(())
    }
}

impl ManagedDelegationBindingRequest {
    /// Validate bounded identity shape only.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessContractError::InvalidIdentity`] for an empty, oversized,
    /// control-character or padded session identity.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        delegated_identity(&self.session_id)
    }
}

impl ManagedDelegationBinding {
    /// Validate exact target, session and instance agreement without promoting a prepared
    /// target.
    ///
    /// # Errors
    ///
    /// Rejects malformed instances or targets; [`HarnessContractError::WrongOwner`] when the
    /// target names another session, [`HarnessContractError::InvalidShape`] another instance.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        self.instance.validate()?;
        self.target
            .validate_owner(&self.session_id, self.target.generation())?;
        if self.target.instance_id() != self.instance.instance_id {
            return Err(HarnessContractError::InvalidShape);
        }
        Ok(())
    }
}

impl ManagedDelegationBindingResponse {
    /// Validate the optional binding against the requested session.
    ///
    /// # Errors
    ///
    /// Rejects malformed bindings; [`HarnessContractError::WrongOwner`] when the binding names
    /// another session.
    pub fn validate_for(
        &self,
        request: &ManagedDelegationBindingRequest,
    ) -> Result<(), HarnessContractError> {
        if let Some(binding) = &self.binding {
            binding.validate()?;
            if binding.session_id != request.session_id {
                return Err(HarnessContractError::WrongOwner);
            }
        }
        Ok(())
    }
}

impl ManagedDelegationHistoryRequest {
    /// Validate bounded identity, cursor and page size.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessContractError::InvalidIdentity`] for malformed identities or cursors
    /// and [`HarnessContractError::BoundsExceeded`] for a zero or excessive page size.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        delegated_identity(&self.session_id)?;
        if let Some(cursor) = &self.after {
            delegated_identity(cursor)?;
        }
        if self.limit == 0 || usize::from(self.limit) > MAX_HARNESS_OBSERVATIONS {
            return Err(HarnessContractError::BoundsExceeded);
        }
        Ok(())
    }

    /// Validate a returned page against this request.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessContractError::BoundsExceeded`] for oversized pages and
    /// [`HarnessContractError::WrongOwner`] for observations of another session; rejects
    /// malformed or duplicate observations and malformed cursors.
    pub fn validate_page(&self, page: &HarnessObservationPage) -> Result<(), HarnessContractError> {
        if page.observations.len() > usize::from(self.limit) {
            return Err(HarnessContractError::BoundsExceeded);
        }
        let mut seen = BTreeSet::new();
        for observation in &page.observations {
            observation.validate()?;
            if observation.session_id != self.session_id {
                return Err(HarnessContractError::WrongOwner);
            }
            if !seen.insert(&observation.observation_id) {
                return Err(HarnessContractError::InvalidShape);
            }
        }
        if let Some(cursor) = &page.next_after {
            delegated_identity(cursor)?;
        }
        Ok(())
    }
}

fn delegated_identity(value: &str) -> Result<(), HarnessContractError> {
    if bounded_identity(value) {
        Ok(())
    } else {
        Err(HarnessContractError::InvalidIdentity)
    }
}

mod wire;

#[cfg(test)]
mod tests;
