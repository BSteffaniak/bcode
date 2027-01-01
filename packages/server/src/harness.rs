//! Host-owned managed external session application/runtime.
//!
//! This module never enters the Bcode model loop or dispatches observed native tools.
//! Mutating native calls are preceded by a canonical, ownership-fenced delivery marker.
//! A dropped future or lost reply therefore leaves reconciliation evidence, not replay authority.

mod activity;
pub(crate) use activity::{Reservation, Silence};
mod admission;
mod application;
mod assistance;
mod auth_inspection;
mod bridged_calls;
mod canonical;
pub(crate) mod configuration_views;
mod context;
pub(crate) mod execution_catalog;
mod failure_detector;
mod grant_watch;
mod history;
mod live;
mod native_approvals;
pub(crate) mod native_policy;
mod observation_watch;

/// Explicit graceful-restart recovery is published. It still requires canonical recovery
/// storage, exact physical release evidence and every admission fence in the recovery route.
pub(crate) const fn recovery_published() -> bool {
    bcode_session_models::external_harness::recovery_storage_available()
}
/// The configuration an existing conversation's native agent runs under (with registered
/// native installations), for plugin calls made outside an owner-scoped operation.
/// # Errors
/// Rejects stale owners and unavailable configuration.
pub(crate) async fn owner_configuration_view(
    state: &std::sync::Arc<crate::ServerState>,
    owner: &HarnessOwner,
) -> Result<bcode_plugin::PluginServiceConfigView, ManagedHarnessError> {
    configuration_views::for_owner(state, owner).await
}

/// The configuration a caller's managed operation runs under, with registered native
/// installations, as session creation uses.
/// # Errors
/// Rejects absent callers and unavailable or unverified configuration.
pub(crate) async fn caller_configuration_view(
    state: &std::sync::Arc<crate::ServerState>,
    caller: &crate::harness_dispatch::ManagedCaller,
) -> Result<bcode_plugin::PluginServiceConfigView, ManagedHarnessError> {
    configuration_views::for_caller(state, caller).await
}
mod refused;
mod registrations;
pub(crate) use registrations::{
    commit as commit_registration, resolution as registration_resolution,
    snapshot as registration_snapshot,
};
pub(crate) mod opening;
pub(crate) use opening::{ExternalAgentState, external_agent_state};
mod policy;
mod runtime;
mod store;
mod tool_invocation;
mod tool_queue;
mod transport;
pub(crate) use failure_detector::HarnessFailureDetector;
pub(crate) use observation_watch::{ObservationFailures, ObservationWatches};
pub use tool_invocation::{ManagedToolBridge, ManagedToolEndpoint};
pub(crate) use tool_queue::ToolQueueHost;
pub(crate) use transport::{with_credential_admission, with_owner_configuration};

#[cfg(test)]
mod auth_status_tests;
#[cfg(test)]
pub(crate) mod canonical_tests;
#[cfg(test)]
mod test_tool_queue;
#[cfg(test)]
mod tests;

pub use admission::{CanonicalManagedAdmission, install_canonical_backend};
pub use application::ManagedHarnessApplication;
pub(crate) use application::drain_delegated_observations;
pub use assistance::ParentAssistanceAuthorization;
pub use auth_inspection::{
    HarnessAuthAdmissionEvidence, HarnessNativeLoginState, InspectedHarnessAuth,
    validate_client_terminal,
};
pub use bridged_calls::BridgedCalls;
pub use canonical::CanonicalHarnessStore;
pub use history::canonical_history;
pub use native_approvals::Delivery;
pub use runtime::ManagedHarnessRuntime;
pub use store::{DeliveryClaim, HarnessOwner, ManagedHarnessStore, ManagedSession};
pub use transport::{
    HarnessPluginTransport, ManagedHarnessError, ManagedHarnessTransport,
    SensitiveHarnessAuthRequest,
};
