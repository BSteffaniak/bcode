//! Conversions between the interaction-controller domain types and the
//! `interaction-controller/v1` records.
//!
//! The durable records mirror the stored domain types field for field, so the stored form
//! is untouched. Semantic inputs and outputs cross as their JSON (`InteractionInput`, `InteractionOutput`,
//! owned by the tool models); one that does not read back is an invalid contract.

use super::{
    DurableInteractionBinding, DurableInteractionCapability, DurableInteractionRequest,
    DurableInvocationCompletion, InteractionControllerDiscovery,
    InteractionControllerDiscoveryRequest, InteractionControllerError,
    InteractionControllerRequest, InteractionControllerRoute, InteractionControllerTransition,
    ProducerInteractionCheckpoint, controller_contract as contract, durable_contract as durable,
};

impl From<contract::ControllerRoute> for InteractionControllerRoute {
    fn from(route: contract::ControllerRoute) -> Self {
        Self {
            producer_id: route.producer_id,
            exchange_schema: route.exchange_schema,
            min_schema_version: route.min_schema_version,
            max_schema_version: route.max_schema_version,
            interaction_kind: route.interaction_kind,
        }
    }
}

impl From<InteractionControllerRoute> for contract::ControllerRoute {
    fn from(route: InteractionControllerRoute) -> Self {
        Self {
            producer_id: route.producer_id,
            exchange_schema: route.exchange_schema,
            min_schema_version: route.min_schema_version,
            max_schema_version: route.max_schema_version,
            interaction_kind: route.interaction_kind,
        }
    }
}

impl From<contract::DiscoveryRequest> for InteractionControllerDiscoveryRequest {
    fn from(request: contract::DiscoveryRequest) -> Self {
        Self {
            version: request.version,
        }
    }
}

impl From<InteractionControllerDiscoveryRequest> for contract::DiscoveryRequest {
    fn from(request: InteractionControllerDiscoveryRequest) -> Self {
        Self {
            version: request.version,
        }
    }
}

impl From<contract::Discovery> for InteractionControllerDiscovery {
    fn from(discovery: contract::Discovery) -> Self {
        Self {
            version: discovery.version,
            routes: discovery.routes.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<InteractionControllerDiscovery> for contract::Discovery {
    fn from(discovery: InteractionControllerDiscovery) -> Self {
        Self {
            version: discovery.version,
            routes: discovery.routes.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<contract::OpenRequest> for InteractionControllerRequest {
    fn from(request: contract::OpenRequest) -> Self {
        Self::Open {
            version: request.version,
            route: request.route.into(),
            schema_version: request.schema_version,
            payload: request.payload,
        }
    }
}

impl TryFrom<contract::InputRequest> for InteractionControllerRequest {
    type Error = InteractionControllerError;

    fn try_from(request: contract::InputRequest) -> Result<Self, Self::Error> {
        Ok(Self::Input {
            version: request.version,
            route: request.route.into(),
            state: request.state,
            input: serde_json::from_value(request.input)
                .map_err(|_| InteractionControllerError::InvalidContract)?,
        })
    }
}

/// One controller request as the operation it is sent to.
#[derive(Debug, Clone)]
pub enum ControllerCall {
    /// `open`.
    Open(contract::OpenRequest),
    /// `input`.
    Input(contract::InputRequest),
}

impl TryFrom<InteractionControllerRequest> for ControllerCall {
    type Error = InteractionControllerError;

    fn try_from(request: InteractionControllerRequest) -> Result<Self, Self::Error> {
        Ok(match request {
            InteractionControllerRequest::Open {
                version,
                route,
                schema_version,
                payload,
            } => Self::Open(contract::OpenRequest {
                version,
                route: route.into(),
                schema_version,
                payload,
            }),
            InteractionControllerRequest::Input {
                version,
                route,
                state,
                input,
            } => Self::Input(contract::InputRequest {
                version,
                route: route.into(),
                state,
                input: serde_json::to_value(input)
                    .map_err(|_| InteractionControllerError::InvalidContract)?,
            }),
        })
    }
}

impl TryFrom<contract::Transition> for InteractionControllerTransition {
    type Error = InteractionControllerError;

    fn try_from(transition: contract::Transition) -> Result<Self, Self::Error> {
        Ok(Self {
            version: transition.version,
            interaction_kind: transition.interaction_kind,
            state: transition.state,
            snapshot: transition.snapshot,
            output: serde_json::from_value(transition.output)
                .map_err(|_| InteractionControllerError::InvalidContract)?,
        })
    }
}

impl TryFrom<InteractionControllerTransition> for contract::Transition {
    type Error = InteractionControllerError;

    fn try_from(transition: InteractionControllerTransition) -> Result<Self, Self::Error> {
        Ok(Self {
            version: transition.version,
            interaction_kind: transition.interaction_kind,
            state: transition.state,
            snapshot: transition.snapshot,
            output: serde_json::to_value(transition.output)
                .map_err(|_| InteractionControllerError::InvalidContract)?,
        })
    }
}

// Durable producer records. The domain types stay the stored form (the event log and
// the durable interaction tables keep their JSON); these conversions cross them to the
// `interaction-durable/v1` records at the producer boundary.

impl From<durable::DurableCapability> for DurableInteractionCapability {
    fn from(capability: durable::DurableCapability) -> Self {
        Self {
            route: capability.route.into(),
            checkpoint_schema: capability.checkpoint_schema,
            checkpoint_version: capability.checkpoint_version,
            continuation_schema: capability.continuation_schema,
            continuation_version: capability.continuation_version,
        }
    }
}

impl From<DurableInteractionCapability> for durable::DurableCapability {
    fn from(capability: DurableInteractionCapability) -> Self {
        Self {
            route: capability.route.into(),
            checkpoint_schema: capability.checkpoint_schema,
            checkpoint_version: capability.checkpoint_version,
            continuation_schema: capability.continuation_schema,
            continuation_version: capability.continuation_version,
        }
    }
}

impl From<durable::DurableBinding> for DurableInteractionBinding {
    fn from(binding: durable::DurableBinding) -> Self {
        Self {
            session_id: binding.session_id,
            turn_id: binding.turn_id,
            invocation_id: binding.invocation_id,
            request_sequence: binding.request_sequence,
            exchange_id: binding.exchange_id,
            tool_name: binding.tool_name,
            request_digest: binding.request_digest,
            exchange_schema_version: binding.exchange_schema_version,
            capability: binding.capability.into(),
        }
    }
}

impl From<DurableInteractionBinding> for durable::DurableBinding {
    fn from(binding: DurableInteractionBinding) -> Self {
        Self {
            session_id: binding.session_id,
            turn_id: binding.turn_id,
            invocation_id: binding.invocation_id,
            request_sequence: binding.request_sequence,
            exchange_id: binding.exchange_id,
            tool_name: binding.tool_name,
            request_digest: binding.request_digest,
            exchange_schema_version: binding.exchange_schema_version,
            capability: binding.capability.into(),
        }
    }
}

impl From<durable::ProducerCheckpoint> for ProducerInteractionCheckpoint {
    fn from(checkpoint: durable::ProducerCheckpoint) -> Self {
        Self {
            binding: checkpoint.binding.into(),
            revision: checkpoint.revision,
            payload: checkpoint.payload,
        }
    }
}

impl From<ProducerInteractionCheckpoint> for durable::ProducerCheckpoint {
    fn from(checkpoint: ProducerInteractionCheckpoint) -> Self {
        Self {
            binding: checkpoint.binding.into(),
            revision: checkpoint.revision,
            payload: checkpoint.payload,
        }
    }
}

impl From<durable::InvocationCompletion> for DurableInvocationCompletion {
    fn from(completion: durable::InvocationCompletion) -> Self {
        Self {
            binding: completion.binding.into(),
            completion_id: completion.completion_id,
            response: completion.response,
        }
    }
}

impl From<DurableInvocationCompletion> for durable::InvocationCompletion {
    fn from(completion: DurableInvocationCompletion) -> Self {
        Self {
            binding: completion.binding.into(),
            completion_id: completion.completion_id,
            response: completion.response,
        }
    }
}

/// One durable request as the operation it is sent to.
#[derive(Debug, Clone)]
pub enum DurableCall {
    /// `discover`.
    Discover(durable::DurableDiscoverRequest),
    /// `export`.
    Export(durable::ExportRequest),
    /// `restore`.
    Restore(durable::RestoreRequest),
    /// `complete`.
    Complete(durable::CompleteRequest),
    /// `respond`.
    Respond(durable::RespondRequest),
    /// `cancel`.
    Cancel(durable::CancelRequest),
}

impl TryFrom<DurableInteractionRequest> for DurableCall {
    type Error = InteractionControllerError;

    fn try_from(request: DurableInteractionRequest) -> Result<Self, Self::Error> {
        Ok(match request {
            DurableInteractionRequest::Discover { version } => {
                Self::Discover(durable::DurableDiscoverRequest { version })
            }
            DurableInteractionRequest::Export {
                version,
                binding,
                revision,
                transition,
            } => Self::Export(durable::ExportRequest {
                version,
                binding: binding.into(),
                revision,
                transition: transition.try_into()?,
            }),
            DurableInteractionRequest::Restore {
                version,
                binding,
                checkpoint,
            } => Self::Restore(durable::RestoreRequest {
                version,
                binding: binding.into(),
                checkpoint: checkpoint.into(),
            }),
            DurableInteractionRequest::Complete {
                version,
                binding,
                checkpoint,
                completion_id,
            } => Self::Complete(durable::CompleteRequest {
                version,
                binding: binding.into(),
                checkpoint: checkpoint.into(),
                completion_id,
            }),
            DurableInteractionRequest::Respond {
                version,
                binding,
                checkpoint,
                payload,
            } => Self::Respond(durable::RespondRequest {
                version,
                binding: binding.into(),
                checkpoint: checkpoint.into(),
                payload,
            }),
            DurableInteractionRequest::Cancel {
                version,
                binding,
                checkpoint,
            } => Self::Cancel(durable::CancelRequest {
                version,
                binding: binding.into(),
                checkpoint: checkpoint.into(),
            }),
        })
    }
}

impl TryFrom<DurableCall> for DurableInteractionRequest {
    type Error = InteractionControllerError;

    fn try_from(call: DurableCall) -> Result<Self, Self::Error> {
        Ok(match call {
            DurableCall::Discover(request) => Self::Discover {
                version: request.version,
            },
            DurableCall::Export(request) => Self::Export {
                version: request.version,
                binding: request.binding.into(),
                revision: request.revision,
                transition: request.transition.try_into()?,
            },
            DurableCall::Restore(request) => Self::Restore {
                version: request.version,
                binding: request.binding.into(),
                checkpoint: request.checkpoint.into(),
            },
            DurableCall::Complete(request) => Self::Complete {
                version: request.version,
                binding: request.binding.into(),
                checkpoint: request.checkpoint.into(),
                completion_id: request.completion_id,
            },
            DurableCall::Respond(request) => Self::Respond {
                version: request.version,
                binding: request.binding.into(),
                checkpoint: request.checkpoint.into(),
                payload: request.payload,
            },
            DurableCall::Cancel(request) => Self::Cancel {
                version: request.version,
                binding: request.binding.into(),
                checkpoint: request.checkpoint.into(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction_controller::{InteractionInput, InteractionOutput};

    fn route() -> InteractionControllerRoute {
        InteractionControllerRoute {
            producer_id: "producer".into(),
            exchange_schema: "schema".into(),
            min_schema_version: 1,
            max_schema_version: 2,
            interaction_kind: "kind".into(),
        }
    }

    #[test]
    fn requests_cross_as_the_operation_they_are_and_back() {
        let open = InteractionControllerRequest::Open {
            version: 1,
            route: route(),
            schema_version: 2,
            payload: serde_json::json!({"q": 1}),
        };
        let ControllerCall::Open(call) = ControllerCall::try_from(open.clone()).unwrap() else {
            panic!("open crosses as open");
        };
        assert_eq!(InteractionControllerRequest::from(call), open);
        let input = InteractionControllerRequest::Input {
            version: 1,
            route: route(),
            state: serde_json::json!({"s": true}),
            input: InteractionInput::Cancel,
        };
        let ControllerCall::Input(call) = ControllerCall::try_from(input.clone()).unwrap() else {
            panic!("input crosses as input");
        };
        assert_eq!(InteractionControllerRequest::try_from(call).unwrap(), input);
        let transition = InteractionControllerTransition {
            version: 1,
            interaction_kind: "kind".into(),
            state: serde_json::Value::Null,
            snapshot: serde_json::json!([]),
            output: InteractionOutput::Redraw,
        };
        let wire = contract::Transition::try_from(transition.clone()).unwrap();
        assert_eq!(
            InteractionControllerTransition::try_from(wire).unwrap(),
            transition
        );
        let mut unreadable = contract::Transition::try_from(transition).unwrap();
        unreadable.output = serde_json::json!({"unknown": 1});
        assert_eq!(
            InteractionControllerTransition::try_from(unreadable),
            Err(InteractionControllerError::InvalidContract)
        );
    }

    /// A checkpoint as the durable interaction store keeps it and a completion (JSON of the
    /// domain types), crossed through the contract and back unchanged.
    #[test]
    fn stored_checkpoints_and_completions_cross_the_contract_unchanged() {
        let binding = serde_json::json!({
            "session_id": "session",
            "turn_id": "turn",
            "invocation_id": "call",
            "request_sequence": 3,
            "exchange_id": "exchange",
            "tool_name": "question",
            "request_digest": "a".repeat(64),
            "exchange_schema_version": 1,
            "capability": {
                "route": {
                    "producer_id": "bcode.question",
                    "exchange_schema": "bcode.question.request",
                    "min_schema_version": 1,
                    "max_schema_version": 1,
                    "interaction_kind": "bcode.question"
                },
                "checkpoint_schema": "bcode.question.checkpoint",
                "checkpoint_version": 1,
                "continuation_schema": "bcode.question.completion",
                "continuation_version": 1
            }
        });
        let stored_checkpoint = serde_json::json!({
            "binding": binding,
            "revision": 2,
            "payload": {"answers": [], "terminal": null}
        });
        let checkpoint: ProducerInteractionCheckpoint =
            serde_json::from_value(stored_checkpoint.clone()).unwrap();
        let crossed =
            ProducerInteractionCheckpoint::from(durable::ProducerCheckpoint::from(checkpoint));
        assert_eq!(serde_json::to_value(crossed).unwrap(), stored_checkpoint);
        let stored_completion = serde_json::json!({
            "binding": binding,
            "completion_id": "completion",
            "response": {"output": "done", "is_error": false}
        });
        let completion: DurableInvocationCompletion =
            serde_json::from_value(stored_completion.clone()).unwrap();
        let crossed =
            DurableInvocationCompletion::from(durable::InvocationCompletion::from(completion));
        assert_eq!(serde_json::to_value(crossed).unwrap(), stored_completion);
    }
}
