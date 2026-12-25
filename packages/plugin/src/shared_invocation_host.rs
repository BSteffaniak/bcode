//! Retained exact-invocation product authority; no ambient or polling-thread binding.
use bcode_plugin_sdk::definition::invocation_services::{
    self, Artifact, ConfiguredCredentials, ConfiguredName, Exchange, HostAnswer, InvocationServices,
};
use bcode_plugin_sdk::definition::{
    ProductHostOutcome, ProductInvocationSettings, invocation_host,
};
use bcode_plugin_sdk::{
    PluginCredentialError, PluginCredentialSelection, SensitiveCredential, ServiceBridgeRequest,
    ServiceBridgeResponse,
};
use bcode_tool::{
    ToolArtifactWriteRequest, ToolArtifactWriteResolution, ToolExchangeResolution,
    ToolInvocationInputResolution,
};
use bmux_plugin_sdk::HostServiceDispatch;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use zeroize::Zeroize as _;

/// Credentials one invocation may ask for, answered or refused.
const MAX_CREDENTIAL_READS: usize = 4;

/// Exact selected owner identity; IDs validate binding, never confer authority.
#[derive(Clone)]
pub struct Binding {
    pub runtime: bmux_plugin_runtime::PluginRuntimeScopeId,
    pub instance: bmux_plugin_runtime::PluginInstanceId,
    pub activation: bmux_plugin_runtime::PluginActivationId,
    pub invocation: bmux_plugin_runtime::RuntimeInvocationId,
    pub context: bcode_plugin_sdk::NativeServiceContext,
}

/// What the host grants one invocation beyond its plugin's own settings.
#[derive(Clone, Default)]
pub struct HostAuthority {
    /// Answers the invocation's credential reads; `None` refuses them all.
    pub credentials: Option<crate::SensitiveCredentialResolver>,
    /// Answers reads of the credentials the plugin's configuration names; `None` refuses them.
    pub configured: Option<ConfiguredSource>,
    /// Answers the invocation's artifacts, input and exchanges; `None` has none of them.
    pub host: Option<Arc<dyn bcode_plugin_sdk::InvocationHost>>,
}

/// The credentials a plugin's own configuration names, resolved when they are read.
#[derive(Clone)]
pub struct ConfiguredSource {
    pub plugin_id: String,
    pub interface_id: String,
    pub operation: String,
    pub config: serde_json::Value,
    pub resolver: Option<crate::PluginSecretResolver>,
}

impl ConfiguredSource {
    /// Resolve the plugin's secret references and keep those `names` asks for.
    fn resolve(
        &self,
        names: Vec<ConfiguredName>,
    ) -> Result<ConfiguredCredentials, PluginCredentialError> {
        let mut found = ConfiguredCredentials::default();
        let Some(resolver) = &self.resolver else {
            return Ok(found);
        };
        let mut secrets = resolver(&self.interface_id, &self.operation, &self.config)
            .map_err(|message| PluginCredentialError::Unresolved { message })?;
        let mut malformed = None;
        for name in names {
            // The host keys them by owner, so a plugin reaches only its own.
            let key = format!(
                "{}/{}/{}",
                self.plugin_id, name.provider_id, name.credential_id
            );
            // A blank one is no credential.
            if let Some(value) = secrets
                .remove(&key)
                .filter(|value| !value.trim().is_empty())
                && found.insert(name, value).is_err()
            {
                malformed = Some(format!("credential '{key}' is too large or malformed"));
            }
        }
        for value in secrets.values_mut() {
            value.zeroize();
        }
        malformed.map_or(Ok(found), |message| {
            Err(PluginCredentialError::Unresolved { message })
        })
    }
}

/// Per-operation retained product authority. The shared loader must install this
/// only on its newly allocated invocation; never bind it instance-wide.
pub struct InvocationDispatch {
    binding: Binding,
    partial: PartialArtifact,
    services: Arc<InvocationServices>,
}

/// A host without artifacts, input or anyone to ask.
struct NoHost;

impl bcode_plugin_sdk::InvocationHost for NoHost {}

/// The asynchronous services of one invocation, within its authority.
pub struct AuthorizedHost {
    authority: HostAuthority,
    credential_reads: AtomicUsize,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
}

impl AuthorizedHost {
    pub const fn new(
        authority: HostAuthority,
        cancellation: bcode_plugin_sdk::ServiceCancellation,
    ) -> Self {
        Self {
            authority,
            credential_reads: AtomicUsize::new(0),
            cancellation,
        }
    }

    /// Take one of the invocation's credential reads. Every read counts, also a refused one,
    /// so a plugin cannot probe for credentials.
    fn admit_credential_read(&self) -> bool {
        self.credential_reads.fetch_add(1, Ordering::SeqCst) < MAX_CREDENTIAL_READS
    }

    fn host(&self) -> &dyn bcode_plugin_sdk::InvocationHost {
        self.authority.host.as_deref().unwrap_or(&NoHost)
    }
}

impl bcode_plugin_sdk::InvocationHost for AuthorizedHost {
    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        self.host().write_artifact(artifact)
    }

    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        self.host().receive_input(timeout)
    }

    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        self.host().exchange(exchange)
    }

    fn credential(
        &self,
        selection: PluginCredentialSelection,
    ) -> HostAnswer<Result<SensitiveCredential, PluginCredentialError>> {
        let answer = self
            .admit_credential_read()
            .then_some(self.authority.credentials.as_ref())
            .flatten()
            .map(|resolve| resolve(selection, self.cancellation.clone()));
        let cancellation = self.cancellation.clone();
        Box::pin(async move {
            let credential = answer.ok_or(PluginCredentialError::Unavailable)?.await;
            // Cancelled while the host resolved it: the material is not handed out.
            credential
                .ok()
                .filter(|_| !cancellation.is_cancelled())
                .ok_or(PluginCredentialError::Unavailable)
        })
    }

    fn configured_credentials(
        &self,
        names: Vec<ConfiguredName>,
    ) -> HostAnswer<Result<ConfiguredCredentials, PluginCredentialError>> {
        let source = self
            .admit_credential_read()
            .then(|| self.authority.configured.clone())
            .flatten();
        let cancellation = self.cancellation.clone();
        Box::pin(async move {
            let source = source.ok_or(PluginCredentialError::Unavailable)?;
            let (answer, resolved) = tokio::sync::oneshot::channel();
            // Resolving reads credential files, so it gets a thread of its own. It ends by
            // itself when the invocation stops waiting for it.
            std::thread::Builder::new()
                .name("bcode-plugin-credentials".to_owned())
                .spawn(move || answer.send(source.resolve(names)).is_ok())
                .map_err(|_| PluginCredentialError::Unavailable)?;
            let credentials = resolved
                .await
                .unwrap_or(Err(PluginCredentialError::Unavailable))?;
            if cancellation.is_cancelled() {
                return Err(PluginCredentialError::Unavailable);
            }
            Ok(credentials)
        })
    }
}

/// The host services `dispatch` offers the author of `invocation`, on both routes.
pub fn bound_services(
    dispatch: Arc<impl HostServiceDispatch + 'static>,
    invocation: &bmux_plugin_runtime::InvocationScope,
) -> bmux_plugin_sdk::definition::PluginHostServices {
    let asynchronous = Arc::clone(&dispatch);
    let async_scope = invocation.clone();
    let scope = invocation.clone();
    bmux_plugin_sdk::definition::PluginHostServices::new(move |request| {
        dispatch.invoke(&scope, request)
    })
    .with_async(move |request| asynchronous.invoke_async(&async_scope, request))
}

/// The artifact this invocation is sending in parts, and how many have arrived.
type PartialArtifact = std::sync::Mutex<Option<(usize, ToolArtifactWriteRequest)>>;
impl InvocationDispatch {
    #[must_use]
    pub fn new(binding: Binding, authority: HostAuthority) -> Self {
        let cancellation = binding.context.cancellation.clone();
        Self {
            binding,
            partial: std::sync::Mutex::new(None),
            services: Arc::new(InvocationServices::new(Arc::new(AuthorizedHost::new(
                authority,
                cancellation,
            )))),
        }
    }

    /// Admit one call of the bound invocation, which is held until the call settles.
    fn admit(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: &bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_runtime::AdmissionGuard> {
        let binding = &self.binding;
        if invocation.runtime_id() != binding.runtime
            || invocation.instance_id() != binding.instance
            || invocation.id() != binding.invocation
            || invocation
                .activation_id()
                .map_err(|_| protocol("invocation activation unavailable"))?
                != binding.activation
            || request.capability != invocation_host::CAPABILITY
            || request.payload.len() > bcode_plugin_sdk::SERVICE_BRIDGE_MAX_REQUEST_BYTES
            || (request.interface != invocation_host::contract::INTERFACE_ID_STR
                && request.interface != invocation_host::settings_contract::INTERFACE_ID_STR
                && !invocation_services::serves(request.interface))
        {
            return Err(protocol("invocation host authority mismatch"));
        }
        let admission = invocation
            .try_admit()
            .map_err(|_| protocol("invocation host is closed"))?;
        if binding.context.cancellation.is_cancelled() {
            return Err(bmux_plugin_sdk::PluginError::InvocationCancelled);
        }
        if request.kind != bmux_plugin_sdk::ServiceKind::Command {
            return Err(protocol("invocation host requires command semantics"));
        }
        Ok(admission)
    }
}

impl HostServiceDispatch for InvocationDispatch {
    fn invoke(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let _admission = self.admit(invocation, &request)?;
        if invocation_services::serves(request.interface) {
            return Err(protocol("this invocation service is asynchronous"));
        }
        dispatch_bound(&self.binding, &self.partial, &request)
    }

    fn invoke_async(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        // Admission happens before scheduling, under the same runtime protocol as closure.
        let admission = self.admit(invocation, &request.as_request());
        let services = Arc::clone(&self.services);
        let cancellation = self.binding.context.cancellation.clone();
        Box::pin(async move {
            let _admission = admission?;
            if !invocation_services::serves(&request.interface) {
                // These operations block until the host answers; they never run on the
                // thread that polls the plugin.
                return Err(protocol("this invocation service is synchronous"));
            }
            tokio::select! {
                biased;
                // A completed answer is authoritative even when cancellation arrived with it.
                answer = services.serve(request) => answer,
                () = cancellation.cancelled() => {
                    Err(bmux_plugin_sdk::PluginError::InvocationCancelled)
                }
            }
        })
    }
}
enum Joined {
    Complete(ToolArtifactWriteRequest),
    /// The answer to a part that others follow.
    Waiting(ProductHostOutcome),
}

/// Add one part to the artifact being received. Parts arrive in order; a first part replaces an
/// artifact that was never completed.
fn join_artifact_part(
    partial: &PartialArtifact,
    part: invocation_host::ArtifactPart,
    artifact: ToolArtifactWriteRequest,
) -> bmux_plugin_sdk::Result<Joined> {
    let mut held = partial
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let whole = if part.index == 0 {
        artifact
    } else {
        let (received, mut whole) = held
            .take()
            .ok_or_else(|| protocol("artifact part without a beginning"))?;
        if received != part.index
            || whole.artifact_id != artifact.artifact_id
            || whole.invocation_id != artifact.invocation_id
            || whole.bytes.len().saturating_add(artifact.bytes.len())
                > bcode_plugin_sdk::SERVICE_BRIDGE_MAX_ARTIFACT_REQUEST_BYTES
        {
            return Err(protocol("artifact parts do not fit together"));
        }
        whole.bytes.extend_from_slice(&artifact.bytes);
        whole
    };
    if part.last {
        return Ok(Joined::Complete(whole));
    }
    let received = ServiceBridgeResponse::Artifact(ToolArtifactWriteResolution::Written {
        artifact_id: whole.artifact_id.clone(),
        byte_len: u64::try_from(whole.bytes.len()).unwrap_or(u64::MAX),
        reference: serde_json::Value::Null,
    });
    *held = Some((part.index + 1, whole));
    drop(held);
    Ok(Joined::Waiting(ProductHostOutcome::Responded {
        response: received,
    }))
}

/// Answer one admitted synchronous call.
fn dispatch_bound(
    binding: &Binding,
    partial: &PartialArtifact,
    request: &bmux_plugin_sdk::HostServiceRequest<'_>,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    if request.interface == invocation_host::settings_contract::INTERFACE_ID_STR {
        if request.operation != invocation_host::settings_contract::OP_READ.as_str()
            || !invocation_host::is_settings_request(request.payload)
        {
            return Err(protocol("unexpected invocation settings request"));
        }
        return invocation_host::settings_response(&ProductInvocationSettings {
            config: binding.context.config.clone(),
            transient_progress_limits: binding.context.transient_progress_limits,
        })
        .map_err(|_| protocol("invocation settings encoding failed"));
    }
    let product_request =
        match invocation_host::decode_artifact_part(request.operation, request.payload) {
            Some((part, artifact)) => match join_artifact_part(partial, part, artifact)? {
                Joined::Complete(artifact) => ServiceBridgeRequest::WriteArtifact(artifact),
                Joined::Waiting(received) => {
                    return invocation_host::outcome_response(&received)
                        .map_err(|_| protocol("product host response encoding failed"));
                }
            },
            None => invocation_host::decode_bridge_call(request.operation, request.payload)
                .ok_or_else(|| protocol("invalid invocation host operation"))?,
        };
    let outcome = match binding.context.bridge.request(&product_request) {
        // Proven rejection before dispatch stays a typed port rejection, so the
        // author sees cancellation without the host call poisoning its port.
        Err(bcode_plugin_sdk::ServiceBridgeError::Host { status })
            if status == crate::NATIVE_BRIDGE_CANCELLED_BEFORE_DISPATCH =>
        {
            return Err(bmux_plugin_sdk::PluginError::InvocationCancelled);
        }
        // After dispatch, success and failure alike are product outcomes the
        // author must observe; the port transport itself succeeded.
        result => bcode_plugin_sdk::definition::ProductHostOutcome::from_result(result),
    };
    invocation_host::outcome_response(&outcome)
        .map_err(|_| protocol("product host response encoding failed"))
}
/// Explicit extension-call services bound to one real invocation scope.
pub struct ExtensionDispatch {
    pub invocation: bmux_plugin_runtime::InvocationScope,
    pub services: bmux_plugin_sdk::definition::PluginHostServices,
}
impl ExtensionDispatch {
    fn admit(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_runtime::AdmissionGuard> {
        if invocation.id() != self.invocation.id()
            || invocation.instance_id() != self.invocation.instance_id()
            || invocation.runtime_id() != self.invocation.runtime_id()
        {
            return Err(protocol("selected extension authority mismatch"));
        }
        self.invocation
            .try_admit()
            .map_err(|_| protocol("selected extension invocation closed"))
    }
}
impl HostServiceDispatch for ExtensionDispatch {
    fn open_retained_host_v2(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::abi::retained::RetainedHostPort> {
        let _admission = self.admit(invocation)?;
        self.services.open_retained_host_v2()
    }

    fn open_retained_host(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::abi::retained::RetainedHostPort> {
        let _admission = self.admit(invocation)?;
        self.services.open_retained_host()
    }

    fn invoke_async(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        // Admission happens before scheduling, under the same runtime protocol
        // as closure. The async callback never borrows renderer or stack state.
        let admission = self.admit(invocation);
        let services = self.services.clone();
        Box::pin(async move {
            let _admission = admission?;
            services.call_service_async(request).await
        })
    }
    fn invoke(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let _admission = self.admit(invocation)?;
        self.services.invoke(request)
    }
}

fn protocol(details: &str) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: details.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(label: &str) -> bcode_plugin_sdk::NativeServiceContext {
        bcode_plugin_sdk::NativeServiceContext {
            plugin_id: "test.authority".to_string(),
            request: bcode_plugin_sdk::ServiceRequest {
                interface_id: "test-service".to_string(),
                operation: "read".to_string(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext {
                config: serde_json::json!({"selected": label}),
                redacted_config: serde_json::Value::Null,
                state_root: None,
                durable_state_root: None,
            },
            events: bcode_plugin_sdk::ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: bcode_plugin_sdk::ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        }
    }
    static SETTINGS_OPERATION: bmux_plugin_sdk::OperationId =
        invocation_host::settings_contract::OP_READ;
    static EXCHANGE_OPERATION: bmux_plugin_sdk::OperationId =
        invocation_host::contract::OP_EXCHANGE;
    static SETTINGS_REQUEST: std::sync::LazyLock<Vec<u8>> =
        std::sync::LazyLock::new(|| invocation_host::settings_request().expect("settings frame"));
    fn request() -> bmux_plugin_sdk::HostServiceRequest<'static> {
        bmux_plugin_sdk::HostServiceRequest::new(
            invocation_host::CAPABILITY,
            bmux_plugin_sdk::ServiceKind::Command,
            invocation_host::settings_contract::INTERFACE_ID_STR,
            SETTINGS_OPERATION.as_str(),
            &SETTINGS_REQUEST,
        )
    }
    fn dispatch(
        invocation: &bmux_plugin_runtime::InvocationScope,
        context: bcode_plugin_sdk::NativeServiceContext,
    ) -> InvocationDispatch {
        InvocationDispatch::new(
            Binding {
                runtime: invocation.runtime_id(),
                instance: invocation.instance_id(),
                activation: invocation.activation_id().expect("activation"),
                invocation: invocation.id(),
                context,
            },
            HostAuthority::default(),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn extension_async_callbacks_retain_admission_and_never_fallback_to_sync() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("invocation");
        let sync_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = sync_calls.clone();
        let dispatch = ExtensionDispatch {
            invocation: invocation.clone(),
            services: bmux_plugin_sdk::definition::PluginHostServices::new(move |_| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }),
        };
        let owned = || {
            bmux_plugin_sdk::HostServiceOwnedRequest::new(
                "bcode.frontend",
                bmux_plugin_sdk::ServiceKind::Command,
                "test-frontend/v1",
                "effect",
                Vec::new(),
            )
        };
        assert!(dispatch.invoke_async(&invocation, owned()).await.is_err());
        assert_eq!(sync_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let (release, released) = tokio::sync::watch::channel(false);
        let dispatch = ExtensionDispatch {
            invocation: invocation.clone(),
            services: dispatch.services.with_async(move |_| {
                let mut released = released.clone();
                Box::pin(async move {
                    loop {
                        let ready = *released.borrow_and_update();
                        if ready {
                            break;
                        }
                        released
                            .changed()
                            .await
                            .map_err(|_| protocol("test callback closed"))?;
                    }
                    Ok(b"committed".to_vec())
                })
            }),
        };
        let admitted = dispatch.invoke_async(&invocation, owned());
        invocation.close().expect("close");
        assert!(
            invocation.finish().is_err(),
            "admitted callback prevents retirement"
        );
        assert!(
            dispatch.invoke_async(&invocation, owned()).await.is_err(),
            "closed scopes reject new work"
        );
        release.send_replace(true);
        assert_eq!(admitted.await.expect("settled reply"), b"committed");
        invocation.drain().await.expect("drain");
        invocation.finish().expect("retire");
        activation.close().expect("close activation");
        activation.drain().await.expect("drain activation");
        activation.finish().expect("retire activation");
        instance.close().expect("close instance");
        instance.drain().await.expect("drain instance");
        instance.finish().expect("retire instance");
    }

    #[test]
    fn extension_host_services_are_bound_to_actual_scope_and_revoke_after_closure() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("invocation");
        let sibling = activation.begin_invocation().expect("sibling");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let dispatch = ExtensionDispatch {
            invocation: invocation.clone(),
            services: bmux_plugin_sdk::definition::PluginHostServices::new(move |_| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(b"exact frontend".to_vec())
            }),
        };
        assert!(dispatch.invoke(&sibling, request()).is_err());
        assert_eq!(
            dispatch.invoke(&invocation, request()).expect("bound host"),
            b"exact frontend"
        );
        invocation.close().expect("closed");
        assert!(
            dispatch.invoke(&invocation, request()).is_err(),
            "captured host clones cannot reopen closed invocation"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        for scope in [invocation, sibling] {
            scope.close().expect("close");
            runtime.block_on(scope.drain()).expect("drain");
            scope.finish().expect("finish");
        }
        activation.close().expect("close activation");
        runtime
            .block_on(activation.drain())
            .expect("drain activation");
        activation.finish().expect("finish activation");
        instance.close().expect("close instance");
        runtime.block_on(instance.drain()).expect("drain instance");
        instance.finish().expect("finish instance");
    }

    #[test]
    fn native_bridge_cancellation_preserves_completed_reply_and_uncertain_errors() {
        use crate::invocation_callbacks::CallbackRegistration;
        use bcode_plugin_sdk::{
            ServiceBridge, ServiceBridgeError, ServiceBridgeRequest, ServiceBridgeResponse,
        };
        let request = ServiceBridgeRequest::Exchange(bcode_tool::ToolExchangeRequest {
            invocation_id: "phase-test".to_string(),
            exchange_id: "exchange".to_string(),
            producer_id: "producer".to_string(),
            schema: "test".to_string(),
            schema_version: 1,
            payload: serde_json::Value::Null,
            response_policy: bcode_tool::ToolExchangeResponsePolicy::Required,
        });
        let calls = std::sync::atomic::AtomicUsize::new(0);
        for (cancel_before, handler_fails) in [(true, false), (false, false), (false, true)] {
            let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
            if cancel_before {
                cancellation.cancel();
            }
            let mut handler = |_, token: bcode_plugin_sdk::ServiceCancellation| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                token.cancel();
                if handler_fails {
                    return Err("post-effect outcome unavailable".to_string());
                }
                Ok(ServiceBridgeResponse::Exchange(
                    bcode_tool::ToolExchangeResolution::Responded {
                        payload: serde_json::json!({"committed": true}),
                    },
                ))
            };
            let mut state = crate::ServiceBridgeCallbackState {
                on_bridge: &mut handler,
                cancellation,
            };
            let registration = CallbackRegistration::new(&mut state);
            let bridge = ServiceBridge::new(
                Some(crate::native_product_bridge_callback),
                registration.user_data(),
                bcode_plugin_sdk::ServiceCancellation::default(),
            );
            let result = bridge.request(&request);
            if cancel_before {
                assert!(
                    matches!(result, Err(ServiceBridgeError::Host { status }) if status == crate::NATIVE_BRIDGE_CANCELLED_BEFORE_DISPATCH)
                );
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            } else if handler_fails {
                assert!(
                    matches!(result, Err(ServiceBridgeError::Host { status }) if status == crate::SERVICE_BRIDGE_STATUS_FAILED)
                );
            } else {
                assert!(
                    matches!(result, Ok(ServiceBridgeResponse::Exchange(_))),
                    "successful post-effect reply survives concurrent cancellation"
                );
            }
            drop(bridge);
            drop(registration);
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn extension_v2_acquisition_is_exact_invocation_and_never_falls_back() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("invocation");
        let sibling = activation.begin_invocation().expect("sibling");
        let legacy_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let v2_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let legacy_count = legacy_calls.clone();
        let v2_count = v2_calls.clone();
        let services = bmux_plugin_sdk::definition::PluginHostServices::new(|_| {
            Err(protocol("unexpected service invocation"))
        })
        .with_retained_host(move || {
            legacy_count.fetch_add(1, Ordering::SeqCst);
            Err(protocol("legacy opener must not run"))
        })
        .with_retained_host_v2(move || {
            v2_count.fetch_add(1, Ordering::SeqCst);
            Err(protocol("selected V2 rejection"))
        });
        let dispatch = ExtensionDispatch {
            invocation: invocation.clone(),
            services,
        };
        assert!(dispatch.open_retained_host_v2(&sibling).is_err());
        assert_eq!(v2_calls.load(Ordering::SeqCst), 0);
        assert!(dispatch.open_retained_host_v2(&invocation).is_err());
        assert_eq!(v2_calls.load(Ordering::SeqCst), 1);
        invocation.close().expect("close invocation");
        assert!(dispatch.open_retained_host_v2(&invocation).is_err());
        assert_eq!(v2_calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);
        invocation.finish().expect("finish invocation");
        sibling.close().expect("close sibling");
        sibling.finish().expect("finish sibling");
        activation.close().expect("close activation");
        activation.finish().expect("finish activation");
        instance.close().expect("close instance");
        instance.finish().expect("finish instance");
    }

    #[test]
    fn retained_authority_is_cross_thread_exact_invocation_and_live_cancelled() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let first = activation.begin_invocation().expect("first");
        let second = activation.begin_invocation().expect("sibling");
        let first_context = context("first");
        let cancellation = first_context.cancellation.clone();
        let first_dispatch = dispatch(&first, first_context);
        let second_dispatch = dispatch(&second, context("second"));
        let mut wrong_kind = request();
        wrong_kind.kind = bmux_plugin_sdk::ServiceKind::Query;
        assert!(
            first_dispatch.invoke(&first, wrong_kind).is_err(),
            "the invocation host takes command semantics only"
        );
        let mut bridge_query = request();
        bridge_query.operation = EXCHANGE_OPERATION.as_str();
        assert!(
            first_dispatch.invoke(&first, bridge_query).is_err(),
            "a settings request cannot masquerade as a bridge effect"
        );
        std::thread::scope(|threads| {
            let response = threads
                .spawn(|| first_dispatch.invoke(&first, request()))
                .join()
                .expect("cross-thread callback")
                .expect("authority");
            let settings = invocation_host::decode_settings(&response).expect("settings");
            assert_eq!(settings.config.config["selected"], "first");
            assert!(
                first_dispatch.invoke(&second, request()).is_err(),
                "same-instance sibling cannot borrow caller authority"
            );
            let response = second_dispatch
                .invoke(&second, request())
                .expect("independent sibling");
            let settings = invocation_host::decode_settings(&response).expect("settings");
            assert_eq!(settings.config.config["selected"], "second");
        });
        cancellation.cancel();
        assert!(matches!(
            first_dispatch.invoke(&first, request()),
            Err(bmux_plugin_sdk::PluginError::InvocationCancelled)
        ));
        second.close().expect("close sibling");
        assert!(
            second_dispatch.invoke(&second, request()).is_err(),
            "stale retained port fails closed"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        for invocation in [first, second] {
            invocation.close().expect("close");
            runtime.block_on(invocation.drain()).expect("drain");
            invocation.finish().expect("retire");
        }
        activation.close().expect("activation close");
        runtime
            .block_on(activation.drain())
            .expect("activation drain");
        activation.finish().expect("activation retire");
        instance.close().expect("instance close");
        runtime.block_on(instance.drain()).expect("instance drain");
        instance.finish().expect("instance retire");
    }

    fn credential_call(
        selection: &PluginCredentialSelection,
    ) -> bmux_plugin_sdk::HostServiceOwnedRequest {
        use invocation_host::credential_contract as credential;
        bmux_plugin_sdk::HostServiceOwnedRequest::new(
            invocation_host::CAPABILITY,
            bmux_plugin_sdk::ServiceKind::Command,
            credential::INTERFACE_ID_STR,
            credential::OP_READ.as_str(),
            bcode_plugin_sdk::endpoint_request_payload::<credential::client::ReadEndpoint>(
                &credential::client::ReadRequest {
                    selection: selection.clone(),
                },
            )
            .expect("read frame"),
        )
    }

    /// Whether `dispatch` delivers `selection`, and the credential it delivers.
    async fn read(
        dispatch: &InvocationDispatch,
        invocation: &bmux_plugin_runtime::InvocationScope,
        selection: &PluginCredentialSelection,
    ) -> bmux_plugin_sdk::Result<Option<String>> {
        use invocation_host::credential_contract as credential;
        let frame = dispatch
            .invoke_async(invocation, credential_call(selection))
            .await?;
        let answer = bcode_plugin_sdk::decode_endpoint_response_payload::<
            credential::client::ReadEndpoint,
        >(&frame)?;
        // Neither the answer's nor the credential's text form shows the material.
        assert!(!format!("{answer:?}").contains("synthetic-secret"));
        Ok(match answer {
            credential::CredentialAnswer::Delivered { value } => Some(value),
            credential::CredentialAnswer::Refused => None,
        })
    }

    #[tokio::test]
    async fn credential_reads_need_the_exact_grant_of_their_own_live_invocation() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("invocation");
        let sibling = activation.begin_invocation().expect("sibling");
        let selection = PluginCredentialSelection {
            instance_id: "selected".into(),
            provider_id: "test-api".into(),
            profile: "profile".into(),
            credential_namespace: "namespace".into(),
            custody: bcode_provider_auth_models::managed::AuthCustodyMode::VaultManaged,
            credential_id: "api_key".into(),
        };
        let exact = selection.clone();
        let granted: crate::SensitiveCredentialResolver = Arc::new(move |requested, _| {
            let granted = requested == exact;
            Box::pin(async move {
                if !granted {
                    return Err(());
                }
                SensitiveCredential::new("synthetic-secret".into()).map_err(|_| ())
            })
        });
        let bound = |credentials, context: bcode_plugin_sdk::NativeServiceContext| {
            let binding = dispatch(&invocation, context).binding;
            InvocationDispatch::new(
                binding,
                HostAuthority {
                    credentials,
                    ..HostAuthority::default()
                },
            )
        };

        let host = bound(Some(Arc::clone(&granted)), context("first"));
        assert_eq!(
            read(&host, &invocation, &selection).await.expect("answer"),
            Some("synthetic-secret".to_owned())
        );
        let mut other = selection.clone();
        other.profile = "ungranted".into();
        assert_eq!(
            read(&host, &invocation, &other).await.expect("answer"),
            None
        );
        other.profile = "not a name".into();
        assert_eq!(
            read(&host, &invocation, &other).await.expect("answer"),
            None
        );
        assert!(
            read(&host, &sibling, &selection).await.is_err(),
            "another invocation cannot borrow this one's grant"
        );
        assert!(
            host.invoke(&invocation, credential_call(&selection).as_request())
                .is_err(),
            "a read waits for the host, so it has no synchronous route"
        );
        let mut oversized = credential_call(&selection);
        oversized.payload.resize(8193, 0);
        assert!(host.invoke_async(&invocation, oversized).await.is_err());

        let host = bound(None, context("undeclared"));
        assert_eq!(
            read(&host, &invocation, &selection).await.expect("answer"),
            None
        );

        // Cancelled by the time the host resolved it: the material is withheld.
        let revoked = context("revoked");
        let cancellation = revoked.cancellation.clone();
        let host = bound(
            Some(Arc::new(move |_, _| {
                cancellation.cancel();
                Box::pin(async {
                    SensitiveCredential::new("synthetic-secret".into()).map_err(|_| ())
                })
            })),
            revoked,
        );
        assert_eq!(
            read(&host, &invocation, &selection).await.expect("answer"),
            None
        );
        assert!(matches!(
            read(&host, &invocation, &selection).await,
            Err(bmux_plugin_sdk::PluginError::InvocationCancelled)
        ));

        for scope in [invocation, sibling] {
            scope.close().expect("close");
            scope.drain().await.expect("drain");
            scope.finish().expect("finish");
        }
        activation.close().expect("close activation");
        activation.drain().await.expect("drain activation");
        activation.finish().expect("finish activation");
        instance.close().expect("close instance");
        instance.drain().await.expect("drain instance");
        instance.finish().expect("finish instance");
    }

    /// Counts what reaches it.
    #[derive(Default)]
    struct Reached(AtomicUsize);

    impl bcode_plugin_sdk::InvocationHost for Reached {
        fn write_artifact(&self, _: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(ToolArtifactWriteResolution::Cancelled))
        }
        fn receive_input(&self, _: Option<Duration>) -> HostAnswer<ToolInvocationInputResolution> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(ToolInvocationInputResolution::TimedOut))
        }
        fn exchange(&self, _: Exchange) -> HostAnswer<ToolExchangeResolution> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(ToolExchangeResolution::TimedOut))
        }
    }

    /// One well-formed call of each service the invocation's host answers.
    fn hosted_calls(content: Vec<u8>) -> [bmux_plugin_sdk::HostServiceOwnedRequest; 3] {
        use bcode_plugin_sdk::definition::invocation_services::ResponsePolicy;
        use bcode_plugin_sdk::endpoint_request_payload as payload;
        use invocation_host::{artifact_contract, exchange_contract, input_contract};
        let call = |interface: &str, operation: &bmux_plugin_sdk::OperationId, payload| {
            bmux_plugin_sdk::HostServiceOwnedRequest::new(
                invocation_host::CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                interface,
                operation.as_str(),
                payload,
            )
        };
        [
            call(
                artifact_contract::INTERFACE_ID_STR,
                &artifact_contract::OP_WRITE,
                payload::<artifact_contract::client::WriteEndpoint>(
                    &artifact_contract::client::WriteRequest {
                        artifact: Artifact {
                            artifact_id: "artifact".into(),
                            content_type: "text/plain".into(),
                            content,
                            metadata: serde_json::Value::Null,
                            part: None,
                        },
                    },
                )
                .expect("write frame"),
            ),
            call(
                input_contract::INTERFACE_ID_STR,
                &input_contract::OP_RECEIVE,
                payload::<input_contract::client::ReceiveEndpoint>(
                    &input_contract::client::ReceiveRequest { timeout_ms: None },
                )
                .expect("receive frame"),
            ),
            call(
                exchange_contract::INTERFACE_ID_STR,
                &exchange_contract::OP_REQUEST,
                payload::<exchange_contract::client::RequestEndpoint>(
                    &exchange_contract::client::RequestRequest {
                        exchange: Exchange {
                            exchange_id: "exchange".into(),
                            producer_id: "test".into(),
                            schema: "test".into(),
                            schema_version: 1,
                            payload: serde_json::Value::Null,
                            response_policy: ResponsePolicy::Required,
                        },
                    },
                )
                .expect("exchange frame"),
            ),
        ]
    }

    #[tokio::test]
    async fn artifacts_input_and_exchanges_belong_to_their_own_live_invocation() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation");
        activation.mark_active().expect("active");
        let invocation = activation.begin_invocation().expect("invocation");
        let sibling = activation.begin_invocation().expect("sibling");
        let reached = Arc::new(Reached::default());
        let bound = |context: bcode_plugin_sdk::NativeServiceContext| {
            let binding = dispatch(&invocation, context).binding;
            let host = Arc::clone(&reached) as Arc<dyn bcode_plugin_sdk::InvocationHost>;
            InvocationDispatch::new(
                binding,
                HostAuthority {
                    host: Some(host),
                    ..HostAuthority::default()
                },
            )
        };
        let own = context("own");
        let cancellation = own.cancellation.clone();
        let host = bound(own);
        for call in hosted_calls(Vec::new()) {
            assert!(
                host.invoke_async(&sibling, call.clone()).await.is_err(),
                "another invocation cannot use this one's {}",
                call.interface
            );
            assert!(
                host.invoke(&invocation, call.as_request()).is_err(),
                "{} waits for the host, so it has no synchronous route",
                call.interface
            );
            for malformed in ["read", "exchange", ""] {
                let mut call = call.clone();
                call.operation = malformed.into();
                assert!(host.invoke_async(&invocation, call).await.is_err());
            }
            let mut foreign = call.clone();
            foreign.capability = "bcode.other".into();
            assert!(host.invoke_async(&invocation, foreign).await.is_err());
        }
        let [oversized, ..] =
            hosted_calls(vec![0; bcode_plugin_sdk::SERVICE_BRIDGE_MAX_REQUEST_BYTES]);
        assert!(
            host.invoke_async(&invocation, oversized).await.is_err(),
            "one call carries at most the request bound"
        );
        assert_eq!(reached.0.load(Ordering::SeqCst), 0);

        for (count, call) in hosted_calls(Vec::new()).into_iter().enumerate() {
            host.invoke_async(&invocation, call).await.expect("answer");
            assert_eq!(reached.0.load(Ordering::SeqCst), count + 1);
        }

        cancellation.cancel();
        for call in hosted_calls(Vec::new()) {
            assert!(matches!(
                host.invoke_async(&invocation, call).await,
                Err(bmux_plugin_sdk::PluginError::InvocationCancelled)
            ));
        }
        let host = bound(context("ended"));
        for scope in [&invocation, &sibling] {
            scope.close().expect("close");
            scope.drain().await.expect("drain");
        }
        for call in hosted_calls(Vec::new()) {
            assert!(host.invoke_async(&invocation, call).await.is_err());
        }
        assert_eq!(reached.0.load(Ordering::SeqCst), 3);
        for scope in [invocation, sibling] {
            scope.finish().expect("finish");
        }
        activation.close().expect("close activation");
        activation.drain().await.expect("drain activation");
        activation.finish().expect("finish activation");
        instance.close().expect("close instance");
        instance.drain().await.expect("drain instance");
        instance.finish().expect("finish instance");
    }

    #[test]
    fn only_a_plugin_declaring_invocation_delivery_is_offered_credentials() {
        let resolver: crate::SensitiveCredentialResolver =
            Arc::new(|_, _| Box::pin(std::future::ready(Err(()))));
        let mut manifest = crate::tests::test_manifest("undeclared");
        assert!(
            manifest
                .admitted_credentials(Some(Arc::clone(&resolver)))
                .is_none()
        );
        manifest.credential_delivery = crate::PluginCredentialDelivery::Invocation;
        assert!(manifest.admitted_credentials(Some(resolver)).is_some());
    }
}
