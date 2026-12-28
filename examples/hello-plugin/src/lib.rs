#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Example native Bcode plugin.

#[cfg(feature = "tui")]
mod frontend;

/// The example service contract generated from `bpdl/hello.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/hello.rs"));
}

/// Interface identity, operations and endpoints of `example-hello/v1`.
pub use bpdl::example_hello as contract;

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::composer;
use bcode_plugin_sdk::definition::PRODUCT_EVENT_KIND;
use bcode_plugin_sdk::definition::invocation_services::{Artifact, Exchange, ResponsePolicy};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::tui_visual::{self, contract as visual};
use bcode_plugin_sdk::{
    InvocationHostPort, NestedServiceError, PluginCredentialError, PluginCredentialSelection,
    activation,
};
use bcode_tool::admission::read_admission::client::{SelectEndpoint, SelectRequest};
use bcode_tool::{
    ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use serde_json::json;

const PLUGIN_ID: &str = "example.hello";

/// Most events `emit-flood` emits; it stops early at the first refused emit.
pub const EMIT_FLOOD_EVENTS: u32 = 1024;

/// The longest `wait-cancelled` waits for the call to be cancelled.
const CANCELLATION_WAIT: Duration = Duration::from_secs(5);

/// Example plugin used by smoke tests.
#[derive(Default)]
pub struct HelloPlugin {
    event_count: AtomicU64,
    /// Runs the calls that block.
    runtime: RetainedRuntime,
    /// Host services that outlived the call they belong to.
    kept_host: Mutex<Option<InvocationHostPort>>,
}

impl Plugin for HelloPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::ExampleHello>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn composer::contract::v1::Composer>()
            .provide::<dyn visual::v1::TuiVisualAdapter>()
            .extend::<activation::point::Point>()
            .on_event(Self::count_event);
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl HelloPlugin {
    /// Count one host event of a topic the manifest subscribes to.
    fn count_event(
        &self,
        event: bmux_plugin_sdk::PluginEvent,
    ) -> impl Future<Output = author::Result<()>> + Send {
        let counted = if event.kind.as_str() == PRODUCT_EVENT_KIND {
            serde_json::from_value::<PluginEvent>(event.payload)
                .map(|event| {
                    if matches!(
                        event.topic.as_str(),
                        "example.event" | "bcode.session.event"
                    ) {
                        self.event_count.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .map_err(|_| author::Error::failed("invalid product event"))
        } else {
            Ok(())
        };
        std::future::ready(counted)
    }
}

/// Use an exchange, an input, a nested service and an artifact of the host, in order.
async fn use_every_host_service(
    host: &InvocationHostPort,
) -> author::Result<Vec<serde_json::Value>> {
    let exchange = ask(host).await?;
    let input = host.receive_input(None).await.map_err(host_failed)?;
    // Of no paths: the question changes nothing, whoever answers it.
    let paths = SelectRequest { paths: Vec::new() };
    let nested = answered(host.invoke::<SelectEndpoint>(&paths).await);
    let artifact = store(host, b"hello".to_vec()).await?;
    Ok(vec![exchange, outcome_json(&input)?, nested, artifact])
}

/// The response of a nested service as `answer`, or as `error` why there is none.
fn answered(response: Result<impl serde::Serialize, NestedServiceError>) -> serde_json::Value {
    match response {
        Ok(answer) => json!({ "answer": answer }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

/// Ask the example exchange.
async fn ask(host: &InvocationHostPort) -> author::Result<serde_json::Value> {
    let outcome = host
        .exchange(Exchange {
            exchange_id: "hello-exchange".to_owned(),
            producer_id: PLUGIN_ID.to_owned(),
            schema: "example.hello.exchange".to_owned(),
            schema_version: 1,
            payload: serde_json::Value::Null,
            response_policy: ResponsePolicy::Required,
        })
        .await
        .map_err(host_failed)?;
    outcome_json(&outcome)
}

/// Store the example artifact with `content`.
async fn store(host: &InvocationHostPort, content: Vec<u8>) -> author::Result<serde_json::Value> {
    let outcome = host
        .write_artifact(Artifact {
            artifact_id: "hello-artifact".to_owned(),
            content_type: "text/plain".to_owned(),
            content,
            metadata: serde_json::Value::Null,
            part: None,
        })
        .await
        .map_err(host_failed)?;
    outcome_json(&outcome)
}

fn host_failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::service("host_failed", error.to_string())
}

/// Whether the host delivers the example credential through `host`.
async fn credential_delivered(host: &InvocationHostPort) -> bool {
    let selection = PluginCredentialSelection {
        instance_id: "hello".to_owned(),
        provider_id: "example-hello".to_owned(),
        profile: "example".to_owned(),
        credential_namespace: "example".to_owned(),
        custody: bcode_provider_auth_models::managed::AuthCustodyMode::VaultManaged,
        credential_id: "api_key".to_owned(),
    };
    host.credential(&selection).await.is_ok()
}

fn outcome_json(outcome: &impl serde::Serialize) -> author::Result<serde_json::Value> {
    serde_json::to_value(outcome)
        .map_err(|error| author::Error::service("outcome_encode_failed", error.to_string()))
}

impl composer::contract::v1::Composer for HelloPlugin {
    fn search(
        &self,
        _cx: &Call,
        request: composer::contract::ComposerSearchRequest,
    ) -> impl Future<Output = author::Result<composer::contract::ComposerSnapshot>> + Send {
        let request = composer::ComposerSearchRequest::from(request);
        std::future::ready(greetings(request))
    }
}

/// The greetings that start with the query of `request`.
fn greetings(
    request: composer::ComposerSearchRequest,
) -> author::Result<composer::contract::ComposerSnapshot> {
    request
        .validate()
        .map_err(|_| author::Error::service("invalid_request", "invalid composer request"))?;
    let range = request.activation.range;
    let candidates = ["hello", "hey"]
        .into_iter()
        .filter(|greeting| greeting.starts_with(&request.activation.query))
        .map(|greeting| composer::ComposerCandidate {
            id: greeting.to_owned(),
            label: greeting.to_owned(),
            detail: None,
            next_interaction_state: None,
            matched_ranges: Vec::new(),
            edit: composer::ComposerEdit {
                document_id: request.document.document_id.clone(),
                revision: request.document.revision,
                range,
                expected_text: request.document.text[range.start..range.end].to_owned(),
                replacement: greeting.to_owned(),
                cursor: greeting.len(),
            },
            continuation: composer::ComposerContinuation::Finish,
        })
        .collect();
    Ok(composer::ComposerSnapshot {
        request_id: request.request_id,
        document_id: request.document.document_id,
        revision: request.document.revision,
        state: composer::ComposerSnapshotState::Ready,
        candidates,
        interaction_state: request.interaction_state,
        presentation: None,
        incomplete: false,
    }
    .into())
}

impl contract::v1::ExampleHello for HelloPlugin {
    fn echo(
        &self,
        _cx: &Call,
        message: String,
    ) -> impl Future<Output = author::Result<String>> + Send {
        std::future::ready(Ok(message))
    }

    async fn ask_host(&self, cx: &Call) -> author::Result<serde_json::Value> {
        ask(&product_invocation(cx)?.host).await
    }

    async fn use_host_services(&self, cx: &Call) -> author::Result<Vec<serde_json::Value>> {
        use_every_host_service(&product_invocation(cx)?.host).await
    }

    async fn call_typed_service(
        &self,
        cx: &Call,
        message: String,
        times: u32,
    ) -> author::Result<serde_json::Value> {
        let host = product_invocation(cx)?.host;
        let message = message.repeat(usize::try_from(times).map_err(host_failed)?);
        let request = contract::client::EchoRequest { message };
        Ok(answered(
            host.invoke::<contract::client::EchoEndpoint>(&request)
                .await,
        ))
    }

    async fn store_artifact(&self, cx: &Call, byte_len: u64) -> author::Result<serde_json::Value> {
        let host = product_invocation(cx)?.host;
        let length = usize::try_from(byte_len).map_err(host_failed)?;
        store(&host, vec![0; length]).await
    }

    async fn emit_event(
        &self,
        _cx: &Call,
        events: TypedServiceEventSink<contract::HelloEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<String> {
        // An event nobody reads any more is not a failure of the operation.
        let _ = events
            .emit(contract::HelloEvent {
                text: "hello-event".to_owned(),
            })
            .await;
        Ok("event-emitted".to_owned())
    }

    async fn emit_flood(
        &self,
        _cx: &Call,
        events: TypedServiceEventSink<contract::FloodEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<u32> {
        for index in 0..EMIT_FLOOD_EVENTS {
            if events.emit(contract::FloodEvent { index }).await.is_err() {
                return Ok(index);
            }
        }
        Ok(EMIT_FLOOD_EVENTS)
    }

    async fn wait_cancelled(&self, cx: &Call) -> author::Result<bool> {
        let cancellation = cx.cancellation().cloned().unwrap_or_default();
        self.runtime
            .run_blocking(move || {
                bcode_plugin_sdk::ServiceCancellation::from_shared(cancellation)
                    .wait_cancelled(CANCELLATION_WAIT)
            })
            .await
            .map_err(|error| author::Error::service("unavailable", error.to_string()))
    }

    async fn read_credentials(&self, cx: &Call, count: u32) -> author::Result<Vec<bool>> {
        let host = product_invocation(cx)?.host;
        let mut delivered = Vec::new();
        for _ in 0..count {
            delivered.push(credential_delivered(&host).await);
        }
        Ok(delivered)
    }

    async fn read_credential_cancelled(&self, cx: &Call) -> author::Result<bool> {
        let host = product_invocation(cx)?.host;
        self.wait_cancelled(cx).await?;
        Ok(credential_delivered(&host).await)
    }

    async fn check_configured_credential(
        &self,
        cx: &Call,
        provider: String,
        expected: String,
    ) -> author::Result<String> {
        let host = product_invocation(cx)?.host;
        let read = host
            .configured_credentials([(provider.as_str(), "api_key")])
            .await;
        Ok(match read {
            Ok(credentials) => match credentials.get(&provider, "api_key") {
                Some(value) if value == expected => "expected".to_owned(),
                Some(_) => "other".to_owned(),
                None => "absent".to_owned(),
            },
            Err(PluginCredentialError::Unresolved { message }) => message,
            Err(_) => "refused".to_owned(),
        })
    }

    fn progress_limits(
        &self,
        cx: &Call,
    ) -> impl Future<Output = author::Result<serde_json::Value>> + Send {
        std::future::ready(
            product_invocation(cx)
                .and_then(|context| outcome_json(&context.transient_progress_limits)),
        )
    }

    fn keep_host(&self, cx: &Call) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(product_invocation(cx).map(|context| {
            *self
                .kept_host
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(context.host);
        }))
    }

    async fn use_kept_host(&self, _cx: &Call) -> author::Result<bool> {
        let kept = self
            .kept_host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| author::Error::service("no_host", "call keep-host first"))?;
        Ok(credential_delivered(&kept).await)
    }

    fn event_count(&self, _cx: &Call) -> impl Future<Output = author::Result<u64>> + Send {
        std::future::ready(Ok(self.event_count.load(Ordering::Relaxed)))
    }

    fn abort_process(&self, _cx: &Call) -> impl Future<Output = author::Result<()>> + Send {
        std::future::poll_fn(|_| std::process::abort())
    }
}

/// One tool, which uses the same host services as `use-host-services`. With the argument `echo`
/// it asks the host's `echo` service instead, and with `read` whether the call may read that path.
impl bcode_tool::contract::v2::Tool for HelloPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(ToolList::with_runtime_stable_discovery(
            vec![hello_bridge_definition()],
            |_tool| bcode_tool::ToolDiscoveryPolicy::new(true),
        )))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(
            bcode_plugin_sdk::prepare_tool(
                &request,
                [hello_bridge_definition()],
                |_request, _definition| Ok(bcode_plugin_sdk::ToolPolicyPreparation::read_only()),
            )
            .map_err(author::Error::from),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: ToolEventSink,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        if request.name != "hello_bridge" {
            return Err(author::Error::service("unsupported_tool", request.name));
        }
        let host = product_invocation(cx)?.host;
        let text = |name: &str| {
            request
                .arguments
                .get(name)
                .and_then(serde_json::Value::as_str)
        };
        let output = if let Some(message) = text("echo") {
            let message = message.to_owned();
            let echo = contract::client::EchoRequest { message };
            answered(host.invoke::<contract::client::EchoEndpoint>(&echo).await).to_string()
        } else if let Some(path) = text("read") {
            let paths = vec![path.to_owned()];
            answered(
                host.invoke::<SelectEndpoint>(&SelectRequest { paths })
                    .await,
            )
            .to_string()
        } else {
            use_every_host_service(&host).await?;
            request.tool_call_id
        };
        Ok(ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: None,
        })
    }
}

/// Replacement cards for the shell tool, used by dynamic visual adapter tests.
impl visual::v1::TuiVisualAdapter for HelloPlugin {
    fn render(
        &self,
        _cx: &Call,
        request: visual::VisualRenderRequest,
    ) -> impl Future<Output = author::Result<visual::VisualRenderResponse>> + Send {
        std::future::ready(Ok(shell_card(&request.into())))
    }

    fn artifact_chunk(
        &self,
        _cx: &Call,
        _request: visual::ArtifactChunkDelivery,
    ) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "hello cards read no artifacts",
        )))
    }
}

fn shell_card(request: &tui_visual::RenderTuiVisualRequest) -> visual::VisualRenderResponse {
    let response = tui_visual::RenderTuiVisualResponse {
        version: tui_visual::TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
        render_mode: "transcript_block".to_owned(),
        anchors: Vec::new(),
        title: Some("Hello user shell".to_owned()),
        timeout_ms: None,
        rows: vec![tui_visual::SerializedTuiRow {
            spans: vec![tui_visual::SerializedTuiSpan {
                text: format!("hello dynamic {}", request.invocation_id),
                role: Some(tui_visual::SerializedTuiStyleRole::Accent),
                foreground: tui_visual::SerializedTuiColor::LightCyan,
                modifiers: vec![tui_visual::SerializedTuiModifier::Bold],
            }],
        }],
    };
    tui_visual::RenderTuiVisualPresentedResponse::from(response).into()
}

/// The example authentication provider, contributed when the plugin activates.
impl activation::point::Behavior for HelloPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &[hello_auth_provider()]))
    }
}

fn hello_bridge_definition() -> bcode_tool::ToolDefinition {
    bcode_tool::ToolDefinition {
        name: "hello_bridge".to_string(),
        description: "Exercise every generic invocation capability".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

fn hello_auth_provider() -> bcode_provider_auth_models::AuthProviderContribution {
    bcode_provider_auth_models::AuthProviderContribution {
        purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
        external_sources: Vec::new(),
        schema_version: bcode_provider_auth_models::AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: "example-hello".to_owned(),
        display_name: "Example Hello".to_owned(),
        methods: vec![
            bcode_provider_auth_models::AuthMethodContribution::SecretFields {
                method_id: "api_key".to_owned(),
                display_name: "API key".to_owned(),
                fields: vec![bcode_provider_auth_models::AuthSecretField {
                    invocation_env: Vec::new(),
                    discovery_sources: Vec::new(),
                    credential_id: "api_key".to_owned(),
                    storage_key: "EXAMPLE_HELLO_API_KEY".to_owned(),
                    prompt: "Example API key".to_owned(),
                    optional: false,
                    validation: bcode_provider_auth_models::AuthSecretValidation::default(),
                }],
                supports_verification: false,
                supports_revocation: false,
            },
        ],
    }
}

/// The TUI frontend, in builds that have one.
#[cfg_attr(not(feature = "tui"), allow(clippy::missing_const_for_fn))]
fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = registrations.with_frontend(frontend::registry);
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    HelloPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            composer::contract::SERVICE_DESCRIPTOR,
            composer::bpdl::SERVICE_PACKAGES
        ),
        (
            visual::SERVICE_DESCRIPTOR,
            tui_visual::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);
