//! Conversions between the interaction-controller domain types and the
//! `interaction-controller/v1` records.
//!
//! Semantic inputs and outputs cross as their JSON (`InteractionInput`, `InteractionOutput`,
//! owned by the tool models); one that does not read back is an invalid contract.

use super::{
    InteractionControllerDiscovery, InteractionControllerDiscoveryRequest,
    InteractionControllerError, InteractionControllerRequest, InteractionControllerRoute,
    InteractionControllerTransition, controller_contract as contract,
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
}
