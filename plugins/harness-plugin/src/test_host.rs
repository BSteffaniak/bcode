//! An invocation host for tests that answers in JSON and records what it was asked.

use crate::delegation::CallFailure;
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::managed_session::contract::client as managed;
use bcode_plugin_sdk::{
    InvocationHost, InvocationHostPort, NestedCall, ServiceCancellation, ServiceOutcome,
    TypedServiceEndpoint,
};
use bcode_session_models::delegation_wire::Operation;
use bcode_session_models::native_delegation_bpdl::native_delegation::client as native;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

type Reply = dyn Fn(&str, Value) -> Result<Value, CallFailure> + Send + Sync;

/// The result of `future`, which must not wait: the test host answers at once.
pub fn now<T>(future: impl Future<Output = T>) -> T {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the call waited"),
    }
}

struct Host {
    reply: Box<Reply>,
    calls: Mutex<Vec<(String, Value)>>,
}

/// An invocation whose host answers from a function of the operation and its JSON request.
pub struct TestHost {
    port: InvocationHostPort,
    host: Arc<Host>,
}

impl TestHost {
    pub fn new(
        reply: impl Fn(&str, Value) -> Result<Value, CallFailure> + Send + Sync + 'static,
    ) -> Self {
        let host = Arc::new(Host {
            reply: Box::new(reply),
            calls: Mutex::default(),
        });
        let port = InvocationHostPort::serving(
            Arc::clone(&host) as Arc<dyn InvocationHost>,
            ServiceCancellation::default(),
        );
        Self { port, host }
    }

    pub fn replying(
        reply: impl Fn(&str) -> Result<Value, CallFailure> + Send + Sync + 'static,
    ) -> Self {
        Self::new(move |operation, _| reply(operation))
    }

    pub fn answering(answer: Value) -> Self {
        Self::replying(move |_| Ok(answer.clone()))
    }

    /// The operations asked for so far, with the JSON of their requests.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.host.calls.lock().unwrap().clone()
    }
}

impl Deref for TestHost {
    type Target = InvocationHostPort;

    fn deref(&self) -> &InvocationHostPort {
        &self.port
    }
}

/// The response `answer` is.
fn same<E: TypedServiceEndpoint<Response: DeserializeOwned>>(answer: Value) -> E::Response {
    serde_json::from_value(answer).unwrap()
}

/// The response that carries the domain's `answer`.
fn converted<E: Operation<Answer: DeserializeOwned>>(answer: Value) -> E::Response {
    E::response(serde_json::from_value(answer).unwrap())
}

impl Host {
    fn answer<E>(&self, call: &NestedCall, response: fn(Value) -> E::Response) -> ServiceOutcome
    where
        E: TypedServiceEndpoint<
                Request: Serialize + DeserializeOwned,
                Response: Serialize + DeserializeOwned,
            >,
    {
        let request = call.read::<E>().expect("the operation's own request");
        let request = serde_json::to_value(request).unwrap();
        self.calls
            .lock()
            .unwrap()
            .push((call.operation.clone(), request.clone()));
        match (self.reply)(&call.operation, request) {
            Ok(answer) => ServiceOutcome::answer::<E>(&response(answer)),
            Err(CallFailure::Host(code)) => ServiceOutcome::failed(code, ""),
            Err(CallFailure::HostDetail { code, detail }) => ServiceOutcome::failed(code, detail),
            Err(_) => ServiceOutcome::Cancelled,
        }
    }

    fn serve(&self, call: &NestedCall) -> ServiceOutcome {
        macro_rules! endpoints {
            ($response:ident; $($module:ident::$endpoint:ident)+) => {
                $(if call.names::<$module::$endpoint>() {
                    return self.answer::<$module::$endpoint>(call, |answer| $response::<$module::$endpoint>(answer));
                })+
            };
        }
        endpoints!(
            same;
            managed::StartEndpoint managed::InspectEndpoint managed::FollowupEndpoint
            managed::RespondEndpoint managed::InterruptEndpoint
            managed::DelegatedBindingEndpoint managed::DelegatedHistoryEndpoint
        );
        // The fakes answer with the domain's JSON.
        endpoints!(
            converted;
            native::DelegateEndpoint native::ContinueChildEndpoint native::ResultEndpoint
            native::WaitEndpoint native::RespondEndpoint native::InterruptEndpoint
            native::ContextEndpoint native::EnqueueEndpoint native::QueueEndpoint
            native::DequeueEndpoint native::DispatchEndpoint native::LedgerEndpoint
        );
        panic!("unexpected call of {}", call.operation)
    }
}

impl InvocationHost for Host {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        Box::pin(std::future::ready(self.serve(&call)))
    }
}
