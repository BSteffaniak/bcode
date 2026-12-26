//! A host that answers optional judgement in this process.

use bcode_model::judgement::OptionalRequest;
use bcode_model::judgement::application_contract::{self, client::OptionalJudgeEndpoint};
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{
    InvocationHost, InvocationHostPort, NestedCall, ServiceCancellation, ServiceOutcome,
};
use std::sync::{Arc, Mutex};

/// Gives every request the same answer and keeps the requests.
pub struct JudgeHost {
    answer: ServiceOutcome,
    asked: Mutex<Vec<OptionalRequest>>,
}

impl JudgeHost {
    /// Answers with `response`, or with a broken frame when that is not the contract's.
    pub fn answering(response: serde_json::Value) -> Arc<Self> {
        Self::with(
            serde_json::from_value::<application_contract::OptionalResponse>(response).map_or_else(
                |_| ServiceOutcome::Responded {
                    response: b"malformed".to_vec(),
                },
                |response| ServiceOutcome::answer::<OptionalJudgeEndpoint>(&response),
            ),
        )
    }

    /// Offers no judgement.
    pub fn unavailable() -> Arc<Self> {
        Self::with(ServiceOutcome::Unsupported)
    }

    fn with(answer: ServiceOutcome) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: Mutex::default(),
        })
    }

    pub fn asked(&self) -> Vec<OptionalRequest> {
        self.asked.lock().unwrap().clone()
    }

    pub fn port(self: &Arc<Self>) -> InvocationHostPort {
        InvocationHostPort::serving(
            Arc::clone(self) as Arc<dyn InvocationHost>,
            ServiceCancellation::default(),
        )
    }
}

impl InvocationHost for JudgeHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        let request = call.read::<OptionalJudgeEndpoint>().expect("a judgement");
        self.asked.lock().unwrap().push(request.request.into());
        Box::pin(std::future::ready(self.answer.clone()))
    }
}

/// The context of a call of `operation` that `host` serves.
pub fn context(host: InvocationHostPort, interface: &str, operation: &str) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: crate::commands::PLUGIN_ID.into(),
        request: ServiceRequest {
            interface_id: interface.into(),
            operation: operation.into(),
            payload: Vec::new(),
        },
        config: bcode_plugin_sdk::PluginConfigContext::default(),
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        host,
        transient_progress_limits: TransientProgressLimits::default(),
    }
}
