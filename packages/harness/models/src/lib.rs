#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Renderer-neutral managed harness protocol. Identity is not execution authority.
//! Host admission and durable ownership fencing must precede every mutation.
//! Unknown versions and variants fail closed; an uncertain receipt never authorizes replay.

mod execution;
mod lifecycle;
mod live;
pub use live::*;
mod recovery;
pub use execution::*;
pub use recovery::*;
mod retention;
pub use retention::*;
mod candidates;
pub use candidates::*;
mod model_selection;
pub use model_selection::*;
mod service;
mod terminal_auth;
mod tool_invocation;
mod tool_queue;
mod usage_limit;
pub use lifecycle::*;
pub use service::*;
pub use tool_invocation::*;
pub use tool_queue::*;
pub use usage_limit::*;

use serde::{Deserialize, Serialize};

/// The harness contracts generated from `bpdl/harness.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/harness.rs"));
}
/// Interface identity, operations and endpoints of `harness/v1`.
pub use bpdl::harness as contract;
pub use bpdl::harness::{
    HarnessActivity, HarnessApprovalInput, HarnessAssistanceGrant, HarnessAttemptIdentity,
    HarnessAttention, HarnessAuthAdmissionEvidence, HarnessAuthBinding, HarnessAuthRequest,
    HarnessAuthStep, HarnessCanonicalAck, HarnessCapabilities, HarnessCapability, HarnessChoice,
    HarnessCompleteness, HarnessCompletionRequirement, HarnessConfigureRequest,
    HarnessConnectivity, HarnessContext, HarnessContinuation, HarnessControlRequest,
    HarnessDeliveryState, HarnessExecutionEvent, HarnessExecutionStatus, HarnessFailure,
    HarnessHydrationReply, HarnessHydrationRequest, HarnessHydrationResolution, HarnessInspection,
    HarnessInstance, HarnessInteraction, HarnessInteractionKind, HarnessInventoryConsistency,
    HarnessInventoryPage, HarnessLiveStream, HarnessLiveUpdate, HarnessNativeCall,
    HarnessNativeLoginState, HarnessNativeReference, HarnessNativeReferenceKind,
    HarnessNativeVerdict, HarnessNativeVerdictKind, HarnessNotificationState, HarnessObservation,
    HarnessObservationKind, HarnessObservationPage, HarnessObserveRequest, HarnessOpenRequest,
    HarnessOperation, HarnessPermissionMode, HarnessPlacement, HarnessPreparedSession,
    HarnessReceipt, HarnessReconcileRequest, HarnessReconciliation, HarnessRequest,
    HarnessRequestKind, HarnessResponse, HarnessResponseValue, HarnessRetentionContext,
    HarnessRetentionPage, HarnessServiceResponse, HarnessServiceResponseKind,
    HarnessSessionBinding, HarnessSessionSetting, HarnessSessionTarget, HarnessSubmission,
    HarnessSupportLevel, HarnessTerminalDisposition, HarnessTrackingCoverage, HarnessWorkKind,
    HarnessWorkState, ManagedToolAdvertisement,
};
/// Interface identity, operations and endpoints of `harness-candidates/v1`.
pub use bpdl::harness_candidates as candidates_contract;
pub use bpdl::harness_candidates::{
    HarnessCandidateExecutableIdentity, HarnessCandidateReadiness, HarnessCandidatesRequest,
    HarnessCandidatesResponse, HarnessCandidatesResponseKind, HarnessInstallationCandidate,
    HarnessPrepareCandidateRequest, HarnessPrepareCandidateResponse,
    HarnessPrepareCandidateResponseKind, HarnessPreparedCandidate,
};
/// Interface identity, operations and endpoints of `harness-configuration/v1`.
pub use bpdl::harness_configuration as configuration_contract;
pub use bpdl::harness_configuration::{
    HarnessConfigurationFailure, HarnessInstanceCatalog, HarnessInstanceSelection,
    HarnessInstanceSetup, HarnessNativeSetup, HarnessNativeSetupRequest, HarnessPreparedInstance,
};
/// Interface identity, operations and endpoints of `harness-models/v1`.
pub use bpdl::harness_models as models_contract;
pub use bpdl::harness_models::{
    HarnessModel, HarnessModelEvidence, HarnessModelSelection, HarnessModelsRequest,
    HarnessModelsRequestKind, HarnessModelsResponse, HarnessModelsResponseKind,
};
/// Interface identity, operations and endpoints of `harness-recovery/v1`.
pub use bpdl::harness_recovery as recovery_contract;
pub use bpdl::harness_recovery::{
    HarnessRecoveryRequest, HarnessRecoveryRequestKind, HarnessRecoveryResponse,
    HarnessRecoveryResponseKind,
};
/// Interface identity, operations and endpoints of `harness-registrations/v1`.
pub use bpdl::harness_registrations as registrations_contract;
pub use bpdl::harness_registrations::{
    Registration, RegistrationCommit, RegistrationFailure, RegistrationResolution,
    RegistrationResolveRequest, RegistrationSnapshot,
};
/// Interface identity, operations and endpoints of `harness-terminal-auth/v1`.
pub use bpdl::harness_terminal_auth as terminal_auth_contract;
pub use bpdl::harness_terminal_auth::{
    HarnessLoginExecution, HarnessLoginMethod, HarnessLoginPlan, HarnessLoginReply,
    HarnessLoginRequest,
};
/// Interface identity, operations and endpoints of `harness-tool-queue/v1`.
pub use bpdl::harness_tool_queue as tool_queue_contract;
pub use bpdl::harness_tool_queue::{
    ManagedToolOperation, ManagedToolOutcome, ManagedToolQueueRequest, ManagedToolQueueResponse,
    ManagedToolQueueScope, ManagedToolRequest, ManagedToolResponse,
};

/// Vendor observation namespace for generic native context events.
///
/// Detail `{"code": "compacted"}` reports that the native agent summarized earlier turns,
/// dropping context the host added to them.
pub const NATIVE_CONTEXT_NAMESPACE: &str = "bcode.harness.context";
/// Vendor observation namespace of a turn that ended because of a usage limit that resets by
/// itself; see [`HarnessUsageLimit`].
pub const NATIVE_USAGE_LIMIT_NAMESPACE: &str = "bcode.harness.usage_limit";

/// Live evidence of a successful native interrupt control response. Only a literal
/// true in this namespace acknowledges a stop. It says nothing about tool effects.
pub const NATIVE_INTERRUPT_ACK_NAMESPACE: &str = "bcode.harness.interrupt_ack";

/// Display-only evidence about a tool announcement awaiting a start. A null detail clears it.
pub const NATIVE_TOOL_WAIT_NAMESPACE: &str = "bcode.harness.tool_wait";

/// A native tool for which the agent has given no start evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessToolWait {
    /// Bounded display name, without arguments.
    pub tool: String,
    /// Announcement time in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// Current envelope schema; other versions are rejected, not coerced.
pub const HARNESS_SCHEMA_VERSION: u16 = 1;
/// Maximum encoded request or response, checked before decoding.
pub const MAX_HARNESS_WIRE_BYTES: usize = 1024 * 1024;
/// Maximum UTF-8 bytes in an identity/cursor.
pub const MAX_HARNESS_ID_BYTES: usize = 256;
/// Maximum UTF-8 bytes in semantic text.
pub const MAX_HARNESS_TEXT_BYTES: usize = 64 * 1024;
/// Maximum bytes of the reason given to a native agent with an approval answer.
pub const MAX_HARNESS_REASON_BYTES: usize = 4 * 1024;
/// Maximum observations in one page.
pub const MAX_HARNESS_OBSERVATIONS: usize = 128;
/// Maximum choices, capability constraints, or native correlations.
pub const MAX_HARNESS_ITEMS: usize = 32;
/// Maximum serialized vendor detail bytes.
pub const MAX_HARNESS_VENDOR_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 bytes of compact native tool input JSON carried by a tool observation.
pub const MAX_HARNESS_TOOL_INPUT_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 bytes of an interaction's display-only native input preview.
pub const MAX_HARNESS_PREVIEW_BYTES: usize = 8 * 1024;
/// Largest total size of the whole approval inputs ([`HarnessApprovalInput`]) in one page.
pub const MAX_HARNESS_APPROVAL_INPUT_BYTES: usize = 256 * 1024;
/// Maximum native tool calls ([`HarnessNativeCall`]) in one page.
pub const MAX_HARNESS_NATIVE_CALLS: usize = MAX_HARNESS_ITEMS;
/// Largest total size of the encoded native tool calls in one page.
pub const MAX_HARNESS_NATIVE_CALL_BYTES: usize = 128 * 1024;
/// Maximum transient live updates carried beside one observation page.
pub const MAX_HARNESS_LIVE_UPDATES: usize = 128;
/// Code of the diagnostic with which a harness says that a turn failed because its usage limit is
/// reached. Hosts tell such a turn apart from one that failed for another reason.
pub const HARNESS_USAGE_LIMIT_DIAGNOSTIC: &str = "native_usage_limit";

/// Secret-safe protocol failure. Never contains raw native payloads or input values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessContractError {
    UnsupportedVersion,
    InvalidIdentity,
    BoundsExceeded,
    InvalidShape,
    StaleGeneration,
    WrongOwner,
    OperationMismatch,
}
impl std::fmt::Display for HarnessContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "harness contract violation: {self:?}")
    }
}
impl std::error::Error for HarnessContractError {}

pub(crate) fn id(value: &str) -> Result<(), HarnessContractError> {
    if value.is_empty()
        || value.len() > MAX_HARNESS_ID_BYTES
        || value.chars().any(char::is_control)
        || value.trim() != value
    {
        return Err(HarnessContractError::InvalidIdentity);
    }
    Ok(())
}
/// A reason given with an approval answer: bounded, and present only when it says something.
pub(crate) fn reason(value: &str) -> Result<(), HarnessContractError> {
    if value.trim().is_empty() || value.len() > MAX_HARNESS_REASON_BYTES {
        return Err(HarnessContractError::BoundsExceeded);
    }
    Ok(())
}
pub(crate) const fn text(value: &str) -> Result<(), HarnessContractError> {
    if value.len() > MAX_HARNESS_TEXT_BYTES {
        return Err(HarnessContractError::BoundsExceeded);
    }
    Ok(())
}
pub(crate) const fn bounded(value: &str, maximum: usize) -> Result<(), HarnessContractError> {
    if value.len() > maximum {
        return Err(HarnessContractError::BoundsExceeded);
    }
    Ok(())
}
pub(crate) fn wire<T: Serialize>(value: &T, maximum: usize) -> Result<(), HarnessContractError> {
    // Count without allocating an unbounded encoded buffer.
    struct Counter {
        bytes: usize,
        maximum: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes = self.bytes.saturating_add(bytes.len());
            if self.bytes > self.maximum {
                return Err(std::io::Error::other("bounded serialization exceeded"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter { bytes: 0, maximum }, value)
        .map_err(|_| HarnessContractError::BoundsExceeded)
}

/// Checked frames need the plugin SDK, which a browser build does not carry.
#[cfg(not(target_arch = "wasm32"))]
mod wire;
#[cfg(not(target_arch = "wasm32"))]
pub use wire::*;
