//! Request-only milestone host bridge payloads.
//!
//! The contract (`session-milestones-host/v1`, [`contract`]) is declared in
//! `bpdl/session-milestones-host.bpdl`. The host serves it over the invocation bridge, so a
//! call carries the JSON of the generated request frame ([`MilestonesHostRequest::bridge_call`])
//! and the host reads it back ([`MilestonesHostRequest::from_bridge_call`]).
//!
//! The plugin-owned policy the host consults before and after generation
//! (`session-milestones-policy/v1`, [`policy_contract`]) is declared in
//! `bpdl/session-milestones-policy.bpdl` and crosses as checked frames.

pub use crate::auxiliary_generation::{AuxiliaryGenerationRequest, AuxiliaryGenerationResult};

use bcode_session_models::SessionId;

/// The milestones host contract generated from `bpdl/session-milestones-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_milestones_host.rs"));
}

/// The milestone policy contract generated from `bpdl/session-milestones-policy.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod policy_bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_milestones_policy.rs"));
}

/// Interface identity, operations and endpoints of `session-milestones-policy/v1`: `decide`,
/// `prompt` and `validate`.
pub use policy_bpdl::session_milestones_policy as policy_contract;

/// The registration that declares the `session-milestones-policy/v1` contract the policy
/// plugin serves.
#[must_use]
pub const fn policy_service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        policy_contract::INTERFACE_ID,
        policy_contract::SERVICE_CONTRACT,
        policy_bpdl::SERVICE_PACKAGES,
    )
}

/// Interface identity, operations and endpoints of `session-milestones-host/v1`.
pub use bpdl::session_milestones_host as contract;
/// Bounded plain-text result; never exposes model prompt or provider errors.
pub use bpdl::session_milestones_host::MilestonesHostResponse;

/// Plugin command request; the host owns identities, source ranges and persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MilestonesHostRequest {
    /// One bounded read page, formatted by host from canonical values.
    Read {
        /// Canonical session.
        session_id: SessionId,
    },
    /// Explicit paid generation under opt-in policy and ordinary host authorization.
    Generate {
        /// Canonical session.
        session_id: SessionId,
    },
    /// Automatic evaluation requested by an authenticated settled-turn observer.
    EvaluateSettled {
        /// Canonical session.
        session_id: SessionId,
    },
}

impl MilestonesHostRequest {
    /// The session the request applies to.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        match self {
            Self::Read { session_id }
            | Self::Generate { session_id }
            | Self::EvaluateSettled { session_id } => *session_id,
        }
    }

    /// The contract operation and bridge payload (the generated request frame's JSON).
    #[must_use]
    pub fn bridge_call(&self) -> (String, serde_json::Value) {
        let operation = match self {
            Self::Read { .. } => contract::OP_READ,
            Self::Generate { .. } => contract::OP_GENERATE,
            Self::EvaluateSettled { .. } => contract::OP_EVALUATE_SETTLED,
        };
        let request = contract::MilestonesHostRequest {
            session_id: self.session_id().into(),
        };
        // Every operation takes the same request record as its only parameter.
        let payload = serde_json::json!({ "request": request });
        (operation.as_str().to_owned(), payload)
    }

    /// Read a bridge call of `operation` carrying `payload`; `None` when either is not the
    /// contract's.
    #[must_use]
    pub fn from_bridge_call(operation: &str, payload: serde_json::Value) -> Option<Self> {
        let contract::client::ReadRequest { request } = serde_json::from_value(payload).ok()?;
        let session_id = SessionId::from(request.session_id);
        if operation == contract::OP_READ.as_str() {
            Some(Self::Read { session_id })
        } else if operation == contract::OP_GENERATE.as_str() {
            Some(Self::Generate { session_id })
        } else if operation == contract::OP_EVALUATE_SETTLED.as_str() {
            Some(Self::EvaluateSettled { session_id })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_cross_the_bridge_by_operation() {
        let session_id = SessionId::new();
        for request in [
            MilestonesHostRequest::Read { session_id },
            MilestonesHostRequest::Generate { session_id },
            MilestonesHostRequest::EvaluateSettled { session_id },
        ] {
            let (operation, payload) = request.bridge_call();
            assert_eq!(
                MilestonesHostRequest::from_bridge_call(&operation, payload),
                Some(request)
            );
        }
        let (_, payload) = MilestonesHostRequest::Read { session_id }.bridge_call();
        assert_eq!(
            MilestonesHostRequest::from_bridge_call("request", payload),
            None
        );
        assert_eq!(
            MilestonesHostRequest::from_bridge_call(
                contract::OP_READ.as_str(),
                serde_json::json!({"request": {"session_id": session_id, "extra": 1}})
            ),
            None
        );
    }
}
