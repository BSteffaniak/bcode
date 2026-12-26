//! Bcode product contracts adapted to the shared BMUX plugin runtime.
//!
//! Definitions are inert and factories are host-scoped; nothing here owns a scheduler,
//! loader, activation admission or ABI. The shared host must retain and fence typed
//! service handles exactly as it does generated BPDL providers.

pub mod activation_resources;
pub mod composer;
pub mod extensions;
pub mod host_session;
pub mod host_session_models;
pub mod invocation_host;
mod manifest;
pub mod resources;
pub use activation_resources::{ActivationResource, ActivationResources};
#[cfg(feature = "tui")]
pub use extensions::{PortableFrontendAdapter, SelectedProductFrontend};
pub use extensions::{ProductExtensionDescriptor, ProductExtensionPort, ProductExtensions};
#[cfg(test)]
mod tests;

use std::sync::Arc;

pub use bmux_plugin_sdk::definition::{
    ComponentRole, ContractDescriptor, PluginCallContext, PluginCreateContext, PluginDefinition,
    PluginFactory, PluginFuture, PluginInstance, PluginLifecycleContext, PluginMetadata,
    PluginResult,
};
use bmux_plugin_sdk::{PluginCommandError, TypedServiceRegistry};
use serde::{Deserialize, Serialize};

use crate::{
    NativeServiceContext, PluginConfigContext, PluginError, ServiceCancellation,
    ServiceEventEmitter, TransientProgressLimits,
};

/// Rust-native Bcode operations registered on the shared instance, not an ABI.
///
/// All existing product service payloads and live capabilities remain unchanged.
pub trait BcodePluginService: Send + Sync {
    /// Execute the same controller resource operation without encoding on native calls.
    ///
    /// # Errors
    /// Returns unavailable, stale-resource or controller failures.
    fn interaction_operation(
        &self,
        _call: &PluginCallContext,
        _request: resources::InteractionResourceRequest,
    ) -> PluginResult<resources::InteractionResourceResponse> {
        Err(PluginCommandError::unavailable(
            "interaction resources not registered",
        ))
    }
    /// Fresh renderer-neutral controller factory registry for this frontend.
    fn interaction_registry(&self) -> Option<crate::interaction::PluginInteractionRegistry> {
        None
    }
    /// Fresh composer factory registry for this frontend.
    fn composer_registry(&self) -> Option<crate::composer::PluginComposerRegistry> {
        None
    }
    /// Native CLI registration for this selected component only; never ABI data.
    fn cli_registration(&self) -> Option<crate::StaticCliRegistration> {
        None
    }
    /// Fresh native registry source for selected-component frontend loading.
    #[cfg(feature = "tui")]
    fn frontend_registry_factory(&self) -> Option<fn() -> crate::tui::PluginTuiRegistry> {
        None
    }
    /// Construct a fresh local frontend registry for this selected component.
    #[cfg(feature = "tui")]
    fn frontend_registry(&self) -> Option<crate::tui::PluginTuiRegistry> {
        None
    }
}

/// Registry identity of the product registries a frontend component publishes.
pub const PRODUCT_SERVICE_INTERFACE: &str = "bcode.product-plugin/v1";
/// Shared event kind whose payload is a serialized Bcode `PluginEvent`.
///
/// Keeping its topic and byte payload in the owning product contract preserves
/// non-JSON events without guessing an encoding from the topic.
pub const PRODUCT_EVENT_KIND: &str = "bcode.product-event/v1";

/// Host-authorized product capabilities for one shared invocation. This value
/// is Rust-native and cannot be reconstructed from a caller's service payload.
pub struct ProductInvocationContext {
    /// Invocation-local configuration and credentials resolved by the host.
    pub config: PluginConfigContext,
    /// Progress bounds resolved by the host.
    pub transient_progress_limits: TransientProgressLimits,
    /// Retained host port preserving workspace grants, tools, and
    /// generation/interaction/composer operations with normal authorization.
    pub bridge: crate::ServiceBridge,
}

/// Outcome of one dispatched product host bridge operation.
///
/// A bridge that fails after dispatch reports a product result, carried in the
/// payload, not a transport failure of the invocation port: the shared port
/// treats a failed host call as fatal to the whole operation, while the author
/// must observe a bridge failure (including cancellation during the bridge) as
/// an ordinary error it can report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProductHostOutcome {
    /// The host bridge resolved the request.
    Responded {
        /// Resolution of the requested operation.
        response: crate::ServiceBridgeResponse,
    },
    /// The bridge observed cancellation of the invocation.
    Cancelled,
    /// The host bridge failed with a bridge status after dispatch.
    Failed {
        /// Bridge status reported by the host.
        status: i32,
    },
}

impl ProductHostOutcome {
    /// Classify a host bridge result for transport to the author.
    #[must_use]
    pub fn from_result(
        result: Result<crate::ServiceBridgeResponse, crate::ServiceBridgeError>,
    ) -> Self {
        match result {
            Ok(response) => Self::Responded { response },
            Err(crate::ServiceBridgeError::Cancelled) => Self::Cancelled,
            Err(crate::ServiceBridgeError::Host { status }) => Self::Failed { status },
            Err(_) => Self::Failed {
                status: crate::SERVICE_BRIDGE_STATUS_FAILED,
            },
        }
    }

    /// The author-visible bridge result.
    ///
    /// # Errors
    /// Returns the host's cancellation or failure.
    pub fn into_result(self) -> Result<crate::ServiceBridgeResponse, crate::ServiceBridgeError> {
        match self {
            Self::Responded { response } => Ok(response),
            Self::Cancelled => Err(crate::ServiceBridgeError::Cancelled),
            Self::Failed { status } => Err(crate::ServiceBridgeError::Host { status }),
        }
    }
}

/// Adapter from the shared host port to Bcode's existing product operation sum.
///
/// The shared port supplies provenance/admission; product host dispatch owns the
/// operation's authorization and behavior. No native pointer or TLS is involved.
#[derive(Debug, Clone)]
pub struct SharedProductHostBridge(pub bmux_plugin_sdk::definition::PluginHostServices);

impl SharedProductHostBridge {
    /// Adapt M6's retained invocation port without reconstructing authority.
    #[must_use]
    pub fn from_bound(port: bmux_plugin_sdk::BoundHostServicePort) -> Self {
        Self(bmux_plugin_sdk::definition::PluginHostServices::from_bound(
            port,
        ))
    }
}

/// Host-resolved configuration for the admitted invocation. This response is
/// secret-bearing internal invocation data, not discovery or public diagnostics.
#[derive(Serialize, Deserialize)]
pub struct ProductInvocationSettings {
    /// Host-resolved configuration and credentials for the actual plugin.
    pub config: PluginConfigContext,
    /// Host-enforced progress limits.
    pub transient_progress_limits: TransientProgressLimits,
}

/// The host-resolved product context of the service invocation `cx` serves.
///
/// For a plugin declared on the shared author API: its settings and credentials and the
/// bridge to the host's product operations, all through the invocation-bound host port.
///
/// # Errors
/// Returns an error when `cx` did not arrive through the host or the host refuses it.
pub fn product_invocation(
    cx: &bmux_plugin_sdk::author::Call,
) -> Result<ProductInvocationContext, PluginError> {
    let services = cx
        .host()
        .cloned()
        .ok_or_else(|| PluginError::failed("Bcode invocation host is not bound"))?;
    resolve_invocation(services, cx.cancellation().cloned().unwrap_or_default())
}

/// The product service context of the operation `cx` serves.
///
/// For a plugin on the shared author API whose handlers take one: its host-resolved
/// settings, credentials and bridge ([`product_invocation`]), its `events` and the
/// invocation's live cancellation. The request carries `interface_id` and `operation` and
/// no payload (the generated provider already decoded it).
///
/// # Errors
/// Returns the `unavailable` service error when `cx` did not arrive through the host or the host refuses it.
pub fn product_service_context(
    cx: &bmux_plugin_sdk::author::Call,
    plugin_id: &str,
    interface_id: &str,
    operation: &str,
    events: ServiceEventEmitter,
) -> bmux_plugin_sdk::author::Result<NativeServiceContext> {
    let invocation = product_invocation(cx)
        .map_err(|error| bmux_plugin_sdk::author::Error::service("unavailable", error.message()))?;
    Ok(NativeServiceContext {
        plugin_id: plugin_id.to_owned(),
        request: crate::ServiceRequest {
            interface_id: interface_id.to_owned(),
            operation: operation.to_owned(),
            payload: Vec::new(),
        },
        config: invocation.config,
        events,
        cancellation: ServiceCancellation::from_shared(
            cx.cancellation().cloned().unwrap_or_default(),
        ),
        bridge: invocation.bridge,
        transient_progress_limits: invocation.transient_progress_limits,
    })
}

fn resolve_invocation(
    services: bmux_plugin_sdk::definition::PluginHostServices,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
) -> Result<ProductInvocationContext, PluginError> {
    let request = invocation_host::context_request()
        .map_err(|_| PluginError::failed("Bcode invocation context unavailable"))?;
    let bytes = services
        .invoke(bmux_plugin_sdk::HostServiceRequest::new(
            invocation_host::CAPABILITY,
            bmux_plugin_sdk::ServiceKind::Command,
            invocation_host::contract::INTERFACE_ID_STR,
            invocation_host::contract::OP_INVOCATION_CONTEXT.as_str(),
            &request,
        ))
        .map_err(|_| PluginError::failed("Bcode invocation context unavailable"))?;
    if bytes.len() > crate::SERVICE_BRIDGE_MAX_RESPONSE_BYTES {
        return Err(PluginError::failed(
            "Bcode invocation context exceeds bound",
        ));
    }
    let settings = invocation_host::decode_settings(&bytes)
        .map_err(|_| PluginError::failed("invalid Bcode invocation context"))?;
    Ok(ProductInvocationContext {
        config: settings.config,
        transient_progress_limits: settings.transient_progress_limits,
        bridge: crate::ServiceBridge::from_owned(
            Arc::new(SharedProductHostBridge(services)),
            ServiceCancellation::from_shared(cancellation),
        ),
    })
}

impl SharedProductHostBridge {
    fn call(
        &self,
        operation: &str,
        payload: &[u8],
    ) -> Result<crate::ServiceBridgeResponse, crate::ServiceBridgeError> {
        let response = self
            .0
            .invoke(bmux_plugin_sdk::HostServiceRequest::new(
                invocation_host::CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                invocation_host::contract::INTERFACE_ID_STR,
                operation,
                payload,
            ))
            .map_err(|error| match error {
                // Typed rejection before dispatch: no effects occurred.
                bmux_plugin_sdk::PluginError::InvocationCancelled => {
                    crate::ServiceBridgeError::Cancelled
                }
                _ => crate::ServiceBridgeError::Unavailable,
            })?;
        invocation_host::decode_outcome(&response)
            .map_err(|_| {
                crate::ServiceBridgeError::Decode("invalid product host response".to_owned())
            })?
            .into_result()
    }
}

impl crate::ProductHostBridge for SharedProductHostBridge {
    fn request(
        &self,
        request: &crate::ServiceBridgeRequest,
    ) -> Result<crate::ServiceBridgeResponse, crate::ServiceBridgeError> {
        if let crate::ServiceBridgeRequest::WriteArtifact(artifact) = request
            && let Some(parts) = invocation_host::artifact_part_calls(artifact)
        {
            let mut answer = Err(crate::ServiceBridgeError::Unavailable);
            for part in parts {
                let (operation, payload) = part?;
                answer = self.call(&operation, &payload);
                // Every part is answered as written; anything else settles the artifact.
                if !matches!(
                    answer,
                    Ok(crate::ServiceBridgeResponse::Artifact(
                        bcode_tool::ToolArtifactWriteResolution::Written { .. }
                    ))
                ) {
                    break;
                }
            }
            return answer;
        }
        let (operation, payload) = invocation_host::bridge_call(request)?;
        self.call(&operation, &payload)
    }

    fn credential(
        &self,
        selection: &crate::PluginCredentialSelection,
    ) -> Result<crate::SensitiveCredential, crate::PluginCredentialError> {
        let request = invocation_host::credential_request(selection)
            .map_err(|_| crate::PluginCredentialError::Unavailable)?;
        let mut response = self
            .0
            .invoke(bmux_plugin_sdk::HostServiceRequest::new(
                invocation_host::CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                invocation_host::credential_contract::INTERFACE_ID_STR,
                invocation_host::credential_contract::OP_READ.as_str(),
                &request,
            ))
            .map_err(|_| crate::PluginCredentialError::Unavailable)?;
        let credential = invocation_host::decode_credential(&response);
        zeroize::Zeroize::zeroize(&mut response);
        credential
    }
}

/// Structured-output CLI author entrypoint. Parsing stays at the author-local
/// boundary; only argv and product result data cross the extension contract.
///
/// An outcome that has a host action must have no output and a zero exit code, or it is
/// rejected.
pub type PortableCliInvoke = fn(
    clap::ArgMatches,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<bcode_command::cli::CliOutcome, String>>
            + Send
            + 'static,
    >,
>;

/// Factory for a fresh scoped product extension.
pub type ProductExtensionFactory = fn(PluginCreateContext) -> Arc<dyn ProductComponentExtension>;

/// Component-local author registrations. Factories remain Rust-native; only
/// versioned extension operations/values are transported by the shared ABI.
#[derive(Clone, Default)]
pub struct ProductRegistrations {
    /// Frontend-local CLI handler; never dispatched through model tools.
    pub cli: Option<crate::StaticCliRegistration>,
    /// Structured-output CLI handler. Absence rejects portable execution rather
    /// than redirecting process-global stdout/stderr or invoking a print handler.
    pub portable_cli: Option<PortableCliInvoke>,
    /// A fresh native frontend registry per selected frontend instance.
    #[cfg(feature = "tui")]
    pub frontend: Option<fn() -> crate::tui::PluginTuiRegistry>,
    /// Portable frontend adapters owned by the product presentation layer.
    pub extensions: std::collections::BTreeMap<String, ProductExtensionFactory>,
    /// Existing renderer-neutral interaction factory declarations.
    pub interactions: Option<fn() -> crate::interaction::PluginInteractionRegistry>,
    /// Configurable bound for the portable interaction resource adapter.
    pub interaction_policy: resources::InteractionResourcePolicy,
    /// Existing local composer contributor factories.
    pub composer: Option<fn() -> crate::composer::PluginComposerRegistry>,
}

/// One BPDL-generated contract a plugin serves, as its manifest declares it.
///
/// Its wire interface id and contract identity are the evidence a host needs to route
/// checked frames to it; its lowered packages are the schema its manifest declares for
/// JSON callers to bridge through.
struct ServedContract {
    /// Generated wire interface id (`<name>/v<N>`).
    interface_id: bmux_plugin_sdk::InterfaceId,
    /// Generated `SERVICE_CONTRACT` identity bytes.
    contract: &'static [u8],
    /// The contract crate's `SERVICE_PACKAGES`: the declaring package's lowered IR
    /// first, then its imports, as JSON.
    packages: &'static str,
}

impl ProductRegistrations {
    fn instance_extensions(
        &self,
        scope: &PluginCreateContext,
    ) -> std::collections::BTreeMap<String, Arc<dyn ProductComponentExtension>> {
        let extensions: std::collections::BTreeMap<_, _> = self
            .extensions
            .iter()
            .map(|(contract, factory)| (contract.clone(), factory(scope.clone())))
            .collect();
        #[cfg(feature = "tui")]
        {
            let mut extensions = extensions;
            if scope.role == ComponentRole::Frontend
                && let Some(factory) = self.frontend
            {
                extensions.insert(
                    crate::tui::portable::TUI_FRONTEND_CONTRACT.to_owned(),
                    crate::tui::portable::extension(factory, scope.clone()),
                );
            }
            extensions
        }
        #[cfg(not(feature = "tui"))]
        {
            extensions
        }
    }

    /// Attach renderer-neutral interaction controllers for native and portable dispatch.
    #[must_use]
    pub fn with_interactions(
        mut self,
        factory: fn() -> crate::interaction::PluginInteractionRegistry,
    ) -> Self {
        self.interactions = Some(factory);
        self
    }
    /// Attach composer contributors to this selected local frontend.
    #[must_use]
    pub const fn with_composer(
        mut self,
        factory: fn() -> crate::composer::PluginComposerRegistry,
    ) -> Self {
        self.composer = Some(factory);
        self
    }
    /// Attach native CLI grammar/classification and local execution.
    #[must_use]
    pub const fn with_cli(mut self, cli: crate::StaticCliRegistration) -> Self {
        self.cli = Some(cli);
        self
    }
    /// Attach the handler that returns output instead of printing to the process.
    ///
    /// It is ignored unless [`Self::with_cli`] also supplies the grammar.
    #[must_use]
    pub const fn with_portable_cli(mut self, invoke: PortableCliInvoke) -> Self {
        self.portable_cli = Some(invoke);
        self
    }
    /// Attach a fresh frontend registry factory independent of static packaging.
    ///
    /// Each frontend instance installs B3's portable adapter with this same factory
    /// and creation context. The frontend operation contract carries BMUX embedded
    /// plugin surfaces; it is not wire-compatible with earlier frontend versions.
    /// Backend instances do not install or advertise either frontend contract.
    #[cfg(feature = "tui")]
    #[must_use]
    pub fn with_frontend(mut self, frontend: fn() -> crate::tui::PluginTuiRegistry) -> Self {
        self.frontend = Some(frontend);
        self
    }
    /// Attach a negotiated product extension adapter, rejecting duplicate names.
    ///
    /// # Errors
    /// Returns an error when a name is invalid, reserved or already registered.
    pub fn register_extension(
        &mut self,
        contract: String,
        extension: fn(PluginCreateContext) -> Arc<dyn ProductComponentExtension>,
    ) -> PluginResult<()> {
        #[cfg(feature = "tui")]
        if contract == crate::tui::portable::TUI_FRONTEND_CONTRACT
            || contract == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID
        {
            return Err(PluginCommandError::invalid_arguments(
                "frontend contracts are installed by with_frontend",
            ));
        }
        if contract.is_empty()
            || contract.len() > 256
            || contract.chars().any(char::is_control)
            || crate::cli_extension::is_cli_contract(&contract)
            || contract == bcode_plugin_models::activation::EXTENSION_POINT
            || contract == resources::INTERACTION_RESOURCE_CONTRACT
            || contract == composer::COMPOSER_ACTIVATE_CONTRACT
            || contract == extensions::PRODUCT_EXTENSIONS_CONTRACT
            || self.extensions.contains_key(&contract)
        {
            return Err(PluginCommandError::invalid_arguments(
                "invalid or duplicate component contract",
            ));
        }
        self.extensions.insert(contract, extension);
        Ok(())
    }
}

/// One presentation extension of a component, called through shared extension dispatch.
///
/// Concrete
/// presentation owners retain geometry/revision/commit authority; this trait
/// introduces no alternate resource manager or renderer layout across the ABI.
pub trait ProductComponentExtension: Send + Sync {
    /// Release instance-local extension resources during successful deactivation.
    ///
    /// # Errors
    /// Returns an error when cleanup needs retry; the host must retain the instance.
    fn close(&self) -> PluginResult<()> {
        Ok(())
    }
    /// Scoped author entrypoint. Override to capture an independently retained
    /// host session while the call is live; default keeps existing synchronous
    /// extensions compatible without opening capabilities they did not request.
    fn invoke_scoped(
        &self,
        scope: PluginCreateContext,
        call: PluginCallContext,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        let _ = scope;
        self.invoke(call, payload)
    }
    /// Invoke an already negotiated product contract.
    fn invoke(
        &self,
        call: PluginCallContext,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>>;
}

struct NativeProductService {
    registrations: ProductRegistrations,
    interaction_resources: Arc<resources::InteractionResources>,
}
impl BcodePluginService for NativeProductService {
    fn interaction_operation(
        &self,
        call: &PluginCallContext,
        request: resources::InteractionResourceRequest,
    ) -> PluginResult<resources::InteractionResourceResponse> {
        self.interaction_resources.execute(call, request)
    }
    fn interaction_registry(&self) -> Option<crate::interaction::PluginInteractionRegistry> {
        self.registrations.interactions.map(|factory| factory())
    }
    fn composer_registry(&self) -> Option<crate::composer::PluginComposerRegistry> {
        self.registrations.composer.map(|factory| factory())
    }
    fn cli_registration(&self) -> Option<crate::StaticCliRegistration> {
        self.registrations.cli
    }
    #[cfg(feature = "tui")]
    fn frontend_registry_factory(&self) -> Option<fn() -> crate::tui::PluginTuiRegistry> {
        self.registrations.frontend
    }
    #[cfg(feature = "tui")]
    fn frontend_registry(&self) -> Option<crate::tui::PluginTuiRegistry> {
        self.registrations.frontend.map(|create| create())
    }
}

/// The frontend component of a plugin whose backend is declared on the shared author API: it
/// serves the plugin's product registries and no backend operation.
struct FrontendComponent {
    scope: PluginCreateContext,
    plugin_id: String,
    registrations: ProductRegistrations,
    extensions: std::collections::BTreeMap<String, Arc<dyn ProductComponentExtension>>,
    composer_registry: Option<crate::composer::PluginComposerRegistry>,
    interaction_resources: Arc<resources::InteractionResources>,
}

impl FrontendComponent {
    fn new(
        scope: PluginCreateContext,
        plugin_id: String,
        registrations: ProductRegistrations,
    ) -> Self {
        Self {
            composer_registry: registrations.composer.map(|factory| factory()),
            extensions: registrations.instance_extensions(&scope),
            interaction_resources: Arc::new(resources::InteractionResources::new(
                registrations.interactions,
                registrations.interaction_policy,
            )),
            scope,
            plugin_id,
            registrations,
        }
    }
}

fn encode_extension(value: &impl Serialize) -> PluginResult<Vec<u8>> {
    let encoded = serde_json::to_vec(value)
        .map_err(|_| PluginCommandError::failed("component response encoding failed"))?;
    if encoded.len() > crate::SERVICE_BRIDGE_MAX_RESPONSE_BYTES {
        return Err(PluginCommandError::failed(
            "component response exceeds bound; do not replay operation",
        ));
    }
    Ok(encoded)
}

impl FrontendComponent {
    async fn invoke_cli_extension(
        &self,
        call: PluginCallContext,
        contract: &str,
        payload: &[u8],
    ) -> PluginResult<Vec<u8>> {
        use crate::cli_extension::{
            CLASSIFY, DESCRIBE, INVOKE, classify_contract, decode_request_frame, describe_contract,
            invoke_contract,
        };
        if contract == DESCRIBE {
            decode_request_frame::<describe_contract::client::DescribeEndpoint>(payload)
                .map_err(|_| PluginCommandError::invalid_arguments("invalid CLI describe"))?;
            let descriptor = self
                .registrations
                .cli
                .map(|registration| {
                    bcode_command::cli::CliDescriptor::extract((registration.command)())
                })
                .transpose()
                .map_err(|_| PluginCommandError::unavailable("unsupported CLI declaration"))?;
            return encode_cli_response::<describe_contract::client::DescribeEndpoint>(
                &descriptor.map(Into::into),
            );
        }
        if contract == CLASSIFY || contract == INVOKE {
            let registration = self
                .registrations
                .cli
                .ok_or_else(|| PluginCommandError::unavailable("CLI not registered"))?;
            let request: bcode_command::cli::CliArgvRequest = if contract == CLASSIFY {
                decode_request_frame::<classify_contract::client::ClassifyEndpoint>(payload)
                    .map(|call| call.request.into())
            } else {
                decode_request_frame::<invoke_contract::client::InvokeEndpoint>(payload)
                    .map(|call| call.request.into())
            }
            .map_err(|_| PluginCommandError::invalid_arguments("invalid CLI argv"))?;
            let matches = match bcode_command::cli::descriptor::parse_local(
                (registration.command)(),
                &request,
            ) {
                Ok(matches) => matches,
                Err(error) if contract == INVOKE => {
                    // Help/parser diagnostics are values, never process output.
                    let mut result = bcode_command::cli::CliOutcome {
                        exit_code: if error.use_stderr() { 2 } else { 0 },
                        ..bcode_command::cli::CliOutcome::default()
                    };
                    if error.use_stderr() {
                        result.stderr = error.to_string().into_bytes();
                    } else {
                        result.stdout = error.to_string().into_bytes();
                    }
                    return encode_cli_response::<invoke_contract::client::InvokeEndpoint>(
                        &result.into(),
                    );
                }
                Err(_) => {
                    return Err(PluginCommandError::invalid_arguments(
                        "CLI argv rejected by author parser",
                    ));
                }
            };
            if contract == CLASSIFY {
                return encode_cli_response::<classify_contract::client::ClassifyEndpoint>(
                    &bcode_command::cli::CliClassification {
                        requires_daemon: (registration.requires_daemon)(&matches),
                    }
                    .into(),
                );
            }
            if call.cancellation.is_cancelled() {
                return Err(PluginCommandError::unavailable("CLI invocation cancelled"));
            }
            let invoke = self.registrations.portable_cli.ok_or_else(|| {
                PluginCommandError::unavailable("structured CLI output adapter not registered")
            })?;
            let outcome = invoke(matches).await.map_err(PluginCommandError::failed)?;
            if outcome.host_action.is_some()
                && (outcome.exit_code != 0
                    || !outcome.stdout.is_empty()
                    || !outcome.stderr.is_empty())
            {
                return Err(PluginCommandError::failed(
                    "CLI host action conflicts with output or failure",
                ));
            }
            return encode_cli_response::<invoke_contract::client::InvokeEndpoint>(&outcome.into());
        }
        Err(PluginCommandError::invalid_arguments(
            "unsupported CLI contract",
        ))
    }
}

/// `E`'s response frame for a command line extension call, within the response bound.
fn encode_cli_response<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    response: &E::Response,
) -> PluginResult<Vec<u8>>
where
    E::Response: Serialize,
{
    let encoded = crate::cli_extension::response_frame::<E>(response)
        .map_err(|_| PluginCommandError::failed("component response encoding failed"))?;
    if encoded.len() > crate::SERVICE_BRIDGE_MAX_RESPONSE_BYTES {
        return Err(PluginCommandError::failed(
            "component response exceeds bound; do not replay operation",
        ));
    }
    Ok(encoded)
}

impl PluginInstance for FrontendComponent {
    fn deactivate(&self, _context: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            self.interaction_resources.clear()?;
            for extension in self.extensions.values() {
                extension.close()?;
            }
            Ok(())
        })
    }
    fn extension(
        &self,
        call: PluginCallContext,
        contract: String,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(async move {
            if payload.len() > crate::SERVICE_BRIDGE_MAX_REQUEST_BYTES {
                return Err(PluginCommandError::invalid_arguments(
                    "component request exceeds bound",
                ));
            }
            if contract == extensions::PRODUCT_EXTENSIONS_CONTRACT {
                if !payload.is_empty() {
                    return Err(PluginCommandError::invalid_arguments(
                        "extension discovery expects empty payload",
                    ));
                }
                #[cfg(feature = "tui")]
                let native_frontend = self.registrations.frontend.is_some();
                #[cfg(not(feature = "tui"))]
                let native_frontend = false;
                return encode_extension(&ProductExtensionDescriptor {
                    plugin_id: self.plugin_id.clone(),
                    role: ComponentRole::Frontend,
                    contracts: self.registration_contracts()?,
                    native_frontend,
                });
            }
            if crate::cli_extension::is_cli_contract(&contract) {
                return self.invoke_cli_extension(call, &contract, &payload).await;
            }
            if contract == composer::COMPOSER_ACTIVATE_CONTRACT {
                if call.cancellation.is_cancelled() {
                    return Err(PluginCommandError::unavailable(
                        "frontend composer unavailable",
                    ));
                }
                let request: composer::ComposerActivateRequest = serde_json::from_slice(&payload)
                    .map_err(|_| {
                    PluginCommandError::invalid_arguments("invalid composer activation request")
                })?;
                let registry = self
                    .composer_registry
                    .as_ref()
                    .ok_or_else(|| PluginCommandError::unavailable("composer not registered"))?;
                let activation = registry
                    .activate(&request.kind, &request.document)
                    .map_err(|_| {
                        PluginCommandError::invalid_arguments("composer activation rejected")
                    })?;
                return encode_extension(&activation);
            }
            if contract == resources::INTERACTION_RESOURCE_CONTRACT {
                return self.interaction_resources.invoke(&call, &payload);
            }
            let Some(extension) = self.extensions.get(&contract) else {
                return Err(PluginCommandError::invalid_arguments(
                    "unsupported product extension",
                ));
            };
            extension
                .invoke_scoped(self.scope.clone(), call, payload)
                .await
        })
    }
    fn registration_contracts(&self) -> PluginResult<Vec<bmux_plugin_sdk::RegistrationContract>> {
        let mut interfaces = vec![extensions::PRODUCT_EXTENSIONS_CONTRACT.to_owned()];
        if self.registrations.cli.is_some() {
            interfaces.push(crate::cli_extension::DESCRIBE.to_owned());
            interfaces.push(crate::cli_extension::CLASSIFY.to_owned());
            if self.registrations.portable_cli.is_some() {
                interfaces.push(crate::cli_extension::INVOKE.to_owned());
            }
        }
        if self.registrations.composer.is_some() {
            interfaces.push(composer::COMPOSER_ACTIVATE_CONTRACT.to_owned());
        }
        if self.registrations.interactions.is_some() {
            interfaces.push(resources::INTERACTION_RESOURCE_CONTRACT.to_owned());
        }
        interfaces.extend(self.extensions.keys().cloned());
        #[cfg(feature = "tui")]
        if self.registrations.frontend.is_some() {
            interfaces.push(crate::tui::portable::TUI_FRONTEND_CONTRACT.to_owned());
            interfaces
                .push(bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID.to_owned());
        }
        // The selected declaration is authoritative even before runtime extension
        // discovery. Both routes may contribute the same operation contract.
        interfaces.sort();
        interfaces.dedup();
        Ok(interfaces
            .into_iter()
            .map(|interface| bmux_plugin_sdk::RegistrationContract {
                kind: bmux_plugin_sdk::RegistrationKind::Extension,
                name: interface.clone(),
                version: {
                    #[cfg(feature = "tui")]
                    if interface == crate::tui::portable::TUI_FRONTEND_CONTRACT {
                        crate::tui::portable::TUI_FRONTEND_VERSION
                    } else if interface
                        == bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID
                    {
                        bmux_plugin::surface::embedded::EMBEDDED_SURFACE_VERSION
                    } else {
                        1
                    }
                    #[cfg(not(feature = "tui"))]
                    {
                        1
                    }
                },
                interface,
            })
            .collect())
    }
    fn register_typed_services(&self, registry: &mut TypedServiceRegistry) -> PluginResult<()> {
        let provider: Arc<dyn BcodePluginService> = Arc::new(NativeProductService {
            registrations: self.registrations.clone(),
            interaction_resources: self.interaction_resources.clone(),
        });
        registry.insert_typed(
            bmux_plugin_sdk::HostScope::new("bcode.product")
                .map_err(|_| PluginCommandError::unavailable("invalid product scope"))?,
            bmux_plugin_sdk::ServiceKind::Command,
            PRODUCT_SERVICE_INTERFACE,
            provider,
        );
        Ok(())
    }
}

/// Derive shared identity and contracts from the existing product manifest.
///
/// All product metadata remains embedded; parsing never activates an instance.
///
/// # Errors
/// Returns an error for malformed manifests or missing identity/version fields.
fn metadata_from_manifest(
    manifest: &str,
    registrations: &ProductRegistrations,
) -> PluginResult<PluginMetadata> {
    let value: toml::Value = toml::from_str(manifest)
        .map_err(|_| PluginCommandError::invalid_arguments("invalid Bcode plugin manifest"))?;
    let identity = |field: &str| -> PluginResult<String> {
        value
            .get(field)
            .and_then(toml::Value::as_str)
            .filter(|value| {
                !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
            })
            .map(str::to_owned)
            .ok_or_else(|| {
                PluginCommandError::invalid_arguments("missing or invalid plugin identity")
            })
    };
    let mut roles = vec![ComponentRole::Backend];
    let native_frontend = {
        #[cfg(feature = "tui")]
        {
            registrations.frontend.is_some()
        }
        #[cfg(not(feature = "tui"))]
        {
            false
        }
    };
    if registrations.cli.is_some()
        || native_frontend
        || registrations.interactions.is_some()
        || registrations.composer.is_some()
        || !registrations.extensions.is_empty()
    {
        roles.push(ComponentRole::Frontend);
    }
    let mut interfaces = std::collections::BTreeSet::new();
    if let Some(services) = value.get("services").and_then(toml::Value::as_array) {
        for service in services {
            let interface = service
                .get("interface_id")
                .and_then(toml::Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    PluginCommandError::invalid_arguments("service interface missing")
                })?;
            interfaces.insert(interface.to_owned());
        }
    }
    let required_capabilities = value
        .get("required_capabilities")
        .map(|values| {
            values
                .as_array()
                .ok_or_else(|| {
                    PluginCommandError::invalid_arguments("invalid required capabilities")
                })?
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        PluginCommandError::invalid_arguments("invalid required capability")
                    })
                })
                .collect::<PluginResult<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(PluginMetadata {
        plugin_id: identity("id")?,
        version: identity("version")?,
        roles,
        required_capabilities,
        contracts: interfaces
            .into_iter()
            .map(|interface_id| {
                let major = interface_id
                    .rsplit_once("/v")
                    .and_then(|(_, version)| version.parse::<u16>().ok())
                    .filter(|version| *version != 0)
                    .ok_or_else(|| {
                        PluginCommandError::invalid_arguments(
                            "unsupported product interface version",
                        )
                    })?;
                Ok(ContractDescriptor {
                    interface_id,
                    major,
                    minor: 0,
                })
            })
            .collect::<PluginResult<Vec<_>>>()?,
        manifest_toml: Some(manifest.to_owned()),
    })
}

/// The definition of a plugin declared on the shared author API (`impl Plugin`), described
/// by its product manifest.
///
/// `services` are the generated descriptors of the BPDL interfaces it serves and `packages`
/// their contract crates' `SERVICE_PACKAGES`, in the same order; `declare()` must provide
/// exactly those interfaces. The
/// component serves its contracts alone: no frontend registries.
///
/// # Errors
/// Returns an error for a malformed manifest, an undeclared provided interface, `services` and
/// `packages` of different lengths, or an invalid declaration.
pub fn declared_plugin_definition<P>(
    manifest: &str,
    services: &'static [bmux_plugin_sdk::ServiceInterfaceDescriptor],
    packages: &'static [&'static str],
) -> PluginResult<PluginDefinition>
where
    P: bmux_plugin_sdk::author::Plugin + Default,
{
    declared_plugin_definition_with_frontend::<P>(
        manifest,
        services,
        packages,
        ProductRegistrations::default(),
    )
}

/// [`declared_plugin_definition`] for a plugin that also has a frontend component.
///
/// Its backend is the declared plugin, and its frontend serves `frontend`'s registrations
/// (TUI, CLI, interactions, composer, presentation extensions) as product registries.
///
/// # Errors
/// As [`declared_plugin_definition`].
pub fn declared_plugin_definition_with_frontend<P>(
    manifest: &str,
    services: &'static [bmux_plugin_sdk::ServiceInterfaceDescriptor],
    packages: &'static [&'static str],
    frontend: ProductRegistrations,
) -> PluginResult<PluginDefinition>
where
    P: bmux_plugin_sdk::author::Plugin + Default,
{
    let metadata = metadata_from_manifest(manifest, &frontend)?;
    if services.len() != packages.len() {
        return Err(PluginCommandError::failed(
            "every provided interface needs its contract packages",
        ));
    }
    let contracts = services
        .iter()
        .zip(packages)
        .map(|(descriptor, packages)| ServedContract {
            interface_id: descriptor.interface_id.clone(),
            contract: descriptor.contract,
            packages,
        })
        .collect::<Vec<_>>();
    // Every extension point the plugin's declarations extend is listed in its manifest. Bcode
    // product manifests carry no contribution data, so its extension points declare none.
    let extensions = {
        let mut declarations = bmux_plugin_sdk::author::Declarations::<P>::default();
        P::declare(&mut declarations);
        let data = bcode_plugin_models::activation::contribution_data()
            .map_err(|_| PluginCommandError::failed("contribution data encoding failed"))?;
        declarations
            .contributions()
            .map(|(point, _)| (point.to_owned(), data.clone()))
            .collect::<Vec<_>>()
    };
    let (metadata, declaration_error) =
        manifest::shared_metadata(metadata, &contracts, &extensions);
    if let Some(error) = declaration_error {
        return Err(PluginCommandError::failed(error));
    }
    let declaration = metadata.manifest_toml.clone().unwrap_or_default();
    // Validate the declarations once, before any host creates an instance.
    bmux_plugin_sdk::author::DeclaredInstance::new(P::default(), &declaration, services)?;
    let plugin_id = metadata.plugin_id.clone();
    let definition = PluginDefinition::new(metadata, move |scope: PluginCreateContext| {
        if scope.role == ComponentRole::Frontend {
            return Ok(Arc::new(FrontendComponent::new(
                scope,
                plugin_id.clone(),
                frontend.clone(),
            )) as Arc<dyn PluginInstance>);
        }
        Ok(Arc::new(
            bmux_plugin_sdk::author::DeclaredInstance::new(P::default(), &declaration, services)?
                .for_instance(scope.instance),
        ) as Arc<dyn PluginInstance>)
    });
    definition.declarations()?;
    Ok(definition)
}

/// Declare a plugin on the shared author API (`impl Plugin`) described by its product manifest.
///
/// Emits `PLUGIN_MANIFEST` (the manifest text), `plugin_definition()`, and the single
/// dynamic-library entry symbol when the BMUX packager builds the crate, exactly as BMUX's
/// `plugin!` does.
///
/// ```ignore
/// bcode_plugin_sdk::declared_plugin!(
///     GraphitePlugin,
///     manifest = include_str!("../bcode-plugin.toml"),
///     provides = [(contract::SERVICE_DESCRIPTOR, models::bpdl::SERVICE_PACKAGES)],
/// );
/// ```
#[macro_export]
macro_rules! declared_plugin {
    ($plugin:ty, manifest = $manifest:expr, provides = [$(($descriptor:expr, $packages:expr)),* $(,)?], frontend = $frontend:expr $(,)?) => {
        /// This plugin's product manifest, for hosts that register it without its source tree.
        pub const PLUGIN_MANIFEST: &str = $manifest;
        /// This crate's plugin definition (inert until the host creates an instance).
        ///
        /// # Panics
        /// Panics when the embedded declaration is invalid, which the crate's tests catch.
        #[must_use]
        pub fn plugin_definition() -> $crate::definition::PluginDefinition {
            static SERVICES: &[$crate::__shared::ServiceInterfaceDescriptor] = &[$($descriptor),*];
            static PACKAGES: &[&str] = &[$($packages),*];
            $crate::definition::declared_plugin_definition_with_frontend::<$plugin>(
                PLUGIN_MANIFEST, SERVICES, PACKAGES, $frontend,
            )
            .expect("embedded Bcode plugin declaration must be valid")
        }
        $crate::__shared::packaged_entry!(plugin_definition);
    };
    ($plugin:ty, manifest = $manifest:expr, provides = [$(($descriptor:expr, $packages:expr)),* $(,)?] $(,)?) => {
        /// This plugin's product manifest, for hosts that register it without its source tree.
        pub const PLUGIN_MANIFEST: &str = $manifest;
        /// This crate's plugin definition (inert until the host creates an instance).
        ///
        /// # Panics
        /// Panics when the embedded declaration is invalid, which the crate's tests catch.
        #[must_use]
        pub fn plugin_definition() -> $crate::definition::PluginDefinition {
            static SERVICES: &[$crate::__shared::ServiceInterfaceDescriptor] = &[$($descriptor),*];
            static PACKAGES: &[&str] = &[$($packages),*];
            $crate::definition::declared_plugin_definition::<$plugin>(
                PLUGIN_MANIFEST, SERVICES, PACKAGES,
            )
                .expect("embedded Bcode plugin declaration must be valid")
        }
        $crate::__shared::packaged_entry!(plugin_definition);
    };
}
