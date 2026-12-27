//! Calling a declared model provider without a plugin host.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use bcode_model::contract::v1::ModelProvider;
use bcode_model::{ModelTurnRequest, ProviderTurnEvent, RunTurnResponse};
use bmux_plugin_sdk::author::{Call, error_response};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;

use crate::BlockingModelProviderInvoker;

/// A provider plugin called through its generated contract on the calling thread.
///
/// For invokers without a plugin host, such as provider unit tests and conformance harnesses.
/// Like a host, it takes one event at a time and none after the call is cancelled.
#[derive(Debug, Default)]
pub struct InProcessProvider<P>(pub P);

/// The one-event window between a provider and its consumer.
#[derive(Default)]
struct Window {
    event: VecDeque<ProviderTurnEvent>,
    provider: Option<Waker>,
    consumer: Option<Waker>,
}

fn lock(window: &Mutex<Window>) -> MutexGuard<'_, Window> {
    window.lock().unwrap_or_else(PoisonError::into_inner)
}

fn protocol(details: impl Into<String>) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: details.into(),
    }
}

fn event_sink(
    window: &Arc<Mutex<Window>>,
    cancellation: &bmux_plugin_sdk::ServiceCancellation,
) -> TypedServiceEventSink<ProviderTurnEvent> {
    let ready = {
        let (window, cancellation) = (Arc::clone(window), cancellation.clone());
        let waiter = cancellation.waiter();
        move |cx: &mut Context<'_>| {
            if waiter.poll_cancelled(cx).is_ready() {
                return Poll::Ready(Err(protocol("service stream cancelled")));
            }
            let mut window = lock(&window);
            if window.event.is_empty() {
                return Poll::Ready(Ok(()));
            }
            window.provider = Some(cx.waker().clone());
            drop(window);
            Poll::Pending
        }
    };
    let (window, cancellation) = (Arc::clone(window), cancellation.clone());
    TypedServiceEventSink::with_credit(
        move |event| {
            if cancellation.is_cancelled() {
                return Err(protocol("service stream cancelled"));
            }
            // Cross the contract's event frame, as a host-routed event does.
            let event = bcode_model::encode_turn_event(&event)
                .and_then(|payload| bcode_model::decode_turn_event(&payload))
                .map_err(protocol)?;
            let mut window = lock(&window);
            window.event.push_back(event);
            let consumer = window.consumer.take();
            drop(window);
            if let Some(consumer) = consumer {
                consumer.wake();
            }
            Ok(())
        },
        ready,
    )
}

impl<P: ModelProvider> BlockingModelProviderInvoker for InProcessProvider<P> {
    fn run_turn(
        &mut self,
        _provider_plugin_id: Option<&str>,
        request: &ModelTurnRequest,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
        on_event: &mut (dyn FnMut(ProviderTurnEvent) + Send),
    ) -> Result<RunTurnResponse, String> {
        let cancellation = cancellation.link_shared();
        let window = Arc::new(Mutex::new(Window::default()));
        let events = event_sink(&window, &cancellation);
        let call = Call::detached();
        let mut turn =
            std::pin::pin!(
                self.0
                    .run_turn(&call, request.clone(), events, cancellation)
            );
        futures::executor::block_on(std::future::poll_fn(|cx| {
            lock(&window).consumer = Some(cx.waker().clone());
            let polled = turn.as_mut().poll(cx);
            loop {
                let (event, provider) = {
                    let mut window = lock(&window);
                    (window.event.pop_front(), window.provider.take())
                };
                let Some(event) = event else { break };
                on_event(event);
                if let Some(provider) = provider {
                    provider.wake();
                }
            }
            polled
        }))
        .map_err(|error| {
            error_response(&error).error.map_or_else(
                || error.message.clone(),
                |error| format!("{}: {}", error.code, error.message),
            )
        })
    }

    fn invoke(
        &mut self,
        provider_plugin_id: Option<&str>,
        request: bcode_plugin_sdk::ServiceRequest,
    ) -> Result<bcode_plugin_sdk::ServiceResponse, String> {
        let context = service_context(provider_plugin_id.unwrap_or_default(), request)?;
        futures::executor::block_on(bcode_model::contract::v1::dispatch(
            &self.0,
            Call::detached(),
            context,
        ))
        .map(|response| bcode_plugin_sdk::ServiceResponse {
            payload: response.payload,
            error: response.error.map(|error| bcode_plugin_sdk::ServiceError {
                code: error.code,
                message: error.message,
            }),
        })
        .map_err(|error| error.message)
    }
}

/// The context of a request no host routed: the contract's service and nothing else.
// bmux shares these collections (Arc) in newer revisions and owns them in older ones;
// `into` fits both, whichever the lock names.
#[allow(clippy::useless_conversion)]
fn service_context(
    plugin_id: &str,
    request: bcode_plugin_sdk::ServiceRequest,
) -> Result<bmux_plugin_sdk::NativeServiceContext, String> {
    let descriptor = bcode_model::contract::SERVICE_DESCRIPTOR;
    Ok(bmux_plugin_sdk::NativeServiceContext {
        plugin_id: plugin_id.to_owned(),
        request: bmux_plugin_sdk::ServiceRequest {
            caller_plugin_id: String::new(),
            service: bmux_plugin_sdk::RegisteredService {
                capability: bmux_plugin_sdk::HostScope::new(descriptor.capability)
                    .map_err(|error| error.to_string())?,
                kind: descriptor.kind,
                interface_id: request.interface_id,
                provider: bmux_plugin_sdk::ProviderId::Plugin(plugin_id.to_owned()),
            },
            operation: request.operation,
            payload: request.payload,
        },
        required_capabilities: [].into(),
        provided_capabilities: [].into(),
        services: [].into(),
        available_capabilities: [].into(),
        enabled_plugins: [].into(),
        plugin_search_roots: [].into(),
        host: bmux_plugin_sdk::HostMetadata {
            product_name: "bcode".to_owned(),
            product_version: env!("CARGO_PKG_VERSION").to_owned(),
            plugin_api_version: bmux_plugin_sdk::CURRENT_PLUGIN_API_VERSION,
            plugin_abi_version: bmux_plugin_sdk::CURRENT_PLUGIN_ABI_VERSION,
        },
        connection: bmux_plugin_sdk::HostConnectionInfo {
            config_dir: String::new(),
            config_dir_candidates: Vec::new(),
            runtime_dir: String::new(),
            data_dir: String::new(),
            state_dir: String::new(),
        },
        settings: None,
        plugin_settings_map: std::collections::BTreeMap::new().into(),
        caller_client_id: None,
        cancellation: bmux_plugin_sdk::CancellationToken::default(),
        host_kernel_bridge: None,
        host_service_port: None,
    })
}
