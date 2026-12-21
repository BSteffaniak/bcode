//! Conversions between the generated records and the domain types they mirror.
//!
//! The execution catalog types (`bcode_model::execution`) are validated and configured
//! domain types, and held native input is stored by the session store; both stay hand-written
//! and cross the contract through these conversions.

use bcode_model::execution as domain;
use bcode_session_models::external_harness::QueuedNativeInput as StoredQueuedInput;

use super::{
    ExecutionAttemptEligibility, ExecutionBillingRoute, ExecutionModel, ExecutionModelAccess,
    ExecutionModelProvenance, ExecutionModelReadiness, ExecutionModelSelection, ExecutionRoute,
    QueuedNativeInput, ResolvedExecutionModel,
};

impl From<domain::ExecutionRoute> for ExecutionRoute {
    fn from(route: domain::ExecutionRoute) -> Self {
        match route {
            domain::ExecutionRoute::ModelProvider { provider_plugin_id } => {
                Self::ModelProvider { provider_plugin_id }
            }
            domain::ExecutionRoute::ManagedHarness {
                instance_id,
                plugin_id,
            } => Self::ManagedHarness {
                instance_id,
                plugin_id,
            },
        }
    }
}

impl From<ExecutionRoute> for domain::ExecutionRoute {
    fn from(route: ExecutionRoute) -> Self {
        match route {
            ExecutionRoute::ModelProvider { provider_plugin_id } => {
                Self::ModelProvider { provider_plugin_id }
            }
            ExecutionRoute::ManagedHarness {
                instance_id,
                plugin_id,
            } => Self::ManagedHarness {
                instance_id,
                plugin_id,
            },
        }
    }
}

/// Map each listed case of one unit enum to the same case of the other, both ways.
macro_rules! unit_enum {
    ($domain:ident <-> $wire:ident { $($case:ident),+ $(,)? }) => {
        impl From<domain::$domain> for $wire {
            fn from(value: domain::$domain) -> Self {
                match value {
                    $(domain::$domain::$case => Self::$case,)+
                }
            }
        }

        impl From<$wire> for domain::$domain {
            fn from(value: $wire) -> Self {
                match value {
                    $($wire::$case => Self::$case,)+
                }
            }
        }
    };
}

unit_enum!(ExecutionBillingRoute <-> ExecutionBillingRoute {
    Unknown,
    ProviderApi,
    NativeSubscription,
    Api,
});
unit_enum!(ExecutionModelProvenance <-> ExecutionModelProvenance {
    ProviderCatalog,
    HarnessDiscovery,
    Configuration,
});
unit_enum!(ExecutionModelAccess <-> ExecutionModelAccess {
    Unknown,
    Confirmed,
    Unavailable,
});
unit_enum!(ExecutionAttemptEligibility <-> ExecutionAttemptEligibility {
    EligibleToAttempt,
    ModelAccessConfirmed,
});

impl From<domain::ExecutionModelReadiness> for ExecutionModelReadiness {
    fn from(readiness: domain::ExecutionModelReadiness) -> Self {
        match readiness {
            domain::ExecutionModelReadiness::Ready => Self::Ready,
            domain::ExecutionModelReadiness::RouteReady { model_access } => Self::RouteReady {
                model_access: model_access.into(),
            },
            domain::ExecutionModelReadiness::Unavailable => Self::Unavailable,
            domain::ExecutionModelReadiness::Unknown => Self::Unknown,
        }
    }
}

impl From<ExecutionModelReadiness> for domain::ExecutionModelReadiness {
    fn from(readiness: ExecutionModelReadiness) -> Self {
        match readiness {
            ExecutionModelReadiness::Ready => Self::Ready,
            ExecutionModelReadiness::RouteReady { model_access } => Self::RouteReady {
                model_access: model_access.into(),
            },
            ExecutionModelReadiness::Unavailable => Self::Unavailable,
            ExecutionModelReadiness::Unknown => Self::Unknown,
        }
    }
}

impl From<domain::ExecutionModel> for ExecutionModel {
    fn from(model: domain::ExecutionModel) -> Self {
        Self {
            model: model.model,
            route: model.route.into(),
            account_reference: model.account_reference,
            billing_route: model.billing_route.into(),
            native_model_id: model.native_model_id,
            confirmed_model_id: model.confirmed_model_id,
            provenance: model.provenance.into(),
            readiness: model.readiness.into(),
        }
    }
}

impl From<ExecutionModel> for domain::ExecutionModel {
    fn from(model: ExecutionModel) -> Self {
        Self {
            model: model.model,
            route: model.route.into(),
            account_reference: model.account_reference,
            billing_route: model.billing_route.into(),
            native_model_id: model.native_model_id,
            confirmed_model_id: model.confirmed_model_id,
            provenance: model.provenance.into(),
            readiness: model.readiness.into(),
        }
    }
}

impl From<domain::ExecutionModelSelection> for ExecutionModelSelection {
    fn from(selection: domain::ExecutionModelSelection) -> Self {
        Self {
            model_id: selection.model_id,
            route: selection.route.map(Into::into),
            account_reference: selection.account_reference,
        }
    }
}

impl From<ExecutionModelSelection> for domain::ExecutionModelSelection {
    fn from(selection: ExecutionModelSelection) -> Self {
        Self {
            model_id: selection.model_id,
            route: selection.route.map(Into::into),
            account_reference: selection.account_reference,
        }
    }
}

impl From<domain::ResolvedExecutionModel> for ResolvedExecutionModel {
    fn from(resolved: domain::ResolvedExecutionModel) -> Self {
        Self {
            requested: resolved.requested.into(),
            target: resolved.target.into(),
            eligibility: resolved.eligibility.into(),
        }
    }
}

impl From<ResolvedExecutionModel> for domain::ResolvedExecutionModel {
    fn from(resolved: ResolvedExecutionModel) -> Self {
        Self {
            requested: resolved.requested.into(),
            target: resolved.target.into(),
            eligibility: resolved.eligibility.into(),
        }
    }
}

impl From<StoredQueuedInput> for QueuedNativeInput {
    fn from(input: StoredQueuedInput) -> Self {
        Self {
            submission_id: input.submission_id,
            attempt_id: input.attempt_id,
            text: input.text,
            queued_at_ms: input.queued_at_ms,
        }
    }
}

impl From<QueuedNativeInput> for StoredQueuedInput {
    fn from(input: QueuedNativeInput) -> Self {
        Self {
            submission_id: input.submission_id,
            attempt_id: input.attempt_id,
            text: input.text,
            queued_at_ms: input.queued_at_ms,
        }
    }
}
